//! The simulated load balancer, health checks and traffic generator.
//! Every request through the balancer (yours or simulated) is timed and streamed to
//! the dashboard, so the graph shows real traffic flowing into each service.

use crate::hub::{now_ms, Hub, Request};
use crate::plan;
use crate::project::Project;
use axum::body::Body;
use axum::extract::{Request as AxReq, State};
use axum::http::{HeaderName, Response, StatusCode};
use serde_json::json;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct Route {
    pub prefix: String,
    pub service: String,
    pub ports: Vec<u16>,
}

type TargetMap = std::collections::HashMap<u16, (bool, u32, u32)>;

/// Target health per replica port, as an ALB target group tracks it:
/// unhealthy after 2 failed checks, healthy again after 2 passing ones.
#[derive(Clone, Default)]
pub struct TargetHealth(pub Arc<Mutex<TargetMap>>);

impl TargetHealth {
    fn report(&self, port: u16, ok: bool) {
        let mut m = self.0.lock().unwrap();
        let e = m.entry(port).or_insert((true, 0, 0));
        if ok {
            e.1 = 0;
            e.2 += 1;
            if e.2 >= 2 {
                e.0 = true;
            }
        } else {
            e.2 = 0;
            e.1 += 1;
            if e.1 >= 2 {
                e.0 = false;
            }
        }
    }
    fn healthy(&self, port: u16) -> bool {
        self.0
            .lock()
            .unwrap()
            .get(&port)
            .map(|e| e.0)
            .unwrap_or(true)
    }
}

#[derive(Clone)]
pub struct Balancer {
    pub targets: TargetHealth,
    pub routes: Arc<Vec<Route>>,
    pub hub: Hub,
    pub faults: crate::chaos::Faults,
    client: reqwest::Client,
    rr: Arc<AtomicU64>,
    fault_roll: Arc<AtomicU64>,
}

#[allow(dead_code)]
pub fn routes(p: &Project) -> Vec<Route> {
    routes_avoiding(p, 9297, crate::runtime::MAIL_UI_PORT)
}

pub fn routes_avoiding(p: &Project, aws_port: u16, mail_port: u16) -> Vec<Route> {
    let mut r = vec![];
    for (i, s) in p.services.iter().enumerate() {
        let ports: Vec<u16> = (0..s.replicas.max(1))
            .map(|k| plan::service_port_avoiding(p, i, k, aws_port, mail_port))
            .collect();
        for prefix in &s.routes {
            r.push(Route {
                prefix: prefix.clone(),
                service: s.name.clone(),
                ports: ports.clone(),
            });
        }
    }
    // longest prefix first
    r.sort_by(|a, b| b.prefix.len().cmp(&a.prefix.len()));
    r
}

impl Balancer {
    pub fn new(
        p: &Project,
        hub: Hub,
        faults: crate::chaos::Faults,
        targets: TargetHealth,
        aws_port: u16,
        mail_port: u16,
    ) -> Self {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap();
        Self {
            routes: Arc::new(routes_avoiding(p, aws_port, mail_port)),
            hub,
            faults,
            targets,
            client,
            rr: Arc::new(AtomicU64::new(0)),
            fault_roll: Arc::new(AtomicU64::new(0)),
        }
    }

    fn pick(&self, path: &str) -> Option<(&Route, u32)> {
        let route = self.routes.iter().find(|r| {
            let pre = r.prefix.trim_end_matches('/');
            pre.is_empty() || path == pre || path.starts_with(&format!("{pre}/"))
        })?;
        let n = self.rr.fetch_add(1, Ordering::Relaxed);
        // route only to healthy targets; if none are healthy, fail open to all (ALB behaviour)
        let healthy: Vec<u32> = (0..route.ports.len() as u32)
            .filter(|i| self.targets.healthy(route.ports[*i as usize]))
            .collect();
        let pool: Vec<u32> = if healthy.is_empty() {
            (0..route.ports.len() as u32).collect()
        } else {
            healthy
        };
        Some((route, pool[(n % pool.len() as u64) as usize]))
    }
}

const HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "transfer-encoding",
    "upgrade",
    "proxy-connection",
    "te",
    "trailer",
    "host",
    "content-length",
];

pub async fn proxy(State(b): State<Balancer>, req: AxReq) -> Response<Body> {
    let started = Instant::now();
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let pq = req
        .uri()
        .path_and_query()
        .map(|x| x.as_str().to_string())
        .unwrap_or_else(|| path.clone());
    let simulated = req.headers().contains_key("x-prodview-sim");
    let scenario = req
        .headers()
        .get("x-prodview-scenario")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let Some((route, replica)) = b.pick(&path) else {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::from("prodview: no service routes this path"))
            .unwrap();
    };
    let (service, port) = (route.service.clone(), route.ports[replica as usize]);
    if let Some((ms, pct)) = b.faults.get(&service) {
        if ms > 0 {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        let roll = (b
            .fault_roll
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(2654435761)
            % 10_000) as f64
            / 100.0;
        if pct > 0.0 && roll < pct {
            b.hub.request(Request {
                ts: now_ms(),
                method: method.to_string(),
                path,
                service,
                replica,
                status: 503,
                ms: started.elapsed().as_secs_f64() * 1000.0,
                bytes: 0,
                simulated,
                scenario,
            });
            return Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .body(Body::from("prodview chaos: injected failure"))
                .unwrap();
        }
    }
    let mut out = b
        .client
        .request(method.clone(), format!("http://127.0.0.1:{port}{pq}"));
    for (k, v) in req.headers() {
        if !HOP.contains(&k.as_str()) && k.as_str() != "x-prodview-scenario" {
            out = out.header(k, v);
        }
    }
    out = out.header("x-forwarded-proto", "http");
    let body = axum::body::to_bytes(req.into_body(), 64 * 1024 * 1024)
        .await
        .unwrap_or_default();
    let result = out.body(body).send().await;
    let (resp, status, bytes) = match result {
        Ok(r) => {
            let status = r.status().as_u16();
            let mut builder = Response::builder().status(status);
            for (k, v) in r.headers() {
                if !HOP.contains(&k.as_str()) {
                    if let Ok(hn) = HeaderName::from_bytes(k.as_str().as_bytes()) {
                        builder = builder.header(hn, v.clone());
                    }
                }
            }
            let data = r.bytes().await.unwrap_or_default();
            let len = data.len() as u64;
            (builder.body(Body::from(data)).unwrap(), status, len)
        }
        Err(e) => (
            Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .body(Body::from(format!("prodview: {service} unreachable: {e}")))
                .unwrap(),
            502,
            0,
        ),
    };
    b.hub.request(Request {
        ts: now_ms(),
        method: method.to_string(),
        path,
        service,
        replica,
        status,
        ms: started.elapsed().as_secs_f64() * 1000.0,
        bytes,
        simulated,
        scenario,
    });
    resp
}

/// Polls each replica's health path; drives each service node's live status.
pub fn health_watch(p: &Project, hub: Hub, targets: TargetHealth, aws_port: u16, mail_port: u16) {
    let names = crate::runtime::Names {
        project: crate::runtime::slug(&p.name),
    };
    let replicas: Vec<Vec<String>> = p
        .services
        .iter()
        .map(|s| {
            (0..s.replicas.max(1))
                .map(|r| names.svc(&s.name, r))
                .collect()
        })
        .collect();
    let checks: Vec<(String, String, Vec<u16>)> = p
        .services
        .iter()
        .enumerate()
        .map(|(i, s)| {
            (
                s.name.clone(),
                s.health.clone(),
                (0..s.replicas.max(1))
                    .map(|k| plan::service_port_avoiding(p, i, k, aws_port, mail_port))
                    .collect(),
            )
        })
        .collect();
    tokio::spawn(async move {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        loop {
            for (si, (name, health, ports)) in checks.iter().enumerate() {
                let mut up = 0;
                let mut last = String::new();
                for port in ports {
                    let t = Instant::now();
                    let res = client
                        .get(format!("http://127.0.0.1:{port}{health}"))
                        .send()
                        .await;
                    // a guessed /health that answers 404 still proves the server is up
                    let alive = |r: &reqwest::Response| {
                        r.status().is_success()
                            || (health == "/health" && r.status().as_u16() == 404)
                    };
                    targets.report(*port, matches!(&res, Ok(r) if alive(r)));
                    match res {
                        Ok(r) if alive(&r) => {
                            up += 1;
                            last = format!(
                                "{} in {:.0} ms",
                                r.status().as_u16(),
                                t.elapsed().as_secs_f64() * 1000.0
                            );
                        }
                        Ok(r) => last = format!("health returned {}", r.status().as_u16()),
                        Err(_) => last = "not answering yet".into(),
                    }
                }
                let id = format!("svc:{name}");
                let prev = hub.node(&id).map(|n| n.status).unwrap_or_default();
                let mut crashed = vec![];
                if up < ports.len() {
                    for c in &replicas[si] {
                        let st = crate::runtime::container_state(c).await;
                        if st.starts_with("exited") || st == "missing" {
                            crashed.push(format!("{c}: {st}"));
                        }
                    }
                }
                let status = if !crashed.is_empty() && up == 0 {
                    "crashed"
                } else if up == ports.len() {
                    "running"
                } else if up > 0 {
                    "degraded"
                } else if prev == "running" || prev == "degraded" || prev == "unhealthy" {
                    "unhealthy"
                } else {
                    "starting"
                };
                hub.update(&id, status, None, json!({"healthy": format!("{up}/{}", ports.len()), "health": last, "crashed": crashed}));
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
}

#[derive(Clone, Default)]
pub struct LoadGen {
    running: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    config: Arc<Mutex<(f64, Vec<String>)>>,
}

impl LoadGen {
    /// Sends GET requests at `rps` across `paths` through the balancer.
    pub fn start(&self, rps: f64, paths: Vec<String>, alb_port: u16, hub: Hub) {
        let rps = rps.clamp(0.1, 2000.0);
        let paths = if paths.is_empty() {
            vec!["/".to_string()]
        } else {
            paths
        };
        *self.config.lock().unwrap() = (rps, paths.clone());
        self.running.store(true, Ordering::SeqCst);
        let gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let (running, generation) = (self.running.clone(), self.generation.clone());
        hub.set_loadgen(json!({"running": true, "rps": rps, "paths": paths}));
        tokio::spawn(async move {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .unwrap();
            let mut tick = tokio::time::interval(Duration::from_secs_f64(1.0 / rps));
            let mut i = 0usize;
            while running.load(Ordering::SeqCst) && generation.load(Ordering::SeqCst) == gen {
                tick.tick().await;
                let url = format!("http://127.0.0.1:{alb_port}{}", paths[i % paths.len()]);
                i += 1;
                let c = client.clone();
                tokio::spawn(async move {
                    let _ = c.get(url).header("x-prodview-sim", "1").send().await;
                });
            }
        });
    }

    pub fn stop(&self, hub: &Hub) {
        self.running.store(false, Ordering::SeqCst);
        let (rps, paths) = self.config.lock().unwrap().clone();
        hub.set_loadgen(json!({"running": false, "rps": rps, "paths": paths}));
    }
}
