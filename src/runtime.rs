//! Docker side of the simulation. One container per project holds the AWS Emulator
//! and owns the network namespace every other container joins, so the whole
//! "VPC" is 127.0.0.1 inside it: services reach the emulator at
//! https://127.0.0.1:<aws_port> (matching its TLS certificate) and the databases at
//! 127.0.0.1:<port>. Only service ports are published to the host, on loopback.

use crate::hub::Hub;
use crate::plan;
use crate::project::{Project, Service};
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

pub const EMULATOR_IMAGE: &str = "prodview-aws-emulator:latest";
pub const INGRESS_IMAGE: &str = "prodview-ingress:latest";
/// Simulated mailbox: SMTP inside the VPC, its web/API published on the host.
pub const SMTP_PORT: u16 = 1025;
pub const MAIL_UI_PORT: u16 = 18025;
const EMULATOR_DOCKERFILE: &str = r#"FROM public.ecr.aws/amazonlinux/amazonlinux:2023-minimal
RUN curl -fsSL "https://downloads.aws.com/aws-emulator/packages/aws-emulator/LTS/latest/aws-emulator-$(uname -m).rpm" -o /tmp/e.rpm \
 && rpm -i /tmp/e.rpm && rm /tmp/e.rpm && mkdir -p /home/emulator && chown 1000 /home/emulator
USER 1000
ENV HOME=/home/emulator EMULATOR_BIND_ADDRESS=0.0.0.0 EMULATOR_TELEMETRY=off
ENTRYPOINT ["aws-emulator"]
"#;
const INGRESS_DOCKERFILE: &str = r#"FROM alpine:latest
RUN apk add --no-cache socat
ENTRYPOINT ["sh", "-c"]
"#;

pub struct Names {
    pub project: String,
}
impl Names {
    pub fn aws(&self) -> String {
        format!("pv-{}-aws", self.project)
    }
    pub fn net(&self) -> String {
        format!("pv-{}-net", self.project)
    }
    pub fn ingress(&self) -> String {
        format!("pv-{}-ingress", self.project)
    }
    pub fn db(&self, name: &str) -> String {
        format!("pv-{}-db-{}", self.project, name)
    }
    pub fn cache(&self, name: &str) -> String {
        format!("pv-{}-cache-{}", self.project, name)
    }
    pub fn svc(&self, name: &str, replica: u32) -> String {
        format!("pv-{}-svc-{}-{}", self.project, name, replica)
    }
    pub fn image(&self, name: &str) -> String {
        format!("pv-{}-{}:latest", self.project, name)
    }
}

pub fn slug(s: &str) -> String {
    let s: String = s
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    s.trim_matches('-').to_string()
}

pub fn data_dir(project: &str) -> PathBuf {
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".prodview").join(project)
}

async fn docker(args: &[&str]) -> Result<String> {
    let out = Command::new("docker")
        .args(args)
        .output()
        .await
        .context("docker is not installed or not on PATH")?;
    if !out.status.success() {
        bail!(
            "docker {}: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub async fn check_docker() -> Result<()> {
    docker(&["info", "--format", "{{.ServerVersion}}"])
        .await
        .map(|_| ())
        .context("Docker daemon is not running: start Docker Desktop")
}

async fn image_exists(image: &str) -> bool {
    docker(&["image", "inspect", image]).await.is_ok()
}

/// `docker build -f - <context>` with the Dockerfile text on stdin, streaming output.
async fn build_with_stdin(
    tag: &str,
    context: &Path,
    dockerfile: &str,
    hub: &Hub,
    log_as: &str,
) -> Result<()> {
    let mut child = Command::new("docker")
        .args(["build", "-t", tag, "-f", "-"])
        .arg(context)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(dockerfile.as_bytes())
        .await?;
    stream_child(&mut child, hub, log_as).await
}

async fn stream_child(child: &mut tokio::process::Child, hub: &Hub, log_as: &str) -> Result<()> {
    let out = child.stdout.take().unwrap();
    let err = child.stderr.take().unwrap();
    let (h1, h2) = (hub.clone(), hub.clone());
    let (n1, n2) = (log_as.to_string(), log_as.to_string());
    let a = tokio::spawn(async move {
        let mut l = BufReader::new(out).lines();
        while let Ok(Some(x)) = l.next_line().await {
            h1.log(&n1, x);
        }
    });
    let b = tokio::spawn(async move {
        let mut l = BufReader::new(err).lines();
        let mut tail = vec![];
        let mut errs = vec![];
        while let Ok(Some(x)) = l.next_line().await {
            let low = x.to_lowercase();
            if (low.contains("error") || low.contains("failed") || low.contains("cannot find"))
                && errs.len() < 12
            {
                errs.push(x.clone());
            }
            tail.push(x.clone());
            if tail.len() > 25 {
                tail.remove(0);
            }
            h2.log(&n2, x);
        }
        (errs, tail)
    });
    let status = child.wait().await?;
    let _ = a.await;
    let (errs, tail) = b.await.unwrap_or_default();
    if !status.success() {
        let mut msg = String::new();
        if !errs.is_empty() {
            msg.push_str(&errs.join("\n"));
            msg.push_str("\n---\n");
        }
        msg.push_str(&tail.join("\n"));
        bail!("build failed:\n{msg}");
    }
    Ok(())
}

// ---------------- emulator ----------------

pub async fn start_emulator(
    p: &Project,
    names: &Names,
    aws_port: u16,
    mail_port: u16,
    allow_egress: bool,
    mock_hosts: &[String],
    hub: &Hub,
) -> Result<PathBuf> {
    if !image_exists(EMULATOR_IMAGE).await {
        hub.phase("building the AWS Emulator image (first run only)");
        let empty = std::env::temp_dir().join("prodview-empty-ctx");
        std::fs::create_dir_all(&empty)?;
        build_with_stdin(
            EMULATOR_IMAGE,
            &empty,
            EMULATOR_DOCKERFILE,
            hub,
            "aws-emulator",
        )
        .await?;
    }
    if !allow_egress && !image_exists(INGRESS_IMAGE).await {
        hub.phase("building the egress-isolation ingress proxy (first run only)");
        let empty = std::env::temp_dir().join("prodview-empty-ctx");
        std::fs::create_dir_all(&empty)?;
        build_with_stdin(INGRESS_IMAGE, &empty, INGRESS_DOCKERFILE, hub, "ingress").await?;
    }
    let _ = docker(&["rm", "-f", &names.aws(), &names.ingress()]).await;
    let _ = docker(&["network", "rm", &names.net()]).await;
    let dir = data_dir(&names.project).join("aws");
    let _ = std::fs::remove_dir_all(dir.join(aws_port.to_string()));
    std::fs::create_dir_all(&dir)?;

    // (host_port, container_port) tuples published on loopback only
    let mut forwards: Vec<(u16, u16)> = vec![(aws_port, aws_port)];
    if p.mail {
        forwards.push((mail_port, 8025));
    }
    for (i, s) in p.services.iter().enumerate() {
        for r in 0..s.replicas.max(1) {
            let port = plan::service_port_avoiding(p, i, r, aws_port, mail_port);
            forwards.push((port, port));
        }
    }

    let mut args: Vec<String> = vec![
        "run".into(),
        "-d".into(),
        "--name".into(),
        names.aws(),
        "--label".into(),
        format!("prodview={}", names.project),
        "--memory=2g".into(),
        "--memory-swap=2g".into(),
        "-v".into(),
        format!("{}:/home/emulator/.aws/emulator", dir.display()),
    ];
    // On Unix, match host UID so the bind-mounted credentials dir stays writable even when UID != 1000.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = std::fs::metadata(&dir) {
            if meta.uid() != 1000 {
                args.push("--user".into());
                args.push(format!("{}:{}", meta.uid(), meta.gid()));
            }
        }
    }
    if allow_egress {
        args.push("--add-host".into());
        args.push("host.docker.internal:host-gateway".into());
        for (hp, cp) in &forwards {
            args.push("-p".into());
            args.push(format!("127.0.0.1:{hp}:{cp}"));
        }
    } else {
        // outside-API hosts resolve to the local mock for every container in this network
        for h in mock_hosts {
            args.push("--add-host".into());
            args.push(format!("{h}:127.0.0.1"));
        }
        docker(&[
            "network",
            "create",
            "--internal",
            "--label",
            &format!("prodview={}", names.project),
            &names.net(),
        ])
        .await?;
        args.push("--network".into());
        args.push(names.net());
    }
    args.push(EMULATOR_IMAGE.into());
    args.push("-p".into());
    args.push(aws_port.to_string());
    let refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    docker(&refs).await?;

    if !allow_egress {
        // Dual-homed loopback-only ingress forwarder: host 127.0.0.1 -> internal network only.
        // Containers on pv-<project>-net have no route or DNS to the internet or host LAN.
        let aws_name = names.aws();
        let script = forwards
            .iter()
            .map(|(hp, cp)| format!("socat TCP-LISTEN:{hp},fork,reuseaddr TCP:{aws_name}:{cp} &"))
            .collect::<Vec<_>>()
            .join(" ")
            + " wait";
        let mut iargs: Vec<String> = vec![
            "run".into(),
            "-d".into(),
            "--name".into(),
            names.ingress(),
            "--label".into(),
            format!("prodview={}", names.project),
            "--memory=64m".into(),
        ];
        for (hp, _) in &forwards {
            iargs.push("-p".into());
            iargs.push(format!("127.0.0.1:{hp}:{hp}"));
        }
        iargs.push(INGRESS_IMAGE.into());
        iargs.push(script);
        let irefs: Vec<&str> = iargs.iter().map(|s| s.as_str()).collect();
        docker(&irefs).await?;
        docker(&["network", "connect", &names.net(), &names.ingress()]).await?;
        hub.phase("egress isolation enabled: simulation containers have no internet access (pass --allow-egress to disable)");
    } else {
        hub.phase("WARNING: egress isolation disabled (--allow-egress); containers can reach the internet");
    }

    let port_dir = dir.join(aws_port.to_string());
    for _ in 0..60 {
        if port_dir.join("emulator_credentials").exists() && port_dir.join("ca.pem").exists() {
            return Ok(port_dir);
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    bail!(
        "the AWS Emulator did not start: {}",
        docker(&["logs", "--tail", "20", &names.aws()])
            .await
            .unwrap_or_default()
    )
}

// ---------------- databases and caches ----------------

/// A certificate for the simulated mailbox, valid for 127.0.0.1, made once per project.
/// Apps that verify TLS (nodemailer, Java mail …) trust it through the CA bundle.
async fn mail_cert(project: &str) -> Result<PathBuf> {
    let dir = data_dir(project).join("mail");
    if dir.join("cert.pem").exists() && dir.join("key.pem").exists() {
        return Ok(dir);
    }
    std::fs::create_dir_all(&dir)?;
    docker(&[
        "run",
        "--rm",
        "-v",
        &format!("{}:/out", dir.display()),
        "alpine/openssl",
        "req",
        "-x509",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-keyout",
        "/out/key.pem",
        "-out",
        "/out/cert.pem",
        "-days",
        "3650",
        "-subj",
        "/CN=127.0.0.1",
        "-addext",
        "subjectAltName=IP:127.0.0.1,DNS:localhost",
    ])
    .await
    .context("creating the mailbox certificate")?;
    Ok(dir)
}

/// CA bundle the services trust: the AWS Emulator's CA plus the mailbox certificate.
pub fn write_bundle(aws_dir: &Path, project: &str) -> Result<()> {
    let mut pem = std::fs::read_to_string(aws_dir.join("ca.pem")).unwrap_or_default();
    if let Ok(mail) = std::fs::read_to_string(data_dir(project).join("mail").join("cert.pem")) {
        pem.push('\n');
        pem.push_str(&mail);
    }
    if let Some(mock) = crate::mock::cert_pem(project) {
        pem.push('\n');
        pem.push_str(&mock);
    }
    std::fs::write(aws_dir.join("bundle.pem"), pem)?;
    Ok(())
}

pub async fn start_datastores(p: &Project, names: &Names, mail_port: u16, hub: &Hub) -> Result<()> {
    let net = format!("container:{}", names.aws());
    for (i, d) in p.databases.iter().enumerate() {
        let is_mongo = d.engine.contains("mongo");
        let is_mysql = d.engine.contains("mysql");
        let id = if is_mongo {
            format!("mongo:{}", d.name)
        } else {
            format!("rds:{}", d.name)
        };
        let port = plan::db_port_for(&d.engine, i).to_string();
        let image = if is_mongo {
            "mongo:7"
        } else if is_mysql {
            "mysql:8"
        } else {
            "postgres:17-alpine"
        };
        let _ = docker(&["rm", "-f", &names.db(&d.name)]).await;
        let cname = names.db(&d.name);
        let mut args = vec!["run", "-d", "--name", &cname, "--network", &net, "--label"];
        let label = format!("prodview={}", names.project);
        args.push(&label);
        let (e1, e2, e3);
        if is_mongo {
            e1 = format!("MONGO_INITDB_DATABASE={}", d.name);
            args.extend(["-e", &e1, image, "--port", &port, "--bind_ip_all"]);
        } else if is_mysql {
            e1 = "MYSQL_ROOT_PASSWORD=prodview".to_string();
            e2 = format!("MYSQL_DATABASE={}", d.name);
            e3 = format!("MYSQL_TCP_PORT={port}");
            args.extend(["-e", &e1, "-e", &e2, "-e", &e3, image]);
        } else {
            // trust auth inside the isolated network: an app's own (hard-coded) password works
            args.extend(["-e", "POSTGRES_HOST_AUTH_METHOD=trust"]);
            e1 = "POSTGRES_USER=prodview".to_string();
            e2 = "POSTGRES_PASSWORD=prodview".to_string();
            e3 = format!("POSTGRES_DB={}", d.name);
            // pg_stat_statements powers the live query view on the Database tab
            args.extend([
                "-e",
                &e1,
                "-e",
                &e2,
                "-e",
                &e3,
                image,
                "-p",
                &port,
                "-c",
                "shared_preload_libraries=pg_stat_statements",
                "-c",
                "pg_stat_statements.track=all",
                "-c",
                "track_io_timing=on",
            ]);
        }
        hub.update(
            &id,
            "creating",
            None,
            serde_json::json!({"container": names.db(&d.name), "port": port, "engine": d.engine}),
        );
        match docker(&args).await {
            Ok(_) => hub.update(&id, "running", None, serde_json::Value::Null),
            Err(e) => {
                hub.update(
                    &id,
                    "failed",
                    None,
                    serde_json::json!({"error": e.to_string()}),
                );
                return Err(e);
            }
        }
        tail_logs(hub, names.db(&d.name), format!("db:{}", d.name));
    }
    for (i, c) in p.caches.iter().enumerate() {
        let id = format!("cache:{}", c.name);
        let port = plan::cache_port(i).to_string();
        let _ = docker(&["rm", "-f", &names.cache(&c.name)]).await;
        let name = names.cache(&c.name);
        let label = format!("prodview={}", names.project);
        hub.update(
            &id,
            "creating",
            None,
            serde_json::json!({"container": name, "port": port}),
        );
        docker(&[
            "run",
            "-d",
            "--name",
            &name,
            "--network",
            &net,
            "--label",
            &label,
            "redis:7-alpine",
            "redis-server",
            "--port",
            &port,
        ])
        .await?;
        hub.update(&id, "running", None, serde_json::Value::Null);
        tail_logs(hub, name, format!("cache:{}", c.name));
    }
    if p.mail {
        let name = format!("pv-{}-mail", names.project);
        let label = format!("prodview={}", names.project);
        let _ = docker(&["rm", "-f", &name]).await;
        let certs = mail_cert(&names.project).await?;
        docker(&[
            "run",
            "-d",
            "--name",
            &name,
            "--network",
            &net,
            "--label",
            &label,
            "-v",
            &format!("{}:/certs:ro", certs.display()),
            "axllent/mailpit:latest",
            "--smtp",
            &format!("0.0.0.0:{SMTP_PORT}"),
            "--listen",
            "0.0.0.0:8025",
            "--smtp-auth-accept-any",
            "--smtp-auth-allow-insecure",
            "--smtp-tls-cert",
            "/certs/cert.pem",
            "--smtp-tls-key",
            "/certs/key.pem",
        ])
        .await?;
        hub.phase(format!(
            "mailbox ready: emails the app sends land in http://127.0.0.1:{mail_port}"
        ));
    }
    // wait for each database to accept connections before services boot
    for (i, d) in p.databases.iter().enumerate() {
        let port = plan::db_port_for(&d.engine, i).to_string();
        if d.engine.contains("mongo") {
            for _ in 0..60 {
                if docker(&[
                    "exec",
                    &names.db(&d.name),
                    "mongosh",
                    "--port",
                    &port,
                    "--eval",
                    "db.runCommand({ping:1})",
                    "--quiet",
                ])
                .await
                .is_ok()
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            continue;
        }
        if d.engine.contains("mysql") {
            for _ in 0..60 {
                if docker(&[
                    "exec",
                    &names.db(&d.name),
                    "mysqladmin",
                    "ping",
                    "-h",
                    "127.0.0.1",
                    "-P",
                    &port,
                    "-uroot",
                    "-pprodview",
                    "--silent",
                ])
                .await
                .is_ok()
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            if let Some((user, pw)) = &d.app_login {
                // the app's own hard-coded login, over TCP only; prodview keeps the socket
                let q = |x: &str| x.replace('\\', "").replace('\'', "''");
                let sql = if user == "root" {
                    format!(
                        "ALTER USER 'root'@'%' IDENTIFIED BY '{}'; FLUSH PRIVILEGES;",
                        q(pw)
                    )
                } else {
                    format!(
                        "CREATE USER IF NOT EXISTS '{u}'@'%' IDENTIFIED BY '{p}'; GRANT ALL ON *.* TO '{u}'@'%'; FLUSH PRIVILEGES;",
                        u = q(user),
                        p = q(pw)
                    )
                };
                let _ = mysql_exec(names, &d.name, &port, sql.into_bytes()).await;
                hub.phase(format!(
                    "{}: the app's hard-coded MySQL login ({user}) is accepted by the local database",
                    d.name
                ));
            }
            let mut loaded = vec![];
            let mut errors = 0;
            for file in d.seed.iter().chain(d.fixtures.iter()) {
                let path = p.root.join(file);
                hub.phase(format!("loading {} into {}", file, d.name));
                let sql =
                    std::fs::read(&path).with_context(|| format!("SQL file {}", path.display()))?;
                errors += mysql_exec(names, &d.name, &port, sql).await?;
                loaded.push(file.clone());
            }
            if !loaded.is_empty() {
                hub.update(
                    &format!("rds:{}", d.name),
                    "running",
                    None,
                    serde_json::json!({"loaded": loaded, "load_errors": errors}),
                );
            }
            continue;
        }
        for _ in 0..40 {
            if docker(&[
                "exec",
                &names.db(&d.name),
                "pg_isready",
                "-h",
                "127.0.0.1",
                "-p",
                &port,
                "-U",
                "prodview",
            ])
            .await
            .is_ok()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        let _ = psql(
            names,
            &d.name,
            &port,
            b"CREATE EXTENSION IF NOT EXISTS pg_stat_statements;\nDO $$ BEGIN IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'postgres') THEN CREATE ROLE postgres SUPERUSER LOGIN; END IF; END $$;".to_vec(),
        )
        .await;
        let mut loaded = vec![];
        let mut errors = 0;
        for file in d.seed.iter().chain(d.fixtures.iter()) {
            let path = p.root.join(file);
            hub.phase(format!("loading {} into {}", file, d.name));
            let sql =
                std::fs::read(&path).with_context(|| format!("SQL file {}", path.display()))?;
            errors += psql(names, &d.name, &port, sql).await?;
            loaded.push(file.clone());
        }
        if !loaded.is_empty() {
            let _ = psql(
                names,
                &d.name,
                &port,
                b"ANALYZE; SELECT pg_stat_statements_reset();".to_vec(),
            )
            .await;
            hub.update(
                &format!("rds:{}", d.name),
                "running",
                None,
                serde_json::json!({"loaded": loaded, "load_errors": errors}),
            );
        }
    }
    Ok(())
}

/// Pipes SQL into mysql inside a MySQL container; returns the number of errors.
pub async fn mysql_exec(names: &Names, db: &str, _port: &str, sql: Vec<u8>) -> Result<usize> {
    let mut child = Command::new("docker")
        .args([
            "exec",
            "-i",
            &names.db(db),
            "mysql",
            "-f",
            "--protocol=socket",
            "-uroot",
            "-pprodview",
            db,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(&sql).await?;
    drop(stdin);
    let out = child.wait_with_output().await?;
    Ok(String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter(|l| l.contains("ERROR "))
        .count())
}

/// Runs one query in a MySQL container and returns its raw tab-separated output (no headers).
pub async fn mysql_value(container: &str, db: &str, _port: &str, query: &str) -> Result<String> {
    docker(&[
        "exec",
        container,
        "mysql",
        "-N",
        "-B",
        "--protocol=socket",
        "-uroot",
        "-pprodview",
        "-D",
        db,
        "-e",
        query,
    ])
    .await
}

/// Evaluates JS inside a MongoDB container and returns stdout.
pub async fn mongo_eval(container: &str, db: &str, port: &str, js: &str) -> Result<String> {
    docker(&[
        "exec", container, "mongosh", "--quiet", "--port", port, db, "--eval", js,
    ])
    .await
}

/// Pipes SQL into psql inside a database container; returns the number of errors.
pub async fn psql(names: &Names, db: &str, port: &str, sql: Vec<u8>) -> Result<usize> {
    let mut child = Command::new("docker")
        .args([
            "exec",
            "-i",
            &names.db(db),
            "psql",
            "-q",
            "-v",
            "ON_ERROR_STOP=0",
            "-h",
            "127.0.0.1",
            "-p",
            port,
            "-U",
            "prodview",
            "-d",
            db,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(&sql).await?;
    drop(stdin);
    let out = child.wait_with_output().await?;
    Ok(String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter(|l| l.contains("ERROR"))
        .count())
}

/// Runs one query in a database container and returns its single text value.
pub async fn psql_value(container: &str, db: &str, port: &str, query: &str) -> Result<String> {
    docker(&[
        "exec",
        container,
        "psql",
        "-At",
        "-h",
        "127.0.0.1",
        "-p",
        port,
        "-U",
        "prodview",
        "-d",
        db,
        "-c",
        query,
    ])
    .await
}

pub async fn redis_info(container: &str, port: &str) -> Result<String> {
    docker(&["exec", container, "redis-cli", "-p", port, "INFO"]).await
}

/// ENV entries baked into an image (Dockerfile ENV lines), as a map.
pub async fn image_env(image: &str) -> BTreeMap<String, String> {
    let out = docker(&["image", "inspect", "-f", "{{json .Config.Env}}", image])
        .await
        .unwrap_or_default();
    let list: Vec<String> = serde_json::from_str(&out).unwrap_or_default();
    list.into_iter()
        .filter_map(|kv| {
            kv.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
        })
        .collect()
}

/// "running" / "exited (code)" / "missing" for a container.
pub async fn container_state(name: &str) -> String {
    match docker(&[
        "inspect",
        "-f",
        "{{.State.Status}} {{.State.ExitCode}}",
        name,
    ])
    .await
    {
        Ok(s) => {
            let mut it = s.split_whitespace();
            let st = it.next().unwrap_or("").to_string();
            let code = it.next().unwrap_or("0");
            if st == "exited" || st == "dead" {
                format!("exited (code {code})")
            } else {
                st
            }
        }
        Err(_) => "missing".into(),
    }
}

// ---------------- services ----------------

#[cfg(test)]
pub fn python_start_for_tests(dir: &Path) -> (String, String) {
    crate::dockerfile::python_start(dir)
}

#[cfg(test)]
pub fn generated_dockerfile_for_tests(s: &Service) -> Result<String> {
    crate::dockerfile::generate(s)
}

#[cfg(test)]
pub fn node_default_start_for_tests(dir: &Path) -> (String, String) {
    crate::dockerfile::node_default_start(dir)
}

pub async fn build_service(s: &Service, names: &Names, hub: &Hub) -> Result<String> {
    if let Some(img) = &s.image {
        return Ok(img.clone());
    }
    let tag = names.image(&s.name);
    let id = format!("svc:{}", s.name);
    hub.update(&id, "building", None, serde_json::Value::Null);
    let result = match if s.generated_dockerfile {
        None
    } else {
        s.dockerfile.as_ref()
    } {
        Some(df) => {
            let mut child = Command::new("docker")
                .args(["build", "-t", &tag, "-f"])
                .arg(s.path.join(df))
                .arg(s.context.as_ref().unwrap_or(&s.path))
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            stream_child(&mut child, hub, &s.name).await
        }
        None => {
            build_with_stdin(
                &tag,
                s.context.as_ref().unwrap_or(&s.path),
                &crate::dockerfile::generate(s)?,
                hub,
                &s.name,
            )
            .await
        }
    };
    // the project's own Dockerfile failed (old base image, missing build files …):
    // retry once with an image generated from the detected language, and say so
    let result = match result {
        Err(e)
            if !s.generated_dockerfile
                && s.dockerfile.is_some()
                && crate::project::detect_source_lang(&s.path).is_some() =>
        {
            let first: String = e
                .to_string()
                .lines()
                .rev()
                .find(|l| l.contains("ERROR") || l.contains("error"))
                .unwrap_or("")
                .chars()
                .take(160)
                .collect();
            hub.phase(format!(
                "{}: its Dockerfile failed ({first}); retrying with a generated image",
                s.name
            ));
            let mut g = s.clone();
            g.lang = crate::project::detect_source_lang(&s.path);
            g.dockerfile = None;
            g.generated_dockerfile = true;
            let retry = build_with_stdin(
                &tag,
                &g.path,
                &crate::dockerfile::generate(&g)?,
                hub,
                &s.name,
            )
            .await;
            if retry.is_ok() {
                hub.update(&id, "built", None, serde_json::json!({"image": tag, "note": "project Dockerfile failed; generated image used"}));
            }
            retry
        }
        other => other,
    };
    if let Err(e) = result {
        hub.update(
            &id,
            "failed",
            None,
            serde_json::json!({"error": e.to_string()}),
        );
        return Err(e);
    }
    hub.update(&id, "built", None, serde_json::json!({"image": tag}));
    Ok(tag)
}

/// Reads a .env file (KEY=VALUE, optional quotes, # comments).
pub fn read_env_file(path: &Path) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    if let Ok(text) = std::fs::read_to_string(path) {
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let line = line.strip_prefix("export ").unwrap_or(line);
            if let Some((k, v)) = line.split_once('=') {
                let v = v.trim();
                let v = v
                    .strip_prefix('"')
                    .and_then(|v| v.strip_suffix('"'))
                    .or_else(|| v.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                    .unwrap_or(v);
                m.insert(k.trim().to_string(), v.to_string());
            }
        }
    }
    m
}

/// Starts every replica of a service in the shared namespace with its env.
/// Writes env vars to a temporary 0600 file passed via `--env-file` so secret values
/// never appear on host command lines (`ps`) or exceed OS argv limits.
#[allow(clippy::too_many_arguments)]
pub async fn run_service(
    p: &Project,
    idx: usize,
    image: &str,
    env: &BTreeMap<String, String>,
    names: &Names,
    aws_dir: &Path,
    aws_port: u16,
    mail_port: u16,
    hub: &Hub,
) -> Result<()> {
    let s = &p.services[idx];
    let net = format!("container:{}", names.aws());
    let label = format!("prodview={}", names.project);
    let env_dir = data_dir(&names.project);
    std::fs::create_dir_all(&env_dir)?;
    for r in 0..s.replicas.max(1) {
        let port = plan::service_port_avoiding(p, idx, r, aws_port, mail_port);
        let name = names.svc(&s.name, r);
        let _ = docker(&["rm", "-f", &name]).await;
        let mut env = env.clone();
        env.insert("PORT".into(), port.to_string());
        env.insert("ENCORE_LISTEN_ADDR".into(), format!("0.0.0.0:{port}"));
        env.insert("PRODVIEW_REPLICA".into(), r.to_string());
        let env_path = env_dir.join(format!("env-{}-{r}", slug(&s.name)));
        let env_body: String = env
            .iter()
            .map(|(k, v)| format!("{k}={}\n", v.replace(['\r', '\n'], "")))
            .collect();
        std::fs::write(&env_path, env_body)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&env_path, std::fs::Permissions::from_mode(0o600));
        }
        let mut args: Vec<String> = vec![
            "run".into(),
            "-d".into(),
            "--name".into(),
            name.clone(),
            "--network".into(),
            net.clone(),
            "--label".into(),
            label.clone(),
            "-v".into(),
            format!("{}:/prodview-aws:ro", aws_dir.display()),
            "--cpus".into(),
            format!("{:.2}", s.cpu as f64 / 1024.0),
            "--memory".into(),
            format!("{}m", s.memory.max(128)),
            "--env-file".into(),
            env_path.display().to_string(),
            image.into(),
        ];
        if let (Some(c), Some(_)) = (&s.command, &s.dockerfile) {
            args.extend(["sh".into(), "-c".into(), c.clone()]);
        }
        let refs: Vec<&str> = args.iter().map(|x| x.as_str()).collect();
        let res = docker(&refs)
            .await
            .with_context(|| format!("starting {name}"));
        let _ = std::fs::remove_file(&env_path);
        res?;
        tail_logs(hub, name, s.name.clone());
    }
    hub.update(
        &format!("svc:{}", s.name),
        "starting",
        None,
        serde_json::Value::Null,
    );
    Ok(())
}

/// Streams a container's logs into the hub until it exits.
pub fn tail_logs(hub: &Hub, container: String, as_name: String) {
    let hub = hub.clone();
    tokio::spawn(async move {
        let Ok(mut child) = Command::new("docker")
            .args(["logs", "-f", "--tail", "50", &container])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        else {
            return;
        };
        let out = child.stdout.take().unwrap();
        let err = child.stderr.take().unwrap();
        let h2 = hub.clone();
        let n2 = as_name.clone();
        tokio::spawn(async move {
            let mut l = BufReader::new(err).lines();
            while let Ok(Some(x)) = l.next_line().await {
                h2.log(&n2, x);
            }
        });
        let mut l = BufReader::new(out).lines();
        while let Ok(Some(x)) = l.next_line().await {
            hub.log(&as_name, x);
        }
    });
}

pub async fn down(project: &str) -> Result<usize> {
    let ids = docker(&[
        "ps",
        "-aq",
        "--filter",
        &format!("label=prodview={project}"),
    ])
    .await?;
    let ids: Vec<&str> = ids.lines().filter(|l| !l.is_empty()).collect();
    if !ids.is_empty() {
        let mut args = vec!["rm", "-f"];
        args.extend(ids.iter());
        docker(&args).await?;
    }
    let _ = docker(&["network", "rm", &format!("pv-{project}-net")]).await;
    Ok(ids.len())
}
