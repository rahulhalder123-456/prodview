//! Live state shared by the engine and the dashboard. Every change is applied to the
//! snapshot and broadcast as a JSON event, so a browser that connects late gets the
//! snapshot and then the stream.

use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

#[derive(Debug, Clone, Serialize)]
pub struct Node {
    pub id: String,
    /// vpc, subnet, igw, nat, alb, ecr, cluster, service, rds, cache, bucket, queue, topic, secret, logs, iam, cron, internet
    pub kind: String,
    pub label: String,
    /// internet | public | compute | storage | managed | network
    pub tier: String,
    /// planned | creating | ready | running | unhealthy | failed | emulated-only | stopped
    pub status: String,
    pub aws_id: Option<String>,
    pub detail: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct Edge {
    pub from: String,
    pub to: String,
    /// traffic | uses | egress
    pub kind: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Request {
    pub ts: i64,
    pub method: String,
    pub path: String,
    pub service: String,
    pub replica: u32,
    pub status: u16,
    pub ms: f64,
    pub bytes: u64,
    pub simulated: bool,
    pub scenario: Option<String>,
}

pub const RECENT_WINDOW_MS: i64 = 60_000;

#[derive(Default, Serialize, Clone)]
pub struct SvcStats {
    pub total: u64,
    pub errors: u64,
    pub recent_total: u64,
    pub recent_errors: u64,
    pub p50: f64,
    pub p95: f64,
    pub rps: f64,
    pub bytes_total: u64,
    #[serde(skip)]
    lat: VecDeque<f64>,
    #[serde(skip)]
    times: VecDeque<i64>,
    #[serde(skip)]
    recent: VecDeque<(i64, bool)>,
}

#[derive(Default)]
struct State {
    project: Value,
    nodes: Vec<Node>,
    edges: Vec<Edge>,
    requests: VecDeque<Request>,
    logs: BTreeMap<String, VecDeque<String>>,
    stats: BTreeMap<String, SvcStats>,
    rstats: BTreeMap<String, SvcStats>,
    phases: Vec<Value>,
    cost: Value,
    review: Value,
    db: Value,
    scenarios: Value,
    chaos: VecDeque<Value>,
    api: Value,
    mock: Value,
    mock_hosts: Vec<String>,
    rca: Value,
    loadgen: Value,
}

#[derive(Clone)]
pub struct Hub {
    state: Arc<Mutex<State>>,
    tx: broadcast::Sender<String>,
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl SvcStats {
    fn add(&mut self, r: &Request) {
        self.total += 1;
        self.bytes_total = self.bytes_total.saturating_add(r.bytes);
        let is_err = r.status >= 500 || r.status == 0;
        if is_err {
            self.errors += 1;
        }
        self.lat.push_back(r.ms);
        if self.lat.len() > 500 {
            self.lat.pop_front();
        }
        self.times.push_back(r.ts);
        while self.times.front().is_some_and(|t| *t < r.ts - 10_000) {
            self.times.pop_front();
        }
        self.recent.push_back((r.ts, is_err));
        while self
            .recent
            .front()
            .is_some_and(|(t, _)| *t < r.ts - RECENT_WINDOW_MS)
        {
            self.recent.pop_front();
        }
        self.recent_total = self.recent.len() as u64;
        self.recent_errors = self.recent.iter().filter(|(_, e)| *e).count() as u64;
        let mut sorted: Vec<f64> = self.lat.iter().copied().collect();
        sorted.sort_by(f64::total_cmp);
        let pick = |q: f64| sorted[((sorted.len() as f64 - 1.0) * q).round() as usize];
        self.p50 = pick(0.5);
        self.p95 = pick(0.95);
        self.rps = self.times.len() as f64 / 10.0;
    }
}

impl Hub {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(4096);
        Self {
            state: Arc::new(Mutex::new(State {
                loadgen: json!({"running": false}),
                ..Default::default()
            })),
            tx,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.tx.subscribe()
    }

    fn emit(&self, v: Value) {
        let _ = self.tx.send(v.to_string());
    }

    pub fn snapshot(&self) -> Value {
        let s = self.state.lock().unwrap();
        json!({
            "project": s.project, "nodes": s.nodes, "edges": s.edges,
            "requests": s.requests.iter().rev().take(200).collect::<Vec<_>>(),
            "logs": s.logs, "stats": s.stats, "rstats": s.rstats, "phases": s.phases, "cost": s.cost, "review": s.review, "db": s.db, "scenarios": s.scenarios, "chaos": s.chaos, "api": s.api, "mock": s.mock, "mock_hosts": s.mock_hosts, "rca": s.rca, "loadgen": s.loadgen,
        })
    }

    /// Names of services still in a bring-up state (planned/creating/building/built/starting).
    pub fn starting_services(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .nodes
            .iter()
            .filter(|n| {
                n.kind == "service"
                    && matches!(
                        n.status.as_str(),
                        "planned" | "creating" | "building" | "built" | "starting"
                    )
            })
            .map(|n| n.label.clone())
            .collect()
    }

    /// Per-service (recent_total, recent_errors) counted over the last `RECENT_WINDOW_MS`.
    pub fn recent_stats(&self, now: i64) -> BTreeMap<String, (u64, u64)> {
        let cutoff = now - RECENT_WINDOW_MS;
        self.state
            .lock()
            .unwrap()
            .stats
            .iter()
            .map(|(k, st)| {
                let mut total = 0u64;
                let mut errors = 0u64;
                for (ts, is_err) in &st.recent {
                    if *ts >= cutoff {
                        total += 1;
                        if *is_err {
                            errors += 1;
                        }
                    }
                }
                (k.clone(), (total, errors))
            })
            .collect()
    }

    pub fn set_project(&self, v: Value) {
        self.state.lock().unwrap().project = v.clone();
        self.emit(json!({"type": "project", "project": v}));
    }

    pub fn set_graph(&self, nodes: Vec<Node>, edges: Vec<Edge>) {
        let mut s = self.state.lock().unwrap();
        s.nodes = nodes;
        s.edges = edges;
        self.emit(json!({"type": "graph", "nodes": s.nodes, "edges": s.edges}));
    }

    pub fn node(&self, id: &str) -> Option<Node> {
        self.state
            .lock()
            .unwrap()
            .nodes
            .iter()
            .find(|n| n.id == id)
            .cloned()
    }

    /// Update a node's status, AWS id and merge detail fields.
    pub fn update(&self, id: &str, status: &str, aws_id: Option<String>, detail: Value) {
        let mut s = self.state.lock().unwrap();
        if let Some(n) = s.nodes.iter_mut().find(|n| n.id == id) {
            if n.status == status && aws_id.is_none() && detail.is_null() {
                return;
            }
            n.status = status.to_string();
            if aws_id.is_some() {
                n.aws_id = aws_id;
            }
            if let (Value::Object(into), Value::Object(from)) = (&mut n.detail, detail) {
                into.extend(from);
            }
            self.emit(json!({"type": "node", "node": n}));
        }
    }

    pub fn phase(&self, msg: impl Into<String>) {
        let msg = msg.into();
        println!("  {msg}");
        let v = json!({"ts": now_ms(), "msg": msg});
        self.state.lock().unwrap().phases.push(v.clone());
        self.emit(json!({"type": "phase", "phase": v}));
    }

    pub fn log(&self, service: &str, line: String) {
        let mut s = self.state.lock().unwrap();
        let q = s.logs.entry(service.to_string()).or_default();
        q.push_back(line.clone());
        while q.len() > 300 {
            q.pop_front();
        }
        self.emit(json!({"type": "log", "service": service, "line": line}));
    }

    pub fn request(&self, r: Request) {
        let mut s = self.state.lock().unwrap();
        let rkey = format!("{}#{}", r.service, r.replica);
        let rst = s.rstats.entry(rkey.clone()).or_default();
        rst.add(&r);
        let rstats = rst.clone();
        let st = s.stats.entry(r.service.clone()).or_default();
        st.add(&r);
        let stats = st.clone();
        s.requests.push_back(r.clone());
        while s.requests.len() > 1000 {
            s.requests.pop_front();
        }
        self.emit(json!({"type": "request", "request": r, "service": r.service, "stats": stats, "rkey": rkey, "rstats": rstats}));
    }

    /// Total requests per second seen across services in the last 10 s.
    pub fn total_rps(&self) -> f64 {
        self.state
            .lock()
            .unwrap()
            .stats
            .values()
            .map(|s| s.rps)
            .sum()
    }

    /// Observed mean response bytes across all services (0.0 if no traffic yet).
    pub fn avg_response_bytes(&self) -> f64 {
        let s = self.state.lock().unwrap();
        let (bytes, total): (u64, u64) = s.stats.values().fold((0, 0), |a, x| {
            (
                a.0.saturating_add(x.bytes_total),
                a.1.saturating_add(x.total),
            )
        });
        if total > 0 {
            bytes as f64 / total as f64
        } else {
            0.0
        }
    }

    pub fn set_cost(&self, v: Value) {
        self.state.lock().unwrap().cost = v.clone();
        self.emit(json!({"type": "cost", "cost": v}));
    }

    pub fn chaos_event(&self, v: Value) {
        let mut s = self.state.lock().unwrap();
        s.chaos.push_back(v.clone());
        while s.chaos.len() > 100 {
            s.chaos.pop_front();
        }
        self.emit(json!({"type": "chaos", "event": v}));
    }

    /// Tells open dashboards the list of journeys changed.
    pub fn set_scenarios_names(&self, names: Vec<String>) {
        self.emit(json!({"type": "journeys", "names": names}));
    }

    /// Snapshot plus every buffered request (for analysis, not for the browser).
    pub fn snapshot_full(&self) -> Value {
        let mut v = self.snapshot();
        v["all_requests"] = json!(self
            .state
            .lock()
            .unwrap()
            .requests
            .iter()
            .collect::<Vec<_>>());
        v
    }

    pub fn set_rca(&self, v: Value) {
        self.state.lock().unwrap().rca = v.clone();
        self.emit(json!({"type": "rca", "rca": v}));
    }

    pub fn set_mock(&self, v: Value) {
        self.state.lock().unwrap().mock = v.clone();
        self.emit(json!({"type": "mock", "mock": v}));
    }

    pub fn set_mock_hosts(&self, hosts: Vec<String>) {
        self.state.lock().unwrap().mock_hosts = hosts.clone();
        self.emit(json!({"type": "mock_hosts", "hosts": hosts}));
    }

    pub fn set_api(&self, v: Value) {
        self.state.lock().unwrap().api = v.clone();
        self.emit(json!({"type": "api", "api": v}));
    }

    pub fn set_db(&self, v: Value) {
        self.state.lock().unwrap().db = v.clone();
        self.emit(json!({"type": "db", "db": v}));
    }

    pub fn set_scenarios(&self, v: Value) {
        self.state.lock().unwrap().scenarios = v.clone();
        self.emit(json!({"type": "scenarios", "scenarios": v}));
    }

    pub fn set_review(&self, v: Value) {
        self.state.lock().unwrap().review = v.clone();
        self.emit(json!({"type": "review", "review": v}));
    }

    pub fn set_loadgen(&self, v: Value) {
        self.state.lock().unwrap().loadgen = v.clone();
        self.emit(json!({"type": "loadgen", "loadgen": v}));
    }
}
