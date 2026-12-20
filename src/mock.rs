//! Mock outside APIs: every external API a service would call is answered by a local
//! mock inside the isolated network, so config validators pass, code paths run, and
//! nothing real is ever contacted.
//!
//!   * URLs in the environment (`OPENAI_BASE_URL=https://api.openai.com/v1`) are
//!     rewritten to `http://127.0.0.1:18080/__ext/api.openai.com/v1`;
//!   * well-known SDK hosts (Stripe, Razorpay, OpenAI, Anthropic …) resolve to
//!     127.0.0.1 inside the network, where the mock serves HTTPS with a certificate
//!     the services trust (the CA bundle);
//!   * datastore URLs the simulation does not own are pointed at the local datastore.

use crate::hub::Hub;
use crate::runtime::{data_dir, Names};
use regex::Regex;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

pub const MOCK_PORT: u16 = 18080;
const SCRIPT: &str = include_str!("../web/mock_api.py");

/// Hosts SDKs call without any URL in the env; they resolve to the mock inside the network.
pub const SDK_HOSTS: &[&str] = &[
    "api.openai.com",
    "api.anthropic.com",
    "generativelanguage.googleapis.com",
    "api.mistral.ai",
    "api.groq.com",
    "api.x.ai",
    "api.stripe.com",
    "api.razorpay.com",
    "api.paypal.com",
    "api-m.paypal.com",
    "api.paystack.co",
    "api.twilio.com",
    "api.sendgrid.com",
    "api.mailgun.net",
    "api.postmarkapp.com",
    "api.resend.com",
    "hooks.slack.com",
    "slack.com",
    "discord.com",
    "api.github.com",
    "graph.facebook.com",
    "fcm.googleapis.com",
    "onesignal.com",
    "api.onesignal.com",
    "exp.host",
    "sentry.io",
];

fn is_local(h: &str) -> bool {
    crate::safety::is_local_host(h)
}

/// Rewrites every non-local http(s)/ws(s) URL inside a value to go through the mock.
pub fn rewrite_http(value: &str) -> Option<String> {
    let re = Regex::new(r#"(?i)\b(https?|wss?)://([^/\s"',;:@]+@)?([A-Za-z0-9.\-\[\]]+)(:\d+)?"#)
        .unwrap();
    let mut changed = false;
    let out = re.replace_all(value, |c: &regex::Captures| {
        let host = c[3].to_lowercase();
        if is_local(&host) {
            return c[0].to_string();
        }
        changed = true;
        format!("http://127.0.0.1:{MOCK_PORT}/__ext/{host}")
    });
    changed.then(|| out.into_owned())
}

/// Every host the services' environment points at, plus the SDK defaults.
pub fn mock_hosts(envs: &[BTreeMap<String, String>]) -> Vec<String> {
    let re = Regex::new(r"(?i)\bhttps?://(?:[^/\s@]+@)?([A-Za-z0-9.\-]+)").unwrap();
    let mut hosts: BTreeSet<String> = SDK_HOSTS.iter().map(|s| s.to_string()).collect();
    for env in envs {
        for v in env.values() {
            for c in re.captures_iter(v) {
                let h = c[1].to_lowercase();
                if !is_local(&h) && h.contains('.') {
                    hosts.insert(h);
                }
            }
        }
    }
    hosts.into_iter().collect()
}

fn dir(project: &str) -> PathBuf {
    data_dir(project).join("mock")
}

async fn docker(args: &[&str]) -> anyhow::Result<String> {
    let out = Command::new("docker").args(args).output().await?;
    if !out.status.success() {
        anyhow::bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Certificate for 127.0.0.1 and every mocked host (made per run: the host list changes).
async fn cert(project: &str, hosts: &[String]) -> anyhow::Result<PathBuf> {
    let d = dir(project).join("certs");
    std::fs::create_dir_all(&d)?;
    let san = std::iter::once("IP:127.0.0.1".to_string())
        .chain(hosts.iter().map(|h| format!("DNS:{h}")))
        .collect::<Vec<_>>()
        .join(",");
    docker(&[
        "run",
        "--rm",
        "-v",
        &format!("{}:/out", d.display()),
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
        "30",
        "-subj",
        "/CN=prodview-mock",
        "-addext",
        &format!("subjectAltName={san}"),
    ])
    .await?;
    Ok(d)
}

pub fn cert_pem(project: &str) -> Option<String> {
    std::fs::read_to_string(dir(project).join("certs").join("cert.pem")).ok()
}

/// Writes the fault file the mock reads on every request.
pub fn set_faults(project: &str, api: &str, latency_ms: u64, error_rate: f64, seconds: u64) {
    let d = dir(project).join("faults");
    let _ = std::fs::create_dir_all(&d);
    let until = chrono::Utc::now().timestamp() + seconds as i64;
    let body = json!({ api: {"latency_ms": latency_ms, "error_rate": error_rate}, "until": until });
    let _ = std::fs::write(d.join("faults.json"), body.to_string());
}

/// Starts the mock inside the simulation's network and streams its calls to the hub.
pub async fn start(names: &Names, hosts: &[String], hub: &Hub) -> anyhow::Result<()> {
    let base = dir(&names.project);
    std::fs::create_dir_all(base.join("faults"))?;
    std::fs::write(base.join("mock_api.py"), SCRIPT)?;
    std::fs::write(base.join("faults").join("faults.json"), "{}")?;
    let certs = cert(&names.project, hosts).await?;
    let name = format!("pv-{}-mock", names.project);
    let _ = docker(&["rm", "-f", &name]).await;
    docker(&[
        "run",
        "-d",
        "--name",
        &name,
        "--network",
        &format!("container:{}", names.aws()),
        "--label",
        &format!("prodview={}", names.project),
        "-v",
        &format!("{}:/app/mock.py:ro", base.join("mock_api.py").display()),
        "-v",
        &format!("{}:/certs:ro", certs.display()),
        "-v",
        &format!("{}:/faults:ro", base.join("faults").display()),
        "python:3.12-alpine",
        "python",
        "-u",
        "/app/mock.py",
    ])
    .await?;
    hub.phase(format!(
        "outside APIs answered by a local mock ({} hosts); nothing real is contacted",
        hosts.len()
    ));
    // stream calls → per-API stats
    let hub2 = hub.clone();
    tokio::spawn(async move {
        let Ok(mut child) = Command::new("docker")
            .args(["logs", "-f", &name])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return;
        };
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut stats: BTreeMap<String, (u64, u64, Vec<f64>, String)> = BTreeMap::new();
        let mut last_push = std::time::Instant::now();
        while let Ok(Some(l)) = lines.next_line().await {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&l) else {
                continue;
            };
            let api = v["api"].as_str().unwrap_or("").to_string();
            if api == "prodview" || api.is_empty() {
                continue;
            }
            let e = stats
                .entry(api.clone())
                .or_insert((0, 0, vec![], String::new()));
            e.0 += 1;
            if v["status"].as_u64().unwrap_or(0) >= 500 {
                e.1 += 1;
            }
            e.2.push(v["ms"].as_f64().unwrap_or(0.0));
            if e.2.len() > 300 {
                e.2.remove(0);
            }
            e.3 = format!(
                "{} {}",
                v["method"].as_str().unwrap_or(""),
                v["path"].as_str().unwrap_or("")
            );
            hub2.log("api-mock", l.clone());
            if last_push.elapsed().as_millis() > 1000 {
                last_push = std::time::Instant::now();
                let out: serde_json::Map<String, serde_json::Value> = stats
                    .iter()
                    .map(|(k, (n, err, lat, last))| {
                        let mut s = lat.clone();
                        s.sort_by(|a, b| a.partial_cmp(b).unwrap());
                        let p95 = s
                            .get(((s.len() as f64 - 1.0) * 0.95).round() as usize)
                            .copied()
                            .unwrap_or(0.0);
                        (
                            k.clone(),
                            json!({"calls": n, "errors": err, "p95": p95, "last": last}),
                        )
                    })
                    .collect();
                hub2.set_mock(serde_json::Value::Object(out));
            }
        }
    });
    Ok(())
}
