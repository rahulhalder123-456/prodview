//! Discovers a project's architecture from what is on disk, with no config:
//!   docker-compose files   services, ports, datastores (by image)
//!   .env / .env.* files    datastores and external systems (by URL and key name)
//!   dependency manifests   database / cache / storage / queue drivers in use
//! Everything that points outside the machine is reported as an external system and
//! blanked inside the simulation, so a load test never reaches a real one.

use crate::project::{Database, Named, Project};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Default)]
pub struct Analysis {
    /// config files that hard-code database credentials (env settings cannot rewire them)
    pub hardcoded_db: Vec<String>,
    /// (user, password, database) read from a hard-coded config, when all are literal.
    pub hardcoded_login: Option<(String, String, String)>,
    /// datastores found and why: ("postgres", "DATABASE_URL in .env")
    pub datastores: Vec<(String, String)>,
    /// env keys pointing at real systems outside the simulation, with a short kind
    pub external: Vec<(String, String)>,
    /// drivers / SDKs seen in dependency files
    pub drivers: BTreeSet<String>,
    /// frameworks seen
    pub frameworks: BTreeSet<String>,
    /// migration tool detected, if any
    pub migrations: Option<String>,
    /// folder of plain .sql migrations, when that is the tool
    pub migrations_dir: Option<PathBuf>,
    /// the project's own migrate command (from package.json scripts), run before .sql files
    pub migrate_cmd: Option<String>,
    pub env_files: Vec<String>,
    pub compose_services: Vec<String>,
    /// Required secret-like env keys seen in `.env.sample`/`.env.example` (e.g. `HMAC_KEY`).
    pub sample_secret_keys: BTreeSet<String>,
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap_or_default()
}

/// Keys that list inbound browser origins, not outbound APIs to redirect to the mock.
pub fn is_cors_allowlist_key(key: &str) -> bool {
    matches!(
        key.to_uppercase().as_str(),
        "CORS_ORIGIN"
            | "CORS_ORIGINS"
            | "ALLOWED_ORIGINS"
            | "ACCESS_CONTROL_ALLOW_ORIGIN"
            | "CSRF_TRUSTED_ORIGINS"
    )
}

/// What an env value points at, if it is a connection string or URL.
pub fn classify(key: &str, value: &str) -> Option<&'static str> {
    let v = value.trim().to_lowercase();
    let k = key.to_uppercase();
    if v.is_empty() || is_cors_allowlist_key(&k) {
        return None;
    }
    let v_nojdbc = v.strip_prefix("jdbc:").unwrap_or(&v);
    let scheme = |p: &str| {
        v_nojdbc.starts_with(&format!("{p}://")) || v_nojdbc.starts_with(&format!("{p}+"))
    };
    let has_host = v_nojdbc.contains("://")
        && crate::safety::hosts_of(&v)
            .iter()
            .any(|h| !h.trim().is_empty());
    if (scheme("postgres") || scheme("postgresql")) && has_host || k == "PGHOST" {
        Some("postgres")
    } else if (scheme("mysql") || scheme("mysql2") || scheme("mariadb")) && has_host {
        Some("mysql")
    } else if (scheme("mongodb") || v_nojdbc.starts_with("mongodb+srv://")) && has_host {
        Some("mongodb")
    } else if (scheme("redis") || scheme("rediss") || scheme("valkey")) && has_host {
        Some("redis")
    } else if (scheme("amqp") || scheme("amqps")) && has_host {
        Some("rabbitmq")
    } else if (scheme("smtp") || scheme("smtps")) && has_host
        || (crate::safety::is_mail_host_key(&k)
            && !crate::safety::is_email_address(&v)
            && !crate::safety::is_non_host_value(&v))
    {
        Some("smtp")
    } else if k.contains("KAFKA_BROKERS") || k.contains("KAFKA_BOOTSTRAP") {
        Some("kafka")
    } else if (v.contains("http://")
        || v.contains("https://")
        || v.contains("ws://")
        || v.contains("wss://"))
        && has_host
    {
        Some("http")
    } else {
        None
    }
}

fn is_local(value: &str) -> bool {
    let urls = crate::safety::embedded_urls(value);
    if urls.is_empty() {
        // SMTP_HOST=smtp.gmail.com, DB_HOST=… : the value itself is the host
        return crate::safety::is_local_host(value.trim().split(':').next().unwrap_or(""));
    }
    urls.iter().all(|u| {
        let hosts = crate::safety::hosts_of(u);
        hosts.iter().all(|h| crate::safety::is_local_host(h))
    })
}

const EPHEMERAL_SECRET_KEYS: &[&str] = &[
    "HMAC_KEY",
    "JWT_SECRET",
    "JWT_SECRET_KEY",
    "JWT_SIGNING_KEY",
    "SECRET_KEY",
    "TOKEN_SECRET",
    "TOKEN_SECRET_KEY",
    "AUTH_SECRET",
    "ACCESS_TOKEN_SECRET",
    "SESSION_SECRET",
    "APP_SECRET",
    "NEXTAUTH_SECRET",
];

pub fn analyze(root: &Path, service_dirs: &[PathBuf]) -> Analysis {
    let mut a = Analysis::default();
    let mut dirs: Vec<PathBuf> = vec![root.to_path_buf()];
    for d in service_dirs {
        if !dirs.contains(d) {
            dirs.push(d.clone());
        }
    }
    // --- env files ---
    let mut seen_keys = BTreeSet::new();
    for dir in &dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                let n = p
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                n == ".env" || (n.starts_with(".env.") && !n.ends_with(".swp"))
            })
            .collect();
        files.sort();
        for f in files {
            let name = f
                .strip_prefix(root)
                .unwrap_or(&f)
                .display()
                .to_string()
                .replace('\\', "/");
            a.env_files.push(name.clone());
            let production_like = name.contains("prod");
            let sample_like =
                name.contains("sample") || name.contains("example") || name.contains("template");
            for (k, v) in crate::runtime::read_env_file(&f) {
                if sample_like && EPHEMERAL_SECRET_KEYS.contains(&k.to_uppercase().as_str()) {
                    a.sample_secret_keys.insert(k.clone());
                }
                let Some(kind) = classify(&k, &v) else {
                    continue;
                };
                if matches!(
                    kind,
                    "postgres" | "mysql" | "mongodb" | "redis" | "rabbitmq" | "kafka"
                ) && !production_like
                    && !a.datastores.iter().any(|(d, _)| d == kind)
                {
                    a.datastores
                        .push((kind.to_string(), format!("{k} in {name}")));
                }
                // files the simulation can load: .env (+ local/development), or the shipped
                // example when there is no .env (it is then used as the env file)
                let example = [
                    ".env.example",
                    ".env.sample",
                    ".env.template",
                    ".env.dist",
                    "example.env",
                ]
                .iter()
                .any(|x| name.ends_with(x));
                let loaded = name.ends_with(".env")
                    || name.ends_with(".env.local")
                    || name.ends_with(".env.development")
                    || (example && !f.parent().map(|d| d.join(".env").exists()).unwrap_or(false));
                if loaded && !is_local(&v) && seen_keys.insert(k.clone()) {
                    a.external.push((k.clone(), kind.to_string()));
                }
            }
        }
    }
    // --- compose ---
    for dir in &dirs {
        for f in [
            "docker-compose.yml",
            "docker-compose.yaml",
            "compose.yml",
            "compose.yaml",
            "docker-compose.dev.yml",
        ] {
            let text = read(&dir.join(f));
            if text.is_empty() {
                continue;
            }
            for line in text.lines() {
                let t = line.trim();
                if let Some(img) = t.strip_prefix("image:") {
                    let img = img
                        .trim()
                        .trim_matches(|c| c == '"' || c == '\'')
                        .to_lowercase();
                    for (needle, kind) in [
                        ("postgres", "postgres"),
                        ("postgis", "postgres"),
                        ("mysql", "mysql"),
                        ("mariadb", "mysql"),
                        ("mongo", "mongodb"),
                        ("redis", "redis"),
                        ("valkey", "redis"),
                        ("rabbitmq", "rabbitmq"),
                        ("kafka", "kafka"),
                        ("minio", "s3"),
                    ] {
                        if img.contains(needle) && !a.datastores.iter().any(|(d, _)| d == kind) {
                            a.datastores
                                .push((kind.into(), format!("image {img} in {f}")));
                        }
                    }
                }
                // top-level service names: two-space indented keys under services:
                if line.starts_with("  ")
                    && !line.starts_with("   ")
                    && t.ends_with(':')
                    && !t.starts_with('#')
                {
                    a.compose_services.push(t.trim_end_matches(':').to_string());
                }
            }
        }
    }
    // --- dependency manifests ---
    let prisma_provider_re =
        regex::Regex::new(r#"provider\s*=\s*"(postgresql|postgres|mysql|sqlite|mongodb)""#)
            .unwrap();
    for dir in &dirs {
        let deps = [
            read(&dir.join("requirements.txt")),
            read(&dir.join("pyproject.toml")),
            read(&dir.join("Pipfile")),
            read(&dir.join("package.json")),
            read(&dir.join("Cargo.toml")),
            read(&dir.join("go.mod")),
            read(&dir.join("Gemfile")),
            read(&dir.join("composer.json")),
            read(&dir.join("pom.xml")),
            read(&dir.join("build.gradle")),
            read(&dir.join("build.gradle.kts")),
            read(&dir.join("mix.exs")),
        ]
        .join("\n")
        .to_lowercase();
        let checks: &[(&str, &str)] = &[
            ("psycopg", "postgres"),
            ("psycopg2", "postgres"),
            ("psycopg2-binary", "postgres"),
            ("psycopg-binary", "postgres"),
            ("asyncpg", "postgres"),
            ("pg8000", "postgres"),
            ("\"pg\"", "postgres"),
            ("postgres", "postgres"),
            ("pgx", "postgres"),
            ("lib/pq", "postgres"),
            ("tokio-postgres", "postgres"),
            ("deadpool-postgres", "postgres"),
            ("gorm.io/driver/postgres", "postgres"),
            ("pymysql", "mysql"),
            ("mysqlclient", "mysql"),
            ("mysql2", "mysql"),
            ("\"mysql\"", "mysql"),
            ("mysql-connector-python", "mysql"),
            ("aiomysql", "mysql"),
            ("go-sql-driver/mysql", "mysql"),
            ("gorm.io/driver/mysql", "mysql"),
            ("mysql_async", "mysql"),
            ("pymongo", "mongodb"),
            ("mongoose", "mongodb"),
            ("motor", "mongodb"),
            ("\"mongodb\"", "mongodb"),
            ("mongo-driver", "mongodb"),
            ("redis", "redis"),
            ("ioredis", "redis"),
            ("go-redis", "redis"),
            ("valkey", "redis"),
            ("fred", "redis"),
            ("boto3", "s3"),
            ("@aws-sdk/client-s3", "s3"),
            ("aws-sdk-s3", "s3"),
            ("aws-sdk-go", "s3"),
            ("minio", "s3"),
            ("celery", "queue"),
            ("bullmq", "queue"),
            ("\"bull\"", "queue"),
            ("sidekiq", "queue"),
            ("@aws-sdk/client-sqs", "queue"),
            ("kafkajs", "kafka"),
            ("confluent-kafka", "kafka"),
            ("sarama", "kafka"),
            ("rdkafka", "kafka"),
            ("amqplib", "rabbitmq"),
            ("aio-pika", "rabbitmq"),
            ("pika", "rabbitmq"),
            ("lapin", "rabbitmq"),
            ("@aws-sdk/client-sns", "sns"),
        ];
        // whole dependency names only: "pypika" is not "pika", "@prisma/client" is not "prisma-x"
        let word = |n: &str| {
            if n.starts_with('"') {
                return deps.contains(n);
            }
            let re = regex::Regex::new(&format!(
                r"(^|[^a-z0-9_.-]){}($|[^a-z0-9_])",
                regex::escape(n)
            ))
            .unwrap();
            re.is_match(&deps)
        };
        for (needle, kind) in checks {
            if word(needle) {
                a.drivers.insert(kind.to_string());
            }
        }
        // sqlx inspects its Cargo.toml feature list so we don't guess postgres for a mysql crate
        if word("sqlx") {
            if deps.contains("\"mysql\"") {
                a.drivers.insert("mysql".into());
            } else {
                a.drivers.insert("postgres".into());
            }
        }
        // Also check config structs / env references in Cargo.toml or ormconfig.json
        if dir.join("ormconfig.json").exists() || dir.join("ormconfig.json.example").exists() {
            let orm = format!(
                "{}{}",
                read(&dir.join("ormconfig.json")),
                read(&dir.join("ormconfig.json.example"))
            )
            .to_lowercase();
            if orm.contains("\"mysql\"") {
                a.drivers.insert("mysql".into());
            }
            if orm.contains("\"postgres\"") {
                a.drivers.insert("postgres".into());
            }
            if orm.contains("\"mongodb\"") {
                a.drivers.insert("mongodb".into());
            }
        }
        // Prisma: the schema can live anywhere (prisma/, src/prisma/ …); its provider names the database
        if let Some(schema) = walkdir::WalkDir::new(dir)
            .max_depth(4)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| {
                !e.path().components().any(|c| {
                    matches!(
                        c.as_os_str().to_str(),
                        Some("node_modules" | ".git" | "target" | "dist")
                    )
                })
            })
            .find(|e| e.file_name() == "schema.prisma")
            .map(|e| e.path().to_path_buf())
        {
            let text = read(&schema);
            let provider = prisma_provider_re.captures(&text).map(|c| c[1].to_string());
            if let Some(pv) = provider {
                let kind = match pv.as_str() {
                    "postgresql" | "postgres" => "postgres",
                    other => {
                        if other == "mongodb" {
                            "mongodb"
                        } else {
                            other
                        }
                    }
                };
                if kind != "sqlite" {
                    a.drivers.insert(kind.to_string());
                }
            }
            let rel = schema
                .strip_prefix(dir)
                .map(|p| p.display().to_string().replace('\\', "/"))
                .unwrap_or_default();
            let has_migrations = schema
                .parent()
                .map(|p| p.join("migrations").is_dir())
                .unwrap_or(false);
            a.migrations = Some("prisma".into());
            // no migrations folder → push the schema as is
            a.migrate_cmd = Some(if has_migrations {
                format!("npx prisma migrate deploy --schema {rel}")
            } else {
                format!("npx prisma db push --skip-generate --schema {rel}")
            });
        }
        for (needle, fw) in [
            ("fastapi", "FastAPI"),
            ("django", "Django"),
            ("flask", "Flask"),
            ("express", "Express"),
            ("@nestjs/core", "NestJS"),
            ("fastify", "Fastify"),
            ("next", "Next.js"),
            ("axum", "Axum"),
            ("actix-web", "Actix"),
            ("gin-gonic", "Gin"),
            ("labstack/echo", "Echo"),
            ("loopback", "LoopBack"),
            ("rails", "Rails"),
            ("laravel", "Laravel"),
            ("spring-boot", "Spring Boot"),
            ("phoenix", "Phoenix"),
            ("aspnet", "ASP.NET"),
        ] {
            let matched = if needle.starts_with('@') || needle.contains('/') || needle.contains('-')
            {
                deps.contains(needle)
            } else {
                word(needle)
            };
            if matched {
                a.frameworks.insert(fw.to_string());
            }
        }
        // package.json "migrate"-style scripts: LoopBack, TypeORM, Knex, Sequelize, Prisma …
        if a.migrate_cmd.is_none() {
            if let Ok(pkg) =
                serde_json::from_str::<serde_json::Value>(&read(&dir.join("package.json")))
            {
                for key in [
                    "migrate",
                    "db:migrate",
                    "migration:run",
                    "migrations:run",
                    "migrate:deploy",
                    "migrate:latest",
                    "typeorm:migrate",
                    "prisma:migrate",
                ] {
                    if pkg["scripts"].get(key).is_some() {
                        // --ignore-scripts skips pre-hooks such as a rebuild the runtime image cannot do
                        a.migrate_cmd = Some(format!("npm run {key} --ignore-scripts"));
                        break;
                    }
                }
            }
        }
        if a.migrations.is_none() {
            if dir.join("alembic.ini").exists() {
                a.migrations = Some("alembic".into());
            } else if dir.join("manage.py").exists() {
                a.migrations = Some("django".into());
            } else {
                for sub in [
                    "migrations",
                    "db/migrations",
                    "database/migrations",
                    "sql/migrations",
                    "supabase/migrations",
                    "schema/migrations",
                    "sql",
                ] {
                    let d = dir.join(sub);
                    let has_sql = std::fs::read_dir(&d)
                        .map(|r| {
                            r.filter_map(|e| e.ok())
                                .any(|e| e.path().extension().is_some_and(|x| x == "sql"))
                        })
                        .unwrap_or(false);
                    if has_sql {
                        a.migrations = Some(format!("sql files in {sub}/"));
                        a.migrations_dir = Some(d);
                        break;
                    }
                }
            }
        }
    }
    // a driver with no configured URL still means the app needs that datastore
    for d in a.drivers.clone() {
        if matches!(d.as_str(), "postgres" | "mysql" | "mongodb" | "redis")
            && !a.datastores.iter().any(|(k, _)| *k == d)
        {
            a.datastores
                .push((d.clone(), "driver in dependencies".into()));
        }
    }
    // database settings written into code, not read from the environment
    let name_re = regex::Regex::new(r"(?i)(db|database|knexfile|ormconfig|sequelize|datasource|settings|config)[^/\\]*\.(js|ts|json|py|ya?ml)$").unwrap();
    let pw_re =
        regex::Regex::new(r#"(?i)\b(password|passwd|pwd)\b\s*["']?\s*[:=]\s*["'][^"'$]{1,}["']"#)
            .unwrap();
    for dir in &dirs {
        for e in walkdir::WalkDir::new(dir)
            .max_depth(4)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            let p = e.path();
            if p.components().any(|c| {
                matches!(
                    c.as_os_str().to_str(),
                    Some(
                        "node_modules"
                            | ".venv"
                            | "venv"
                            | ".git"
                            | "target"
                            | "dist"
                            | "tests"
                            | "test"
                    )
                )
            }) {
                continue;
            }
            if !e.file_type().is_file() || !name_re.is_match(&p.to_string_lossy()) {
                continue;
            }
            let text = read(p);
            let local = text.contains("localhost") || text.contains("127.0.0.1");
            let reads_env = text.contains("process.env")
                || text.contains("os.environ")
                || text.contains("getenv")
                || text.contains("env(");
            if local && !reads_env && pw_re.is_match(&text) {
                let rel = p
                    .strip_prefix(root)
                    .map(|r| r.display().to_string().replace('\\', "/"))
                    .unwrap_or_default();
                if !a.hardcoded_db.contains(&rel) {
                    a.hardcoded_db.push(rel);
                }
                let field = |keys: &str| {
                    regex::Regex::new(&format!(
                        r#"(?i)\b(?:{keys})\b\s*["']?\s*[:=]\s*["']([^"'$]+)["']"#
                    ))
                    .ok()
                    .and_then(|r| r.captures(&text).map(|c| c[1].to_string()))
                };
                if a.hardcoded_login.is_none() {
                    if let (Some(u), Some(pw), Some(db)) = (
                        field("user|username|db_user"),
                        field("password|passwd|pwd|db_password"),
                        field("db|database|dbname|db_name"),
                    ) {
                        a.hardcoded_login = Some((u, pw, db));
                    }
                }
            }
        }
    }
    a
}

/// Fills in what a project without a prodview.toml is missing: datastores the code
/// needs, an S3 bucket when an S3 SDK is used, env wiring, and isolation of every
/// external system.
pub fn apply(p: &mut Project, a: &Analysis) {
    let env_key_for = |kind: &str| -> Option<String> {
        a.datastores
            .iter()
            .find(|(k, _)| k == kind)
            .and_then(|(_, why)| {
                why.split(' ')
                    .next()
                    .filter(|k| k.chars().all(|c| c.is_ascii_uppercase() || c == '_'))
                    .map(String::from)
            })
    };
    if p.databases.is_empty() {
        let found: Vec<&str> = ["postgres", "mysql", "mongodb"]
            .into_iter()
            .filter(|kind| a.datastores.iter().any(|(k, _)| k == kind))
            .collect();
        let multi = found.len() > 1;
        for kind in found {
            let default_env = if kind == "mongodb" {
                "MONGODB_URI"
            } else {
                "DATABASE_URL"
            };
            let name = if multi {
                kind.to_string()
            } else {
                "app".to_string()
            };
            p.databases.push(Database {
                name,
                engine: kind.into(),
                env: env_key_for(kind).or(Some(default_env.into())),
                url_template: None,
                services: vec![],
                seed: None,
                fixtures: vec![],
                migrate: None,
                app_login: a
                    .hardcoded_login
                    .as_ref()
                    .filter(|_| !multi && kind != "mongodb")
                    .map(|(u, pw, _)| (u.clone(), pw.clone())),
            });
            if let Some((_, _, db)) = a
                .hardcoded_login
                .as_ref()
                .filter(|_| !multi && kind != "mongodb")
            {
                if db.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    p.databases.last_mut().unwrap().name = db.clone();
                }
            }
        }
    }
    if p.caches.is_empty() && a.datastores.iter().any(|(k, _)| k == "redis") {
        p.caches.push(Named {
            name: "cache".into(),
            env: env_key_for("redis").or(Some("REDIS_URL".into())),
            services: vec![],
            value: None,
        });
    }
    if p.buckets.is_empty() && a.drivers.contains("s3") {
        p.buckets.push(Named {
            name: "uploads".into(),
            env: None,
            services: vec![],
            value: None,
        });
    }
    let mut p_mail = false;
    // isolation: blank every external system unless the service sets it explicitly
    let wired: BTreeSet<String> = p
        .databases
        .iter()
        .filter_map(|d| d.env.clone())
        .chain(p.caches.iter().filter_map(|c| c.env.clone()))
        .collect();
    for s in &mut p.services {
        if s.env_file.is_none() {
            // no .env: use the example the project ships, as `cp .env.example .env` would
            // (external systems in it are still isolated and the safety guard still applies)
            s.env_file = [
                ".env",
                ".env.example",
                ".env.sample",
                ".env.template",
                ".env.dist",
                "example.env",
            ]
            .iter()
            .find(|f| s.path.join(f).exists())
            .map(|f| f.to_string());
        }
        let env_vals = s
            .env_file
            .as_ref()
            .map(|f| crate::runtime::read_env_file(&s.path.join(f)))
            .unwrap_or_default();
        for (k, kind) in &a.external {
            if wired.contains(k) || s.env.contains_key(k) {
                continue;
            }
            if kind == "smtp" {
                let ku = k.to_uppercase();
                if ku.ends_with("_URL") || ku.ends_with("_URI") {
                    s.env.insert(
                        k.clone(),
                        format!("smtp://127.0.0.1:{}", crate::runtime::SMTP_PORT),
                    );
                } else {
                    // email goes to the simulated mailbox instead of the real server
                    let prefix =
                        crate::safety::mail_key_prefix(k).unwrap_or_else(|| "SMTP_".to_string());
                    let orig = env_vals.get(k).map(String::as_str).unwrap_or("");
                    let has_port = orig.rsplit_once(':').is_some_and(|(_, p)| {
                        !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())
                    });
                    s.env.insert(
                        k.clone(),
                        if has_port {
                            format!("127.0.0.1:{}", crate::runtime::SMTP_PORT)
                        } else {
                            "127.0.0.1".into()
                        },
                    );
                    s.env.insert(
                        format!("{prefix}PORT"),
                        crate::runtime::SMTP_PORT.to_string(),
                    );
                    for user in ["USERNAME", "USER", "HOST_USER"] {
                        s.env.insert(format!("{prefix}{user}"), "prodview".into());
                    }
                    for pass in ["PASSWORD", "HOST_PASSWORD", "PASS"] {
                        s.env.insert(format!("{prefix}{pass}"), "prodview".into());
                    }
                }
                p_mail = true;
            }
            // other externals are rewritten to the local mock API or datastore when the
            // environment is built (provision::service_env): present, but never real
        }
    }
    // an app with email settings (even empty ones) gets the mailbox
    for s in &p.services {
        if let Some(f) = &s.env_file {
            if crate::runtime::read_env_file(&s.path.join(f))
                .keys()
                .any(|k| crate::safety::is_mail_host_key(k))
            {
                p_mail = true;
            }
        }
    }
    if p_mail {
        p.mail = true;
    }
}

/// Human-readable summary for `prodview analyze`.
pub fn report(p: &Project, a: &Analysis) -> String {
    let mut o = String::new();
    o += &format!("{}\n", p.name);
    o += &format!(
        "  frameworks   {}\n",
        if a.frameworks.is_empty() {
            "unknown".into()
        } else {
            a.frameworks.iter().cloned().collect::<Vec<_>>().join(", ")
        }
    );
    for (i, s) in p.services.iter().enumerate() {
        o += &format!(
            "  service      {} ({:?}) port {} routes {:?}{}\n",
            s.name,
            s.lang,
            crate::plan::service_port(p, i, 0),
            s.routes,
            s.dockerfile
                .as_deref()
                .map(|d| format!(", built from {d}"))
                .unwrap_or_else(|| ", image generated".into())
        );
        if let Some(w) = &s.dockerfile_warning {
            o += &format!("    warning    {w}\n");
        }
    }
    for (k, why) in &a.datastores {
        o += &format!("  datastore    {k:<9} ({why})\n");
    }
    if !a.drivers.is_empty() {
        o += &format!(
            "  drivers      {}\n",
            a.drivers.iter().cloned().collect::<Vec<_>>().join(", ")
        );
    }
    let mig = match (&a.migrate_cmd, &a.migrations) {
        (Some(c), Some(m)) => format!("`{c}`, then {m}"),
        (Some(c), None) => format!("`{c}`"),
        (None, Some(m)) => m.clone(),
        (None, None) => "none found (schema comes from the app at start-up, or a seed file)".into(),
    };
    o += &format!("  migrations   {mig}\n");
    for f in &a.hardcoded_db {
        o += &format!("    warning    {f} hard-codes database credentials: environment settings cannot redirect it. Postgres accepts any password and listens on 5432; for MySQL set the app's user/password to root/prodview (port 3306) or read them from env.\n");
    }
    if !a.env_files.is_empty() {
        o += &format!("  env files    {}\n", a.env_files.join(", "));
    }
    let mut ext: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (k, kind) in &a.external {
        ext.entry(kind.clone()).or_default().push(k.clone());
    }
    for (kind, keys) in ext {
        let fate = if kind != "smtp" {
            if kind == "http" {
                "→ answered by the local mock API (nothing real is contacted)"
            } else {
                "→ pointed at the local simulated datastore"
            }
        } else if kind == "smtp" {
            "→ simulated mailbox (no real email is sent)"
        } else {
            "→ isolated (blanked in the simulation)"
        };
        o += &format!("  external     {kind:<9} {}  {fate}\n", keys.join(", "));
    }
    o
}
