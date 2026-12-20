//! prodview: see what any backend looks like in production, locally and live.
//!
//!   prodview plan [DIR]   show the AWS environment the project would get
//!   prodview cost [DIR]   monthly AWS estimate for that environment
//!   prodview up   [DIR]   build + provision it on the AWS Emulator, run it, open the dashboard
//!   prodview down [DIR]   remove the project's containers
//!   prodview init [DIR]   write a prodview.toml from what was detected

mod analyze;
mod auth;
mod aws;
mod chaos;
mod cost;
mod dashboard;
mod dbwatch;
mod discover;
mod fakedata;
mod flows;
mod hub;
mod learn;
mod mock;
mod mongoschema;
mod plan;
mod project;
mod provision;
mod rca;
mod review;
mod runtime;
mod safety;
mod scenario;
mod sizing;
#[cfg(test)]
mod tests;
mod traffic;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "prodview",
    version,
    about = "Simulate any backend's production cloud locally on the AWS Emulator and watch it live"
)]
struct Cli {
    /// With no command, prodview runs `up` in the current folder.
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(clap::Args, Clone)]
struct RunOpts {
    /// Dashboard port
    #[arg(long, default_value_t = 7700)]
    port: u16,
    /// Simulated load balancer port (send your own traffic here)
    #[arg(long, default_value_t = 7780)]
    alb_port: u16,
    /// AWS Emulator port
    #[arg(long, default_value_t = 9297)]
    aws_port: u16,
    /// Run even if a service would connect to a database that is not the simulation's
    #[arg(long)]
    allow_external: bool,
    /// Disable Docker internal-network egress isolation (allows containers to reach the internet)
    #[arg(long)]
    allow_egress: bool,
    /// Ignore repo Dockerfiles and build using prodview's generated Dockerfiles
    #[arg(long)]
    generated_dockerfile: bool,
    /// Local port for the simulated mailbox UI (when SMTP is detected)
    #[arg(long, default_value_t = runtime::MAIL_UI_PORT)]
    mail_port: u16,
}

#[derive(Subcommand)]
enum Cmd {
    /// Check Docker, ports, cached images, and host environment readiness
    Doctor {
        #[arg(long, default_value_t = 7700)]
        port: u16,
        #[arg(long, default_value_t = 7780)]
        alb_port: u16,
        #[arg(long, default_value_t = 9297)]
        aws_port: u16,
        #[arg(long, default_value_t = runtime::MAIL_UI_PORT)]
        mail_port: u16,
    },
    /// Analyse the project: services, datastores, migrations, external systems
    Analyze {
        #[arg(default_value = ".")]
        dir: PathBuf,
    },
    /// Learn the statistical shape of a real database (aggregates only) for fake data
    Learn {
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// Env key holding the database URL (read from the service's env file), or a URL
        #[arg(long, default_value = "DATABASE_URL")]
        from: String,
    },
    /// Learn user journeys from access logs (Markov chain of page sequences)
    LearnFlows {
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// Access log file(s): nginx/Apache, uvicorn/gunicorn, or JSON lines
        #[arg(long = "log", required = true)]
        logs: Vec<PathBuf>,
    },
    /// Show the AWS environment the project would get
    Plan {
        #[arg(default_value = ".")]
        dir: PathBuf,
    },
    /// Monthly AWS cost estimate for the planned environment
    Cost {
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// Sustained requests per second to price in
        #[arg(long, default_value_t = 0.0)]
        rps: f64,
        /// Optional JSON file overriding built-in unit prices (e.g. negotiated EDP / live export)
        #[arg(long)]
        pricing_file: Option<PathBuf>,
    },
    /// Build, provision on the AWS Emulator, run, and open the live dashboard
    Up {
        #[arg(default_value = ".")]
        dir: PathBuf,
        #[command(flatten)]
        opts: RunOpts,
        /// Reuse existing service images instead of rebuilding
        #[arg(long)]
        no_build: bool,
        /// Start the traffic simulator right away
        #[arg(long)]
        traffic: bool,
        /// Do not open a browser
        #[arg(long)]
        no_open: bool,
    },
    /// Architecture review of the plan (no containers started)
    Review {
        #[arg(default_value = ".")]
        dir: PathBuf,
    },
    /// CI check: bring up, run every journey, score, print a report, tear down; exit 1 on high findings
    Check {
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// Seconds of traffic
        #[arg(long, default_value_t = 60)]
        seconds: u64,
        /// Concurrent simulated users
        #[arg(long, default_value_t = 10)]
        users: u32,
        /// Print the full JSON report (otherwise a readable summary)
        #[arg(long)]
        json: bool,
        /// Reuse existing service images instead of rebuilding
        #[arg(long)]
        no_build: bool,
        /// Compare results against a prior `prodview check --json` report
        #[arg(long)]
        baseline: Option<PathBuf>,
        #[command(flatten)]
        opts: RunOpts,
    },
    /// Remove the project's containers and isolated network
    Down {
        #[arg(default_value = ".")]
        dir: PathBuf,
    },
    /// Write a prodview.toml from what was detected
    Init {
        #[arg(default_value = ".")]
        dir: PathBuf,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let default_opts = RunOpts {
        port: 7700,
        alb_port: 7780,
        aws_port: 9297,
        allow_external: false,
        allow_egress: false,
        generated_dockerfile: false,
        mail_port: runtime::MAIL_UI_PORT,
    };
    let cmd = Cli::parse().cmd.unwrap_or(Cmd::Up {
        dir: PathBuf::from("."),
        opts: default_opts,
        no_build: false,
        traffic: false,
        no_open: false,
    });
    match cmd {
        Cmd::Doctor {
            port,
            alb_port,
            aws_port,
            mail_port,
        } => doctor(port, alb_port, aws_port, mail_port).await,
        Cmd::LearnFlows { dir, logs } => {
            let p = project::load(&dir)?;
            let l = flows::learn(&logs, p.fakedata.rows)?;
            println!("{} requests, {} sessions; {} write requests left out (bodies are not in access logs)", l.requests, l.sessions, l.skipped_writes);
            for (prob, pages) in &l.top {
                println!(
                    "  {:>5.1}%  {}",
                    100.0 * prob,
                    pages
                        .iter()
                        .map(|x| x.trim_start_matches("GET "))
                        .collect::<Vec<_>>()
                        .join(" → ")
                );
            }
            let out = p.root.join("prodview.flows.toml");
            std::fs::write(&out, &l.toml)?;
            println!("wrote {} (loaded by the next `prodview up`)", out.display());
            Ok(())
        }
        Cmd::Learn { dir, from } => {
            let p = project::load(&dir)?;
            let url = if from.contains("://") {
                from.clone()
            } else {
                let s = &p.services[0];
                let env = runtime::read_env_file(
                    &s.path.join(s.env_file.clone().unwrap_or(".env".into())),
                );
                env.get(&from)
                    .cloned()
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| anyhow::anyhow!("{from} is not set in the service's env file"))?
            };
            println!("learning the shape of the database in {from} (aggregates only, values shared by fewer than {} rows are dropped)…", learn::K);
            let (profile, excluded) = learn::learn(&url).await?;
            let dir = p.root.join(".prodview");
            std::fs::create_dir_all(&dir)?;
            std::fs::write(
                dir.join("profile.json"),
                serde_json::to_string_pretty(&profile)?,
            )?;
            let tables = profile["tables"].as_object().map(|m| m.len()).unwrap_or(0);
            let cols: usize = profile["tables"]
                .as_object()
                .map(|m| {
                    m.values()
                        .map(|t| t["columns"].as_object().map(|c| c.len()).unwrap_or(0))
                        .sum()
                })
                .unwrap_or(0);
            println!("  {tables} tables, {cols} columns profiled; {} columns never read (identity, contact, free text, ids)", excluded.len());
            println!(
                "  wrote {}  (local only; the next `prodview up` generates data from it)",
                dir.join("profile.json").display()
            );
            Ok(())
        }
        Cmd::Analyze { dir } => {
            let p = project::load(&dir)?;
            print!("{}", analyze::report(&p, &p.analysis));
            Ok(())
        }
        Cmd::Plan { dir } => plan_cmd(&dir),
        Cmd::Cost {
            dir,
            rps,
            pricing_file,
        } => {
            let p = project::load(&dir)?;
            let c = if let Some(pf) = pricing_file {
                let prices = cost::load_prices(&pf)
                    .with_context(|| format!("reading pricing file {}", pf.display()))?;
                let label = format!("custom pricing file ({})", pf.display());
                cost::estimate_with_prices(&p, rps, 0.0, &prices, &label)
            } else {
                cost::estimate(&p, rps)
            };
            println!(
                "{} — estimated monthly AWS cost ({})",
                p.name,
                c["region"].as_str().unwrap_or("")
            );
            for l in c["lines"].as_array().unwrap() {
                println!(
                    "  {:>10.2}  {:<26} {}",
                    l["monthly"].as_f64().unwrap_or(0.0),
                    l["item"].as_str().unwrap_or(""),
                    l["detail"].as_str().unwrap_or("")
                );
            }
            if let Some(rng) = c["range_usd"].as_object() {
                println!(
                    "  {:>10.2}  TOTAL USD/month  (range ${:.2}–${:.2}, {})\n  {}",
                    c["total"].as_f64().unwrap_or(0.0),
                    rng.get("low").and_then(|v| v.as_f64()).unwrap_or(0.0),
                    rng.get("high").and_then(|v| v.as_f64()).unwrap_or(0.0),
                    c["as_of"].as_str().unwrap_or(""),
                    c["note"].as_str().unwrap_or("")
                );
            } else {
                println!(
                    "  {:>10.2}  TOTAL USD/month\n  {}",
                    c["total"].as_f64().unwrap_or(0.0),
                    c["note"].as_str().unwrap_or("")
                );
            }
            Ok(())
        }
        Cmd::Review { dir } => {
            let p = project::load(&dir)?;
            let hub = hub::Hub::new();
            let (nodes, edges) = plan::build(&p);
            hub.set_graph(nodes, edges);
            let r = review::review(&p, &hub);
            println!(
                "{} — architecture review ({} profile, {}): score {}/100",
                p.name, p.profile, p.region, r["score"]
            );
            for x in r["findings"].as_array().unwrap() {
                let save = x["monthly_saving"].as_f64().unwrap_or(0.0);
                println!(
                    "  [{:<6}] {:<12} {}{}",
                    x["severity"].as_str().unwrap_or(""),
                    x["area"].as_str().unwrap_or(""),
                    x["title"].as_str().unwrap_or(""),
                    if save > 0.5 {
                        format!("  (save ~${save:.0}/mo)")
                    } else {
                        String::new()
                    }
                );
                if let Some(fix) = x["fix"].as_str().filter(|s| !s.is_empty()) {
                    println!("             → {fix}");
                }
            }
            Ok(())
        }
        Cmd::Up {
            dir,
            opts,
            no_build,
            traffic,
            no_open,
        } => up(&dir, opts, no_build, traffic, no_open, None).await,
        Cmd::Check {
            dir,
            seconds,
            users,
            json,
            no_build,
            baseline,
            opts,
        } => {
            up(
                &dir,
                opts,
                no_build,
                false,
                true,
                Some((seconds, users, json, baseline)),
            )
            .await
        }
        Cmd::Down { dir } => {
            let p = project::load(&dir)?;
            let n = runtime::down(&runtime::slug(&p.name)).await?;
            println!("removed {n} container(s) of {}", p.name);
            Ok(())
        }
        Cmd::Init { dir } => {
            let p = project::load(&dir)?;
            let path = p.root.join("prodview.toml");
            if path.exists() {
                anyhow::bail!("{} already exists", path.display());
            }
            std::fs::write(&path, init_toml(&p))?;
            println!("wrote {}", path.display());
            Ok(())
        }
    }
}

fn plan_cmd(dir: &std::path::Path) -> Result<()> {
    let p = project::load(dir)?;
    let (nodes, edges) = plan::build(&p);
    println!(
        "{}  (from {}, region {}, compute {}, profile {})",
        p.name, p.source, p.region, p.compute, p.profile
    );
    for (i, s) in p.services.iter().enumerate() {
        println!(
            "  service {:<16} {:?} port {} routes {:?} replicas {} {}",
            s.name,
            s.lang,
            plan::service_port(&p, i, 0),
            s.routes,
            s.replicas,
            s.dockerfile
                .as_deref()
                .map(|d| format!("dockerfile {d}"))
                .unwrap_or_else(|| "generated image".into())
        );
    }
    let mut kinds: std::collections::BTreeMap<String, usize> = Default::default();
    for n in &nodes {
        *kinds.entry(n.kind.clone()).or_default() += 1;
    }
    println!(
        "  {} resources, {} connections: {:?}",
        nodes.len(),
        edges.len(),
        kinds
    );
    Ok(())
}

fn toml_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
}

fn init_toml(p: &project::Project) -> String {
    let mut s = format!(
        "# prodview project file. Docs: README.md in the prodview folder.\nname = {}\nregion = {}\ncompute = {}\nprofile = {}   # lean | standard | ha\n# data_residency = \"IN\"\n",
        toml_str(&p.name), toml_str(&p.region), toml_str(&p.compute), toml_str(&p.profile)
    );
    for (i, svc) in p.services.iter().enumerate() {
        let rel = svc
            .path
            .strip_prefix(&p.root)
            .map(|x| x.display().to_string())
            .unwrap_or_default();
        let rel = if rel.is_empty() {
            ".".into()
        } else {
            rel.replace('\\', "/")
        };
        let routes = svc
            .routes
            .iter()
            .map(|r| toml_str(r))
            .collect::<Vec<_>>()
            .join(", ");
        s += &format!(
            "\n[[service]]\nname = {}\npath = {}\nport = {}\nhealth = {}\nroutes = [{routes}]\nreplicas = {}\ncpu = {}\nmemory = {}\n# env_file = \".env\"\n# generated_dockerfile = false\n# [service.env]\n# KEY = \"value\"   # may use wired values: \"${{S3_BUCKET}}\"\n",
            toml_str(&svc.name), toml_str(&rel), plan::service_port(p, i, 0), toml_str(&svc.health), svc.replicas, svc.cpu, svc.memory
        );
    }
    for d in &p.databases {
        s += &format!(
            "\n[[database]]\nname = {}\nengine = {}\n# env = \"DATABASE_URL\"\n# migrate = \"\"\n# url_template = \"postgresql://{{user}}:{{password}}@{{host}}:{{port}}/{{db}}\"\n",
            toml_str(&d.name), toml_str(&d.engine)
        );
    }
    for (kind, list) in [
        ("cache", &p.caches),
        ("bucket", &p.buckets),
        ("queue", &p.queues),
        ("topic", &p.topics),
        ("secret", &p.secrets),
        ("cron", &p.crons),
    ] {
        for n in list.iter() {
            s += &format!("\n[[{kind}]]\nname = {}\n", toml_str(&n.name));
        }
    }
    let paths = p
        .loadgen
        .paths
        .iter()
        .map(|x| toml_str(x))
        .collect::<Vec<_>>()
        .join(", ");
    s += &format!("\n[loadgen]\nrps = {}\npaths = [{paths}]\n", p.loadgen.rps);
    s
}

async fn doctor(port: u16, alb_port: u16, aws_port: u16, mail_port: u16) -> Result<()> {
    println!(
        "prodview {} ({} / {})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    let mut ok = true;
    match tokio::process::Command::new("docker")
        .args([
            "info",
            "--format",
            "{{.ServerVersion}}|{{.OSType}}|{{.Architecture}}|{{.NCPU}}|{{.MemTotal}}",
        ])
        .output()
        .await
    {
        Ok(o) if o.status.success() => {
            let raw = String::from_utf8_lossy(&o.stdout).trim().to_string();
            let parts: Vec<&str> = raw.split('|').collect();
            let summary = if parts.len() == 5 {
                let mem_bytes = parts[4].parse::<f64>().unwrap_or(0.0);
                let mem = if mem_bytes >= 1024.0 * 1024.0 * 1024.0 {
                    format!("{:.1} GiB", mem_bytes / (1024.0 * 1024.0 * 1024.0))
                } else {
                    format!("{:.0} MiB", mem_bytes / (1024.0 * 1024.0))
                };
                format!(
                    "{} ({}, {}, {} CPU, {mem})",
                    parts[0], parts[1], parts[2], parts[3]
                )
            } else {
                raw
            };
            println!("  [ok]   docker daemon: {summary}");
        }
        _ => {
            println!("  [fail] docker daemon is not running or not on PATH (start Docker Desktop / dockerd)");
            ok = false;
        }
    }
    for img in [
        runtime::EMULATOR_IMAGE,
        runtime::INGRESS_IMAGE,
        "postgres:17-alpine",
        "redis:7-alpine",
    ] {
        let present = tokio::process::Command::new("docker")
            .args(["image", "inspect", img])
            .output()
            .await
            .map(|o| o.status.success())
            .unwrap_or(false);
        println!("  [{}]  image {img}", if present { "ok" } else { "info" });
    }
    for (label, p) in [
        ("dashboard", port),
        ("load balancer", alb_port),
        ("AWS emulator", aws_port),
        ("mailbox UI", mail_port),
    ] {
        match tokio::net::TcpListener::bind(("127.0.0.1", p)).await {
            Ok(_) => println!("  [ok]   port {p} ({label}) is free"),
            Err(_) => {
                println!("  [warn] port {p} ({label}) is busy");
                ok = false;
            }
        }
    }
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    println!("  [ok]   host CPUs: {cpus}");
    if !ok {
        std::process::exit(1);
    }
    Ok(())
}

async fn up(
    dir: &std::path::Path,
    opts: RunOpts,
    no_build: bool,
    traffic_on: bool,
    no_open: bool,
    check: Option<(u64, u32, bool, Option<PathBuf>)>,
) -> Result<()> {
    let mut p = project::load(dir)?;
    if opts.generated_dockerfile {
        for s in &mut p.services {
            s.generated_dockerfile = true;
            s.dockerfile_warning = Some("--generated-dockerfile requested".into());
        }
    }
    print_plan(&p, !opts.allow_egress);
    let names = runtime::Names {
        project: runtime::slug(&p.name),
    };
    let hub = hub::Hub::new();
    let (nodes, edges) = plan::build(&p);
    hub.set_project(serde_json::json!({
        "name": p.name, "source": p.source, "region": p.region, "compute": p.compute,
        "profile": p.profile, "root": p.root, "egress_isolated": !opts.allow_egress,
    }));
    hub.set_graph(nodes, edges);
    hub.set_cost(cost::estimate(&p, 0.0));
    hub.set_review(review::review(&p, &hub));

    // dashboard + load balancer come up first so the whole bring-up is watchable
    let loadgen = traffic::LoadGen::default();
    let runner = scenario::Runner::default();
    let faults = chaos::Faults::default();
    let shared: discover::SharedScenarios =
        std::sync::Arc::new(std::sync::Mutex::new(p.scenarios.clone()));
    let app = dashboard::App {
        hub: hub.clone(),
        loadgen: loadgen.clone(),
        runner: runner.clone(),
        scenarios: shared.clone(),
        alb_port: opts.alb_port,
        mail_port: opts.mail_port,
        project: p.clone(),
        faults: faults.clone(),
    };
    let dash = tokio::net::TcpListener::bind(("127.0.0.1", opts.port))
        .await
        .with_context(|| format!("dashboard port {} is busy (use --port)", opts.port))?;
    tokio::spawn(async move { axum::serve(dash, dashboard::router(app)).await });
    let targets = traffic::TargetHealth::default();
    let balancer = traffic::Balancer::new(
        &p,
        hub.clone(),
        faults.clone(),
        targets.clone(),
        opts.aws_port,
        opts.mail_port,
    );
    let alb = tokio::net::TcpListener::bind(("127.0.0.1", opts.alb_port))
        .await
        .with_context(|| {
            format!(
                "load balancer port {} is busy (use --alb-port)",
                opts.alb_port
            )
        })?;
    tokio::spawn(async move {
        axum::serve(
            alb,
            axum::Router::new()
                .fallback(traffic::proxy)
                .with_state(balancer),
        )
        .await
    });
    let url = format!("http://127.0.0.1:{}", opts.port);
    println!(
        "prodview: {}  ({})\n  dashboard      {url}\n  load balancer  http://127.0.0.1:{}",
        p.name, p.source, opts.alb_port
    );
    if !no_open {
        open(&url);
    }

    let result = bring_up(
        &p,
        &names,
        &hub,
        opts.aws_port,
        opts.mail_port,
        no_build,
        opts.allow_external,
        opts.allow_egress,
    )
    .await;
    match &result {
        Ok(()) => {
            hub.phase(
                "environment is up — send traffic to the load balancer or start the simulator",
            );
            hub.update("internet", "running", None, serde_json::Value::Null);
            traffic::health_watch(
                &p,
                hub.clone(),
                targets.clone(),
                opts.aws_port,
                opts.mail_port,
            );
            dbwatch::start(&p, hub.clone());
            rca::start(&p, hub.clone());
            discover::start(
                &p,
                hub.clone(),
                opts.alb_port,
                opts.mail_port,
                shared.clone(),
            );
            if traffic_on {
                // start only once every service answers its health check, so boot-time
                // 502s are not counted as production errors
                let (lg, rn, h, pr, alb_p, mail_p) = (
                    loadgen.clone(),
                    runner.clone(),
                    hub.clone(),
                    p.clone(),
                    opts.alb_port,
                    opts.mail_port,
                );
                tokio::spawn(async move {
                    for _ in 0..120 {
                        let ready = pr.services.iter().all(|s| {
                            h.node(&format!("svc:{}", s.name))
                                .is_some_and(|n| n.status == "running")
                        });
                        if ready {
                            break;
                        }
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                    if pr.scenarios.is_empty() {
                        lg.start(pr.loadgen.rps, pr.loadgen.paths.clone(), alb_p, h);
                    } else {
                        rn.start(
                            pr.scenarios.clone(),
                            pr.loadgen.users,
                            "steady".into(),
                            120.0,
                            alb_p,
                            mail_p,
                            h,
                        );
                    }
                });
            }
            let (h, pr) = (hub.clone(), p.clone());
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    h.set_cost(cost::estimate_with_bytes(
                        &pr,
                        h.total_rps(),
                        h.avg_response_bytes(),
                    ));
                    h.set_review(review::review(&pr, &h));
                }
            });
        }
        Err(e) => hub.phase(format!("bring-up failed: {e:#}")),
    }
    if let Some((seconds, users, json, baseline)) = check {
        let code = run_check(
            &p,
            &hub,
            &runner,
            &shared,
            opts.alb_port,
            opts.mail_port,
            !opts.allow_egress,
            seconds,
            users,
            json,
            baseline,
            result.is_ok(),
        )
        .await;
        let _ = runtime::down(&names.project).await;
        std::process::exit(code);
    }
    println!("  Ctrl+C stops and removes the containers");
    wait_shutdown().await?;
    println!("stopping…");
    let n = runtime::down(&names.project).await.unwrap_or(0);
    println!("removed {n} container(s)");
    result
}

#[cfg(windows)]
async fn wait_shutdown() -> Result<()> {
    let mut ctrl_break = tokio::signal::windows::ctrl_break()?;
    let mut ctrl_close = tokio::signal::windows::ctrl_close()?;
    let mut ctrl_shutdown = tokio::signal::windows::ctrl_shutdown()?;
    tokio::select! {
        r = tokio::signal::ctrl_c() => { r?; }
        _ = ctrl_break.recv() => {}
        _ = ctrl_close.recv() => {}
        _ = ctrl_shutdown.recv() => {}
    }
    Ok(())
}

#[cfg(not(windows))]
async fn wait_shutdown() -> Result<()> {
    tokio::signal::ctrl_c().await?;
    Ok(())
}

/// What prodview is about to do on this machine, printed before it does it.
fn print_plan(p: &project::Project, egress_isolated: bool) {
    println!("prodview will, on this machine only:");
    for s in &p.services {
        if project::is_static_only(&s.path) {
            println!(
                "  notice        {} is a static site (index.html, no backend found): only the load balancer and page serving are simulated; databases, logins and user journeys do not apply",
                s.name
            );
        }
        let how = if s.generated_dockerfile {
            "a generated image".into()
        } else {
            s.dockerfile
                .as_deref()
                .map(|d| format!("its {d}"))
                .unwrap_or_else(|| "a generated image".into())
        };
        println!(
            "  build & run   {} from {} ({how})",
            s.name,
            s.path.display()
        );
        if let Some(w) = &s.dockerfile_warning {
            println!("    note        {w}");
        }
    }
    for d in &p.databases {
        println!(
            "  run           a local {} for {} (fake data; your real database is not touched)",
            d.engine, d.name
        );
    }
    if let Some(m) = &p.analysis.migrate_cmd {
        println!("  run           `{m}` inside the app container, against the local database");
    }
    if let Some(m) = &p.analysis.migrations {
        println!("  apply         migrations: {m}");
    }
    if !p.analysis.sample_secret_keys.is_empty() {
        let keys: Vec<&str> = p
            .analysis
            .sample_secret_keys
            .iter()
            .map(String::as_str)
            .collect();
        println!(
            "  synthesize    simulation-only secret(s) if unset: {}",
            keys.join(", ")
        );
    }
    if p.mail {
        println!("  catch email   in a local mailbox; nothing is sent");
    }
    for (k, kind) in &p.analysis.external {
        println!("  isolate       {k} ({kind})");
    }
    println!(
        "  network       {}; everything listens on 127.0.0.1 only; Ctrl+C removes it all\n",
        if egress_isolated {
            "isolated internal network (no container internet egress)"
        } else {
            "egress OPEN (--allow-egress)"
        }
    );
}

#[allow(clippy::too_many_arguments)]
async fn bring_up(
    p: &project::Project,
    names: &runtime::Names,
    hub: &hub::Hub,
    aws_port: u16,
    mail_port: u16,
    no_build: bool,
    allow_external: bool,
    allow_egress: bool,
) -> Result<()> {
    runtime::check_docker().await?;
    if let Ok(stale) = runtime::down(&names.project).await {
        if stale > 0 {
            hub.phase(format!(
                "removed {stale} stale container(s) from previous run"
            ));
        }
    }
    hub.phase("starting the AWS Emulator");
    // hosts the services would call: env URLs + well-known SDK hosts → the local mock
    let raw_envs: Vec<std::collections::BTreeMap<String, String>> = p
        .services
        .iter()
        .map(|s| {
            let mut e = s
                .env_file
                .as_ref()
                .map(|f| runtime::read_env_file(&s.path.join(f)))
                .unwrap_or_default();
            e.extend(s.env.clone());
            e
        })
        .collect();
    let hosts = mock::mock_hosts(&raw_envs);
    hub.set_mock_hosts(hosts.clone());
    let aws_dir =
        runtime::start_emulator(p, names, aws_port, mail_port, allow_egress, &hosts, hub).await?;
    let aws = aws::Aws::from_emulator_dir(&aws_dir, aws_port, &p.region)?;
    for _ in 0..40 {
        if aws.healthy().await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    hub.phase("provisioning the environment in the emulator");
    let ids = provision::provision(&aws, hub, p).await?;
    hub.phase("starting databases and caches");
    runtime::start_datastores(p, names, mail_port, hub).await?;
    mock::start(names, &hosts, hub).await?;
    runtime::write_bundle(&aws_dir, &names.project)?;
    // Preflight safety check on every service env BEFORE starting builds (fails fast instead of
    // wasting minutes building a Docker image only to refuse it afterwards).
    let mut service_envs = Vec::with_capacity(p.services.len());
    for (i, s) in p.services.iter().enumerate() {
        let mut env = provision::service_env(p, i, &aws, &ids);
        if !allow_egress {
            // every TLS client trusts the simulation's CAs (emulator, mailbox, mock API)
            for k in [
                "SSL_CERT_FILE",
                "REQUESTS_CA_BUNDLE",
                "CURL_CA_BUNDLE",
                "NODE_EXTRA_CA_CERTS",
            ] {
                env.insert(k.into(), "/prodview-aws/bundle.pem".into());
            }
        }
        let verdict = safety::check(
            &mut env,
            &[
                ("AWS_ACCESS_KEY_ID", aws.access_key.as_str()),
                ("AWS_SECRET_ACCESS_KEY", aws.secret_key.as_str()),
            ],
        );
        for k in &verdict.blanked {
            hub.phase(format!(
                "safety: {k} looked like a live credential and was blanked"
            ));
        }
        for (k, h) in &verdict.warned {
            hub.phase(format!(
                "safety: {k} points at {h} ({})",
                if allow_egress {
                    "reachable — egress open"
                } else {
                    "blocked by egress isolation"
                }
            ));
        }
        if !verdict.refused.is_empty() && !allow_external {
            let list: Vec<String> = verdict
                .refused
                .iter()
                .map(|(k, h)| format!("{k} → {h}"))
                .collect();
            anyhow::bail!("refusing to start {}: it would connect to real datastores/mail ({}). Blank or override these under [service.env] in prodview.toml, or pass --allow-external if you really mean it.", s.name, list.join(", "));
        }
        service_envs.push(env);
    }
    for (i, s) in p.services.iter().enumerate() {
        let image = if no_build && s.image.is_none() {
            names.image(&s.name)
        } else {
            hub.phase(format!("building {}", s.name));
            match runtime::build_service(s, names, hub).await {
                Ok(img) => img,
                Err(e) => {
                    if s.dockerfile.is_some()
                        && !s.generated_dockerfile
                        && project::detect_source_lang(&s.path).is_some()
                    {
                        anyhow::bail!("{e:#}\nhint: the project's own Dockerfile failed to build; retry with --generated-dockerfile to build from detected manifests");
                    }
                    return Err(e);
                }
            }
        };
        let env = &mut service_envs[i];
        let baked = runtime::image_env(&image).await;
        if !baked.is_empty() {
            let mut b = baked.clone();
            // values the container env overrides do not reach the app
            b.retain(|k, _| !env.contains_key(k));
            // Always override any baked AWS_ENDPOINT_URL_* back to the local emulator.
            for k in b
                .keys()
                .filter(|k| k.starts_with("AWS_ENDPOINT_URL"))
                .cloned()
                .collect::<Vec<_>>()
            {
                env.insert(k.clone(), aws.endpoint.clone());
                b.remove(&k);
            }
            let v = safety::check(&mut b, &[]);
            for (k, h) in &v.warned {
                hub.phase(format!(
                    "safety (image ENV): {k} points at {h} ({})",
                    if allow_egress {
                        "reachable — egress open"
                    } else {
                        "blocked by egress isolation"
                    }
                ));
            }
            if !v.refused.is_empty() && !allow_external {
                let list: Vec<String> = v
                    .refused
                    .iter()
                    .map(|(k, h)| format!("{k} → {h}"))
                    .collect();
                anyhow::bail!("refusing to start {}: its image has real datastores/mail built in ({}). Override them under [service.env] or pass --allow-external.", s.name, list.join(", "));
            }
            for (k, _) in b.iter().filter(|(k, _)| v.blanked.contains(k)) {
                env.insert(k.clone(), String::new()); // blank live keys baked into the image
                hub.phase(format!(
                    "safety (image ENV): {k} looked like a live credential and was blanked"
                ));
            }
        }
        hub.phase(format!(
            "starting {} ({} replica(s))",
            s.name,
            s.replicas.max(1)
        ));
        runtime::run_service(p, i, &image, env, names, &aws_dir, aws_port, mail_port, hub).await?;
    }
    Ok(())
}

fn open(url: &str) {
    #[cfg(windows)]
    let _ = std::process::Command::new("cmd")
        .args(["/c", "start", "", url])
        .spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}

/// Computes baseline deltas between current check summary and a saved JSON report.
fn diff_baseline(
    prev: &serde_json::Value,
    cur_score: i64,
    cur_p95: f64,
    cur_journey_pct: f64,
) -> serde_json::Value {
    let prev_score = prev["score"].as_i64().unwrap_or(cur_score);
    let prev_p95 = prev["p95_ms"].as_f64().unwrap_or(0.0);
    let prev_j = prev["journey_success"].as_f64().unwrap_or(cur_journey_pct);
    let p95_pct = if prev_p95 > 0.0 {
        Some((((cur_p95 - prev_p95) / prev_p95) * 1000.0).round() / 10.0)
    } else {
        None
    };
    serde_json::json!({
        "score_delta": cur_score - prev_score,
        "p95_ms_prev": prev_p95,
        "p95_delta_pct": p95_pct,
        "journey_delta_pct": ((cur_journey_pct - prev_j) * 10.0).round() / 10.0,
    })
}

/// The CI check: wait for discovery, run every journey, then score and report.
#[allow(clippy::too_many_arguments)]
async fn run_check(
    p: &project::Project,
    hub: &hub::Hub,
    runner: &scenario::Runner,
    shared: &discover::SharedScenarios,
    alb_port: u16,
    mail_port: u16,
    egress_isolated: bool,
    seconds: u64,
    users: u32,
    json: bool,
    baseline_path: Option<PathBuf>,
    up_ok: bool,
) -> i32 {
    if !up_ok {
        let out = serde_json::json!({"project": p.name, "pass": false, "stage": "bring-up", "timeline": hub.snapshot()["phases"]});
        println!(
            "{}",
            if json {
                serde_json::to_string_pretty(&out).unwrap()
            } else {
                "FAIL: the environment did not come up (see timeline)".into()
            }
        );
        return 2;
    }
    // Wait until discovery finishes, or fail fast if any service crashes on boot.
    let mut discovered = false;
    let mut crashed_svc: Option<(String, Vec<String>)> = None;
    for _ in 0..300 {
        let snap = hub.snapshot();
        if let Some(node) = snap["nodes"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|n| n["kind"] == "service" && n["status"] == "crashed")
        {
            let name = node["label"].as_str().unwrap_or("service").to_string();
            let tail: Vec<String> = snap["logs"][&name]
                .as_array()
                .map(|a| {
                    a.iter()
                        .rev()
                        .take(20)
                        .rev()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            crashed_svc = Some((name, tail));
            break;
        }
        let api = &snap["api"];
        if !api.is_null()
            && (api["done"] == true || api["found"] == false || !api["login"].is_null())
        {
            discovered = true;
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    if let Some((name, logs)) = crashed_svc {
        let out = serde_json::json!({"project": p.name, "pass": false, "stage": "service-crash", "service": name, "logs": logs});
        if json {
            println!("{}", serde_json::to_string_pretty(&out).unwrap());
        } else {
            println!(
                "FAIL: service {name} crashed on startup:\n{}",
                logs.join("\n")
            );
        }
        return 2;
    }
    // Measure actual loopback RTT against the balancer for calibration context.
    let rtt_ms = match reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
    {
        Ok(c) => {
            let url = format!("http://127.0.0.1:{alb_port}/__prodview_rtt_probe__");
            let t0 = std::time::Instant::now();
            let _ = c.get(url).send().await;
            (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0
        }
        Err(_) => 0.0,
    };
    let journeys = shared.lock().unwrap().clone();
    if journeys.is_empty() {
        let lg = traffic::LoadGen::default();
        lg.start(
            p.loadgen.rps.max(5.0),
            p.loadgen.paths.clone(),
            alb_port,
            hub.clone(),
        );
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        lg.stop(hub);
    } else {
        runner.start(
            journeys,
            users,
            "steady".into(),
            120.0,
            alb_port,
            mail_port,
            hub.clone(),
        );
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        runner.stop(hub);
    }
    tokio::time::sleep(Duration::from_secs(6)).await; // let the last window and review land
    let review = review::review(p, hub);
    let snap = hub.snapshot();
    let list = snap["scenarios"]["list"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let (it, ok): (f64, f64) = list.iter().fold((0.0, 0.0), |a, x| {
        (
            a.0 + x["iterations"].as_f64().unwrap_or(0.0),
            a.1 + x["ok"].as_f64().unwrap_or(0.0),
        )
    });
    let high = review["counts"]["high"].as_u64().unwrap_or(0);
    let total_requests = snap["stats"]
        .as_object()
        .map(|m| m.values().filter_map(|s| s["total"].as_f64()).sum::<f64>())
        .unwrap_or(0.0);
    let total_errors = snap["stats"]
        .as_object()
        .map(|m| m.values().filter_map(|s| s["errors"].as_f64()).sum::<f64>())
        .unwrap_or(0.0);
    let error_rate = if total_requests > 0.0 {
        total_errors / total_requests
    } else {
        1.0
    };
    let max_p95 = snap["stats"]
        .as_object()
        .map(|m| {
            m.values()
                .filter_map(|s| s["p95"].as_f64())
                .fold(0.0_f64, f64::max)
        })
        .unwrap_or(0.0);
    // nothing ran = nothing proven: that is a failure, never a pass
    let ran = if list.is_empty() {
        total_requests > 0.0
    } else {
        it > 0.0
    };
    let journey_rate = if it > 0.0 { ok / it } else { 0.0 };
    let journey_pct = (journey_rate * 1000.0).round() / 10.0;
    let score = review["score"].as_i64().unwrap_or(0);
    let pass = discovered
        && ran
        && high == 0
        && if list.is_empty() {
            error_rate < 0.02
        } else {
            journey_rate >= 0.98
        };
    let docker_ver = tokio::process::Command::new("docker")
        .args(["info", "--format", "{{.ServerVersion}}"])
        .output()
        .await
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();

    let last_path = p.root.join(".prodview").join("last-check.json");
    let cmp_path = baseline_path.clone().unwrap_or_else(|| last_path.clone());
    let delta = std::fs::read_to_string(&cmp_path)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .map(|prev| diff_baseline(&prev, score, max_p95, journey_pct));

    let out = serde_json::json!({
        "project": p.name, "pass": pass, "score": score, "counts": review["counts"],
        "discovery_completed": discovered, "requests_made": total_requests, "p95_ms": (max_p95 * 10.0).round() / 10.0,
        "latency_calibration": sizing::calibrate_latency(max_p95, &p.profile, !p.databases.is_empty(), !p.caches.is_empty()),
        "journey_success": journey_pct,
        "baseline_delta": delta,
        "environment": {
            "os": std::env::consts::OS, "arch": std::env::consts::ARCH,
            "host_cpus": std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1),
            "docker_version": docker_ver, "egress_isolated": egress_isolated,
            "loopback_rtt_ms": rtt_ms,
            "note": "Laptop figures are for before/after comparison, not production sizing.",
        },
        "journeys": list.iter().map(|x| serde_json::json!({"name": x["name"], "runs": x["iterations"], "ok": x["ok"],
            "failing_steps": x["steps"].as_array().map(|s| s.iter().filter(|st| st["failed"].as_u64().unwrap_or(0) > 0)
                .map(|st| serde_json::json!({"step": st["name"], "failed": st["failed"], "error": st["last_error"]})).collect::<Vec<_>>())})).collect::<Vec<_>>(),
        "findings": review["findings"].as_array().map(|f| f.iter().filter(|x| x["severity"] != "pass").cloned().collect::<Vec<_>>()),
        "incidents": snap["rca"], "api": snap["api"],
        "cost": {"profile": snap["cost"]["profile"], "monthly_estimate_usd": snap["cost"]["total"], "range_usd": snap["cost"]["range_usd"], "as_of": snap["cost"]["as_of"], "bytes_source": snap["cost"]["bytes_source"], "note": "laptop simulation; list-price estimate, not a real AWS bill"},
    });
    if baseline_path.is_none() {
        let _ = std::fs::create_dir_all(p.root.join(".prodview"));
        let _ = std::fs::write(
            &last_path,
            serde_json::to_string_pretty(&out).unwrap_or_default(),
        );
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
    } else {
        println!(
            "\n{} — {}  score {score}/100, journeys {:.1}% ok, p95 {:.1} ms (laptop estimate)",
            p.name,
            if pass { "PASS" } else { "FAIL" },
            journey_rate * 100.0,
            max_p95
        );
        if let Some(d) = &delta {
            println!(
                "  vs previous: score {:+}, journey {:+.1}%{}",
                d["score_delta"].as_i64().unwrap_or(0),
                d["journey_delta_pct"].as_f64().unwrap_or(0.0),
                d["p95_delta_pct"]
                    .as_f64()
                    .map(|p| format!(", p95 {p:+.1}%"))
                    .unwrap_or_default()
            );
        }
        for f in review["findings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|x| x["severity"] == "high" || x["severity"] == "medium")
        {
            println!(
                "  [{}] {}",
                f["severity"].as_str().unwrap_or(""),
                f["title"].as_str().unwrap_or("")
            );
        }
    }
    if pass {
        0
    } else {
        1
    }
}
