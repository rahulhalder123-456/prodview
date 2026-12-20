//! Chaos drills: break one piece of the running environment on purpose, watch what
//! users and the database feel, then recover automatically, the way production
//! failures actually play out.
//!
//!   kill_replica   one task dies; ECS replaces it after `seconds`
//!   az_outage      every task in zone b freezes for `seconds`
//!   db_down        the database stops answering for `seconds`
//!   db_slow        the database stalls in short bursts for `seconds`
//!   cache_flush    every Redis key is dropped (cold cache)
//!   cache_down     Redis stops answering for `seconds`
//!   latency        the load balancer adds `ms` to a service for `seconds`
//!   errors         the load balancer fails `percent`% of a service's requests for `seconds`
//!   deploy         rolling restart: one task at a time, waiting for health

use crate::hub::{now_ms, Hub};
use crate::plan;
use crate::project::Project;
use crate::runtime::{slug, Names};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::process::Command;

type FaultMap = HashMap<String, (u64, f64, i64)>;

/// Load-balancer faults per service: (extra latency ms, error percent, active until ms).
#[derive(Clone, Default)]
pub struct Faults(pub Arc<Mutex<FaultMap>>);

impl Faults {
    pub fn get(&self, service: &str) -> Option<(u64, f64)> {
        let m = self.0.lock().unwrap();
        m.get(service)
            .filter(|f| f.2 > now_ms())
            .map(|f| (f.0, f.1))
    }
}

#[derive(Deserialize, Clone)]
pub struct Drill {
    pub action: String,
    pub service: Option<String>,
    pub replica: Option<u32>,
    pub seconds: Option<u64>,
    pub ms: Option<u64>,
    pub percent: Option<f64>,
    /// outside API host for api_slow / api_down ("*" or absent = every API)
    pub api: Option<String>,
}

async fn docker(args: &[&str]) -> bool {
    Command::new("docker")
        .args(args)
        .output()
        .await
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn record(hub: &Hub, msg: String) {
    hub.phase(format!("chaos: {msg}"));
    hub.chaos_event(json!({"ts": now_ms(), "msg": msg}));
}

fn record_for(hub: &Hub, msg: String, secs: u64) {
    let now = now_ms();
    hub.phase(format!("chaos: {msg}"));
    hub.chaos_event(json!({"ts": now, "until": now + secs as i64 * 1000, "msg": msg}));
}

pub fn run(p: &Project, hub: Hub, faults: Faults, d: Drill) -> Result<String, String> {
    let names = Names {
        project: slug(&p.name),
    };
    let secs = d.seconds.unwrap_or(30).clamp(1, 900);
    let svc = d
        .service
        .clone()
        .or_else(|| p.services.first().map(|s| s.name.clone()))
        .ok_or("no service")?;
    let svc_idx = p
        .services
        .iter()
        .position(|s| s.name == svc)
        .ok_or(format!("unknown service {svc}"))?;
    let replicas = p.services[svc_idx].replicas.max(1);
    let db = p.databases.iter().enumerate().next().map(|(i, d)| {
        (
            names.db(&d.name),
            d.name.clone(),
            d.engine.clone(),
            plan::db_port_for(&d.engine, i),
        )
    });
    let cache = p
        .caches
        .first()
        .map(|c| (names.cache(&c.name), c.name.clone(), plan::cache_port(0)));
    let all_tasks: Vec<(String, u32)> = p
        .services
        .iter()
        .flat_map(|s| (0..s.replicas.max(1)).map(move |r| (s.name.clone(), r)))
        .map(|(s, r)| (names.svc(&s, r), r))
        .collect();

    let msg = match d.action.as_str() {
        "kill_replica" => {
            let r = d.replica.unwrap_or(0).min(replicas - 1);
            let c = names.svc(&svc, r);
            let s_name = svc.clone();
            tokio::spawn(async move {
                docker(&["kill", &c]).await;
                record_for(
                    &hub,
                    format!("killed {c}; replacement starts in {secs}s"),
                    secs,
                );
                tokio::time::sleep(Duration::from_secs(secs)).await;
                docker(&["start", &c]).await;
                crate::runtime::tail_logs(&hub, c.clone(), s_name);
                record(&hub, format!("{c} replaced"));
            });
            format!("killing {svc} #{r} for {secs}s")
        }
        "az_outage" => {
            let zone_b: Vec<String> = all_tasks
                .iter()
                .filter(|(_, r)| r % 2 == 1)
                .map(|(c, _)| c.clone())
                .collect();
            if zone_b.is_empty() {
                return Err("nothing runs in zone b (set replicas = 2)".into());
            }
            let az = format!("{}b", p.region);
            tokio::spawn(async move {
                for c in &zone_b {
                    docker(&["pause", c]).await;
                }
                for t in ["public", "compute", "storage"] {
                    hub.update(
                        &format!("subnet-{t}-b"),
                        "failed",
                        None,
                        json!({"chaos": "zone outage"}),
                    );
                }
                record_for(
                    &hub,
                    format!("zone {az} is down ({} task(s) frozen)", zone_b.len()),
                    secs,
                );
                tokio::time::sleep(Duration::from_secs(secs)).await;
                for c in &zone_b {
                    docker(&["unpause", c]).await;
                }
                for t in ["public", "compute", "storage"] {
                    hub.update(
                        &format!("subnet-{t}-b"),
                        "ready",
                        None,
                        json!({"chaos": null}),
                    );
                }
                record(&hub, format!("zone {az} recovered"));
            });
            format!("zone b outage for {secs}s")
        }
        "db_down" | "db_slow" => {
            let (c, name, engine, _) = db.ok_or("no database in this project")?;
            let node_id = if engine.contains("mongo") {
                format!("mongo:{name}")
            } else {
                format!("rds:{name}")
            };
            let slow = d.action == "db_slow";
            let (action, burst_ms) = (d.action.clone(), d.ms.unwrap_or(400));
            tokio::spawn(async move {
                record_for(
                    &hub,
                    if slow {
                        format!("database {name} stalls in bursts for {secs}s")
                    } else {
                        format!("database {name} stopped answering for {secs}s")
                    },
                    secs,
                );
                hub.update(
                    &node_id,
                    if slow { "degraded" } else { "failed" },
                    None,
                    json!({"chaos": action}),
                );
                if slow {
                    let end = std::time::Instant::now() + Duration::from_secs(secs);
                    while std::time::Instant::now() < end {
                        docker(&["pause", &c]).await;
                        tokio::time::sleep(Duration::from_millis(burst_ms)).await;
                        docker(&["unpause", &c]).await;
                        tokio::time::sleep(Duration::from_millis(600)).await;
                    }
                } else {
                    docker(&["pause", &c]).await;
                    tokio::time::sleep(Duration::from_secs(secs)).await;
                    docker(&["unpause", &c]).await;
                }
                hub.update(&node_id, "running", None, json!({"chaos": null}));
                record(&hub, format!("database {name} recovered"));
            });
            format!("{} for {secs}s", d.action)
        }
        "cache_flush" => {
            let (c, name, port) = cache.ok_or("no cache in this project")?;
            tokio::spawn(async move {
                docker(&["exec", &c, "redis-cli", "-p", &port.to_string(), "FLUSHALL"]).await;
                record(
                    &hub,
                    format!("cache {name} flushed: every request misses until it warms up"),
                );
            });
            "flushing the cache".into()
        }
        "cache_down" => {
            let (c, name, _) = cache.ok_or("no cache in this project")?;
            tokio::spawn(async move {
                docker(&["pause", &c]).await;
                hub.update(
                    &format!("cache:{name}"),
                    "failed",
                    None,
                    json!({"chaos": "down"}),
                );
                record_for(&hub, format!("cache {name} down for {secs}s"), secs);
                tokio::time::sleep(Duration::from_secs(secs)).await;
                docker(&["unpause", &c]).await;
                hub.update(
                    &format!("cache:{name}"),
                    "running",
                    None,
                    json!({"chaos": null}),
                );
                record(&hub, format!("cache {name} back"));
            });
            format!("cache down for {secs}s")
        }
        "latency" | "errors" => {
            let ms = if d.action == "latency" {
                d.ms.unwrap_or(800).min(30_000)
            } else {
                0
            };
            let pct = if d.action == "errors" {
                d.percent.unwrap_or(20.0).clamp(0.0, 100.0)
            } else {
                0.0
            };
            let until = now_ms() + secs as i64 * 1000;
            faults
                .0
                .lock()
                .unwrap()
                .insert(svc.clone(), (ms, pct, until));
            let s2 = svc.clone();
            tokio::spawn(async move {
                record_for(
                    &hub,
                    if ms > 0 {
                        format!("load balancer adds {ms} ms to {s2} for {secs}s")
                    } else {
                        format!("load balancer fails {pct}% of {s2} requests for {secs}s")
                    },
                    secs,
                );
                tokio::time::sleep(Duration::from_secs(secs)).await;
                record(&hub, format!("{s2}: injected fault cleared"));
            });
            format!("{} on {svc} for {secs}s", d.action)
        }
        "deploy" => {
            let ports: Vec<u16> = (0..replicas)
                .map(|r| plan::service_port(p, svc_idx, r))
                .collect();
            let health = p.services[svc_idx].health.clone();
            let tasks: Vec<String> = (0..replicas).map(|r| names.svc(&svc, r)).collect();
            let s2 = svc.clone();
            tokio::spawn(async move {
                record(
                    &hub,
                    format!(
                        "rolling deploy of {s2}: {} task(s), one at a time",
                        tasks.len()
                    ),
                );
                let client = reqwest::Client::builder()
                    .timeout(Duration::from_secs(2))
                    .build()
                    .unwrap();
                for (c, port) in tasks.iter().zip(ports) {
                    docker(&["restart", "-t", "10", c]).await;
                    crate::runtime::tail_logs(&hub, c.clone(), s2.clone());
                    for _ in 0..90 {
                        let ok = client
                            .get(format!("http://127.0.0.1:{port}{health}"))
                            .send()
                            .await
                            .map(|r| {
                                r.status().is_success()
                                    || (health == "/health" && r.status().as_u16() == 404)
                            })
                            .unwrap_or(false);
                        if ok {
                            break;
                        }
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                    record(&hub, format!("{c} restarted and healthy"));
                }
                record(&hub, format!("rolling deploy of {s2} finished"));
            });
            format!("rolling deploy of {svc}")
        }
        "api_slow" | "api_down" => {
            let api = d
                .api
                .clone()
                .filter(|a| !a.is_empty())
                .unwrap_or_else(|| "*".into());
            let (ms, pct) = if d.action == "api_slow" {
                (d.ms.unwrap_or(3000).min(60_000), 0.0)
            } else {
                (0, d.percent.unwrap_or(100.0).clamp(0.0, 100.0))
            };
            crate::mock::set_faults(&slug(&p.name), &api, ms, pct, secs);
            let label = if api == "*" {
                "every outside API".to_string()
            } else {
                api.clone()
            };
            let msg = if ms > 0 {
                format!("{label} answers {ms} ms slower for {secs}s")
            } else {
                format!("{label} fails {pct}% of calls for {secs}s")
            };
            let m2 = msg.clone();
            tokio::spawn(async move {
                record_for(&hub, m2, secs);
                tokio::time::sleep(Duration::from_secs(secs)).await;
                record(&hub, format!("{label} back to normal"));
            });
            msg
        }
        other => return Err(format!("unknown action {other}")),
    };
    Ok(msg)
}
