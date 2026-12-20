//! Environment readiness (`prodview doctor`) and CI verification (`prodview check`).

use crate::{discover, hub, project, review, runtime, scenario, sizing, traffic};
use anyhow::Result;
use std::path::PathBuf;
use std::time::Duration;

pub async fn doctor(port: u16, alb_port: u16, aws_port: u16, mail_port: u16) -> Result<()> {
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

/// Computes baseline deltas between current check summary and a saved JSON report.
pub fn diff_baseline(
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

pub struct CheckArgs {
    pub seconds: u64,
    pub users: u32,
    pub json: bool,
    pub baseline: Option<PathBuf>,
    pub require_journeys: bool,
}

/// The CI check: wait for discovery, run every journey, then score and report.
#[allow(clippy::too_many_arguments)]
pub async fn run_check(
    p: &project::Project,
    hub: &hub::Hub,
    runner: &scenario::Runner,
    shared: &discover::SharedScenarios,
    alb_port: u16,
    mail_port: u16,
    egress_isolated: bool,
    args: CheckArgs,
    up_ok: bool,
) -> i32 {
    if !up_ok {
        let out = serde_json::json!({"project": p.name, "pass": false, "stage": "bring-up", "timeline": hub.snapshot()["phases"]});
        println!(
            "{}",
            if args.json {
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
        if args.json {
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
        tokio::time::sleep(Duration::from_secs(args.seconds)).await;
        lg.stop(hub);
    } else {
        runner.start(
            journeys,
            args.users,
            "steady".into(),
            120.0,
            alb_port,
            mail_port,
            hub.clone(),
        );
        tokio::time::sleep(Duration::from_secs(args.seconds)).await;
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
    let coverage = if list.is_empty() {
        "health-only"
    } else {
        "journeys"
    };
    // nothing ran = nothing proven: that is a failure, never a pass
    let ran = if list.is_empty() {
        total_requests > 0.0
    } else {
        it > 0.0
    };
    let journey_rate = if it > 0.0 { ok / it } else { 0.0 };
    let journey_pct = (journey_rate * 1000.0).round() / 10.0;
    let score = review["score"].as_i64().unwrap_or(0);
    let journeys_ok = if list.is_empty() {
        !args.require_journeys && error_rate < 0.02
    } else {
        journey_rate >= 0.98
    };
    let pass = discovered && ran && high == 0 && journeys_ok;
    let docker_ver = tokio::process::Command::new("docker")
        .args(["info", "--format", "{{.ServerVersion}}"])
        .output()
        .await
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();

    let last_path = p.root.join(".prodview").join("last-check.json");
    let cmp_path = args.baseline.clone().unwrap_or_else(|| last_path.clone());
    let delta = std::fs::read_to_string(&cmp_path)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .map(|prev| diff_baseline(&prev, score, max_p95, journey_pct));

    let out = serde_json::json!({
        "project": p.name, "pass": pass, "score": score, "counts": review["counts"],
        "discovery_completed": discovered, "coverage": coverage, "requests_made": total_requests, "p95_ms": (max_p95 * 10.0).round() / 10.0,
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
    if args.baseline.is_none() {
        let _ = std::fs::create_dir_all(p.root.join(".prodview"));
        let _ = std::fs::write(
            &last_path,
            serde_json::to_string_pretty(&out).unwrap_or_default(),
        );
    }
    if args.json {
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
    } else {
        println!(
            "\n{} — {}  score {score}/100, coverage {coverage}, journeys {:.1}% ok, p95 {:.1} ms (laptop estimate)",
            p.name,
            if pass { "PASS" } else { "FAIL" },
            journey_rate * 100.0,
            max_p95
        );
        if coverage == "health-only" {
            println!("  [warn] no API journeys ran (only health/simple GET probes; pass --require-journeys to fail CI on zero route coverage)");
        }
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
