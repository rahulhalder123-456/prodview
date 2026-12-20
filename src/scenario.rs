//! Scenario traffic: virtual users replay weighted user journeys through the load
//! balancer. Each user has its own client IP (X-Forwarded-For / CF-Connecting-IP)
//! so per-IP rate limits behave as with real users, and values saved from one
//! response ({{otp}}, {{token}}, …) feed the next request.
//!
//! Templates: {{var}}, {{vu}}, {{iter}}, {{ip}}, {{uuid}}, {{rand:A:B}}.

use crate::hub::Hub;
use crate::project::{Scenario, Step};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default, Clone)]
struct StepStats {
    count: u64,
    failed: u64,
    lat: Vec<f64>,
    last_error: String,
    last_error_at: i64,
    /// 403 for this user in an auto journey: the page is not for their role
    forbidden: u64,
}

#[derive(Default, Clone)]
struct ScenStats {
    iterations: u64,
    ok: u64,
    failed: u64,
    steps: BTreeMap<usize, (String, String, StepStats)>, // index -> (name, method path, stats)
}

#[derive(Clone, Default)]
pub struct Runner {
    active: Arc<AtomicU64>,
    running: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    stats: Arc<Mutex<HashMap<String, ScenStats>>>,
    users: Arc<AtomicU64>,
}

fn rng(seed: &mut u64) -> u64 {
    // xorshift64*: per-user, no shared lock, good enough for picking test data
    *seed ^= *seed >> 12;
    *seed ^= *seed << 25;
    *seed ^= *seed >> 27;
    seed.wrapping_mul(0x2545F4914F6CDD1D)
}

fn render(t: &str, vars: &HashMap<String, String>, seed: &mut u64) -> String {
    // {{pick:NAME}}: one value of a list, fixed per virtual user
    let t = &Regex::new(r"\{\{\s*pick:([A-Za-z0-9_]+)\s*\}\}")
        .unwrap()
        .replace_all(t, |c: &regex::Captures| {
            let items: Vec<&str> = vars
                .get(&format!("__list_{}", &c[1]))
                .map(|s| s.split('\u{1f}').collect())
                .unwrap_or_default();
            let vu: usize = vars.get("vu").and_then(|v| v.parse().ok()).unwrap_or(1);
            if items.is_empty() {
                String::new()
            } else {
                items[(vu - 1) % items.len()].to_string()
            }
        })
        .to_string();
    let re = Regex::new(r"\{\{\s*([a-zA-Z0-9_.]+)(?::(-?\d+):(-?\d+))?\s*\}\}").unwrap();
    let mut out = String::new();
    let mut last = 0;
    for c in re.captures_iter(t) {
        let m = c.get(0).unwrap();
        out.push_str(&t[last..m.start()]);
        let key = &c[1];
        let v = match key {
            "rand" => {
                let (a, b): (i64, i64) = (
                    c.get(2).map_or(0, |x| x.as_str().parse().unwrap_or(0)),
                    c.get(3).map_or(100, |x| x.as_str().parse().unwrap_or(100)),
                );
                (a + (rng(seed) % ((b - a + 1).max(1) as u64)) as i64).to_string()
            }
            "uuid" => format!("{:016x}{:016x}", rng(seed), rng(seed)),
            // {{vu:A:B}}: a stable value per virtual user, spread over A..B
            "vu" if c.get(2).is_some() => {
                let (a, b): (i64, i64) = (c[2].parse().unwrap_or(1), c[3].parse().unwrap_or(1));
                let vu: i64 = vars.get("vu").and_then(|v| v.parse().ok()).unwrap_or(1);
                (a + (vu - 1).rem_euclid((b - a + 1).max(1))).to_string()
            }
            _ => vars.get(key).cloned().unwrap_or_default(),
        };
        out.push_str(&v);
        last = m.end();
    }
    out.push_str(&t[last..]);
    out
}

fn render_json(v: &Value, vars: &HashMap<String, String>, seed: &mut u64) -> Value {
    match v {
        Value::String(s) => Value::String(render(s, vars, seed)),
        Value::Array(a) => Value::Array(a.iter().map(|x| render_json(x, vars, seed)).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, x)| (k.clone(), render_json(x, vars, seed)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn dig<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.')
        .filter(|p| !p.is_empty())
        .try_fold(v, |cur, part| match part.parse::<usize>() {
            Ok(i) if cur.is_array() => cur.get(i),
            _ => cur.get(part),
        })
}

/// Fraction of the peak users active at `t` seconds into a `period`-second cycle.
pub fn shape_level(shape: &str, t: f64, period: f64) -> f64 {
    let x = (t % period) / period;
    match shape {
        // a sale: quiet, doors open, peak, long tail
        "blackfriday" => {
            if x < 0.10 {
                0.10
            } else if x < 0.25 {
                0.10 + 0.90 * (x - 0.10) / 0.15
            } else if x < 0.70 {
                1.0
            } else {
                1.0 - 0.7 * (x - 0.70) / 0.30
            }
        }
        // a link goes viral: near nothing, then everyone at once, then gone
        "flash" => {
            if (0.20..0.50).contains(&x) {
                1.0
            } else {
                0.05
            }
        }
        "ramp" => (t / period).clamp(0.05, 1.0),
        // a compressed day: night trough, two daytime peaks
        "wave" => 0.15 + 0.85 * (std::f64::consts::PI * 2.0 * x).sin().powi(2),
        _ => 1.0,
    }
}

fn pct(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    sorted[((sorted.len() as f64 - 1.0) * q).round() as usize]
}

impl Runner {
    /// `shape`: steady | ramp | blackfriday | flash | wave | herd | retrystorm; `period` seconds per cycle.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        &self,
        scenarios: Vec<Scenario>,
        users: u32,
        shape: String,
        period: f64,
        alb_port: u16,
        mail_port: u16,
        hub: Hub,
    ) {
        let users = users.clamp(1, 500);
        let scenarios: Vec<Scenario> = scenarios
            .into_iter()
            .filter(|s| !s.steps.is_empty() && s.weight > 0.0)
            .collect();
        if scenarios.is_empty() {
            return;
        }
        self.running.store(true, Ordering::SeqCst);
        self.users.store(users as u64, Ordering::SeqCst);
        let gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.stats.lock().unwrap().clear();
        let scenarios = Arc::new(scenarios);
        let total_weight: f64 = scenarios.iter().map(|s| s.weight).sum();
        let period = period.clamp(10.0, 3600.0);
        let started = Instant::now();
        hub.set_loadgen(json!({"running": true, "mode": "scenarios", "users": users, "shape": shape, "period": period,
            "scenarios": scenarios.iter().map(|s| s.name.clone()).collect::<Vec<_>>()}));
        // shape controller: how many users are active right now
        {
            let (running, generation, active, shape) = (
                self.running.clone(),
                self.generation.clone(),
                self.active.clone(),
                shape.clone(),
            );
            tokio::spawn(async move {
                while running.load(Ordering::SeqCst) && generation.load(Ordering::SeqCst) == gen {
                    let level = shape_level(&shape, started.elapsed().as_secs_f64(), period);
                    active.store(
                        ((users as f64) * level).ceil().max(1.0) as u64,
                        Ordering::SeqCst,
                    );
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            });
        }
        let herd = shape == "herd";
        let retry_storm = shape == "retrystorm";
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap();
        for vu in 1..=users as u64 {
            let (running, generation, stats, scen, client, active) = (
                self.running.clone(),
                self.generation.clone(),
                self.stats.clone(),
                scenarios.clone(),
                client.clone(),
                self.active.clone(),
            );
            tokio::spawn(async move {
                let mut seed = 0x9E3779B97F4A7C15u64 ^ (vu * 0x100000001B3);
                let ip = format!("10.{}.{}.{}", 20 + vu / 65536, (vu / 256) % 256, vu % 256);
                // stagger start so users do not arrive in one burst
                tokio::time::sleep(Duration::from_millis(rng(&mut seed) % 2000)).await;
                let mut iter = 0u64;
                // per scenario: the user's variables and whether they hold a session
                let mut sessions: HashMap<String, (HashMap<String, String>, bool)> = HashMap::new();
                while running.load(Ordering::SeqCst) && generation.load(Ordering::SeqCst) == gen {
                    if vu > active.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    }
                    if herd {
                        // everyone fires on the same 5-second boundary
                        let ms = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap()
                            .as_millis() as u64;
                        tokio::time::sleep(Duration::from_millis(5000 - ms % 5000)).await;
                    }
                    iter += 1;
                    let mut pick = (rng(&mut seed) % 10_000) as f64 / 10_000.0 * total_weight;
                    let sc = scen
                        .iter()
                        .find(|s| {
                            pick -= s.weight;
                            pick < 0.0
                        })
                        .unwrap_or(&scen[0]);
                    let (mut vars, mut logged_in) =
                        sessions.remove(&sc.name).unwrap_or_else(|| {
                            // first visit: the user's identity is fixed for the whole run
                            let mut v: HashMap<String, String> = HashMap::new();
                            v.insert("vu".into(), vu.to_string());
                            v.insert("ip".into(), ip.clone());
                            for (name, items) in &sc.lists {
                                v.insert(format!("__list_{name}"), items.join("\u{1f}"));
                            }
                            for (k, t) in &sc.vars {
                                let r = render(t, &v, &mut seed);
                                v.insert(k.clone(), r);
                            }
                            (v, false)
                        });
                    vars.insert("iter".into(), iter.to_string());
                    let mut ok = true;
                    for (i, step) in sc.steps.iter().enumerate() {
                        if !(running.load(Ordering::SeqCst)
                            && generation.load(Ordering::SeqCst) == gen)
                        {
                            return;
                        }
                        if step.once && logged_in {
                            continue;
                        }
                        if needs_missing(step, &vars) {
                            continue; // e.g. a detail page when the list was empty
                        }
                        let (mut passed, mut ms, mut err) =
                            run_step(&client, alb_port, mail_port, sc, step, &mut vars, &mut seed)
                                .await;
                        // retry storm: clients retry failures at once, with no backoff
                        // auto journeys: a 403 means "not for this user's role", like a person who never
                        // sees that page; count it apart and move on
                        let auto = sc.name.starts_with("Auto") || sc.name.starts_with("Flow");
                        if auto && !passed && err.starts_with("403") && !step.once {
                            let mut st = stats.lock().unwrap();
                            let s = st.entry(sc.name.clone()).or_default();
                            let label = step
                                .name
                                .clone()
                                .unwrap_or_else(|| format!("{} {}", step.method, step.path));
                            let e = s.steps.entry(i).or_insert_with(|| {
                                (
                                    label,
                                    format!("{} {}", step.method.to_uppercase(), step.path),
                                    StepStats::default(),
                                )
                            });
                            e.2.count += 1;
                            e.2.forbidden += 1;
                            continue;
                        }
                        let mut tries = 0;
                        while retry_storm && !passed && tries < 3 {
                            tries += 1;
                            (passed, ms, err) = run_step(
                                &client, alb_port, mail_port, sc, step, &mut vars, &mut seed,
                            )
                            .await;
                        }
                        {
                            let mut st = stats.lock().unwrap();
                            let s = st.entry(sc.name.clone()).or_default();
                            let label = step
                                .name
                                .clone()
                                .unwrap_or_else(|| format!("{} {}", step.method, step.path));
                            let e = s.steps.entry(i).or_insert_with(|| {
                                (
                                    label,
                                    format!("{} {}", step.method.to_uppercase(), step.path),
                                    StepStats::default(),
                                )
                            });
                            e.2.count += 1;
                            e.2.lat.push(ms);
                            if e.2.lat.len() > 400 {
                                e.2.lat.remove(0);
                            }
                            if !passed {
                                e.2.failed += 1;
                                e.2.last_error = err.clone();
                                e.2.last_error_at = crate::hub::now_ms();
                            }
                        }
                        if passed && step.once && !sc.steps[i + 1..].iter().any(|s| s.once) {
                            logged_in = true; // last login step done: the session starts now
                        }
                        if !passed {
                            ok = false;
                            if err.starts_with("401") || step.once {
                                logged_in = false; // session expired or login failed: log in again next time
                            }
                            break;
                        }
                        if sc.think_ms > 0 {
                            let jitter = rng(&mut seed) % (sc.think_ms / 2 + 1);
                            tokio::time::sleep(Duration::from_millis(sc.think_ms / 2 + jitter))
                                .await;
                        }
                    }
                    if ok && sc.steps.iter().any(|s| s.once) {
                        logged_in = true;
                    }
                    sessions.insert(sc.name.clone(), (vars, logged_in));
                    {
                        let mut st = stats.lock().unwrap();
                        let s = st.entry(sc.name.clone()).or_default();
                        s.iterations += 1;
                        if ok {
                            s.ok += 1
                        } else {
                            s.failed += 1
                        }
                    }
                    if !ok {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                }
            });
        }
        // publish stats every second while this generation runs
        let (running, generation, stats, active_c) = (
            self.running.clone(),
            self.generation.clone(),
            self.stats.clone(),
            self.active.clone(),
        );
        tokio::spawn(async move {
            let active = active_c;
            while running.load(Ordering::SeqCst) && generation.load(Ordering::SeqCst) == gen {
                let mut sum = Self::summary(&stats);
                sum = json!({"active_users": active.load(Ordering::SeqCst), "peak_users": users, "list": sum});
                hub.set_scenarios(sum);
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            hub.set_scenarios(
                json!({"active_users": 0, "peak_users": users, "list": Self::summary(&stats)}),
            );
        });
    }

    fn summary(stats: &Arc<Mutex<HashMap<String, ScenStats>>>) -> Value {
        let st = stats.lock().unwrap();
        let mut out: Vec<Value> = st
            .iter()
            .map(|(name, s)| {
                let steps: Vec<Value> = s
                    .steps
                    .values()
                    .map(|(label, route, x)| {
                        let mut l = x.lat.clone();
                        l.sort_by(f64::total_cmp);
                        json!({"name": label, "route": route, "count": x.count, "failed": x.failed,
                               "p50": pct(&l, 0.5), "p95": pct(&l, 0.95), "last_error": x.last_error,
                               "forbidden": x.forbidden, "error_age_s": if x.last_error_at > 0 { (crate::hub::now_ms() - x.last_error_at) / 1000 } else { -1 }})
                    })
                    .collect();
                json!({"name": name, "iterations": s.iterations, "ok": s.ok, "failed": s.failed, "steps": steps})
            })
            .collect();
        out.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        json!(out)
    }

    pub fn stop(&self, hub: &Hub) {
        self.running.store(false, Ordering::SeqCst);
        hub.set_loadgen(json!({"running": false, "mode": "scenarios", "users": self.users.load(Ordering::SeqCst)}));
    }
}

fn cookie_header(vars: &HashMap<String, String>) -> Option<String> {
    let raw = vars.get("__cookies").filter(|s| !s.is_empty())?;
    let map: BTreeMap<String, String> = serde_json::from_str(raw).ok()?;
    if map.is_empty() {
        None
    } else {
        Some(
            map.iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; "),
        )
    }
}

fn save_cookies(vars: &mut HashMap<String, String>, headers: &reqwest::header::HeaderMap) {
    let mut map: BTreeMap<String, String> = vars
        .get("__cookies")
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let mut changed = false;
    for val in headers.get_all(reqwest::header::SET_COOKIE) {
        if let Ok(s) = val.to_str() {
            if let Some(pair) = s.split(';').next() {
                if let Some((k, v)) = pair.split_once('=') {
                    let k = k.trim();
                    let v = v.trim();
                    if v.is_empty() {
                        map.remove(k);
                    } else {
                        map.insert(k.to_string(), v.to_string());
                    }
                    changed = true;
                }
            }
        }
    }
    if changed {
        vars.insert(
            "__cookies".into(),
            serde_json::to_string(&map).unwrap_or_default(),
        );
    }
}

async fn run_step(
    client: &reqwest::Client,
    alb_port: u16,
    mail_port: u16,
    sc: &Scenario,
    step: &Step,
    vars: &mut HashMap<String, String>,
    seed: &mut u64,
) -> (bool, f64, String) {
    if let Some(pattern) = &step.mailbox {
        return read_mail(client, mail_port, pattern, step, vars).await;
    }
    // an id not on screen: open the resource's list as this user first, like a person would
    let id_tok = Regex::new(r"\{\{\s*id:([A-Za-z0-9_-]+):\d+\s*\}\}").unwrap();
    if let Some(c) = id_tok.captures(&step.path) {
        let probe = resolve_ids(&step.path, vars);
        let rnd = !vars.get("__recent").is_some_and(|r| {
            r.contains(&format!("/{}", &c[1]))
                || r.contains(&format!("{}Id", c[1].trim_end_matches('s')))
        });
        if rnd {
            let before = &step.path[..c.get(0).unwrap().start()];
            let base_path = render(before.trim_end_matches('/'), vars, seed);
            let candidates = if base_path.is_empty() {
                vec!["/".to_string()]
            } else {
                vec![base_path.clone(), format!("{base_path}/")]
            };
            for list_path in candidates {
                let mut req = client
                    .get(format!("http://127.0.0.1:{alb_port}{list_path}"))
                    .header("x-prodview-sim", "1")
                    .header(
                        "x-forwarded-for",
                        vars.get("ip").cloned().unwrap_or_default(),
                    )
                    .header(
                        "cf-connecting-ip",
                        vars.get("ip").cloned().unwrap_or_default(),
                    );
                if let Some(ck) = cookie_header(vars) {
                    req = req.header("cookie", ck);
                }
                for (k, v) in sc.headers.iter().chain(step.headers.iter()) {
                    let v = render(v, vars, seed);
                    if !v.is_empty() && !v.ends_with(' ') {
                        req = req.header(k.as_str(), v);
                    }
                }
                if let Ok(r) = req.send().await {
                    if r.status().is_success() {
                        save_cookies(vars, r.headers());
                        let text = r.text().await.unwrap_or_default();
                        remember(vars, &list_path, &text);
                        break;
                    }
                }
            }
        }
        let _ = probe;
    }
    let path = render(&resolve_ids(&step.path, vars), vars, seed);
    let method = step
        .method
        .to_uppercase()
        .parse()
        .unwrap_or(reqwest::Method::GET);
    let mut req = client
        .request(method, format!("http://127.0.0.1:{alb_port}{path}"))
        .header("x-prodview-sim", "1")
        // header values must be visible ASCII: "→" becomes ">", anything else "?"
        .header(
            "x-prodview-scenario",
            format!(
                "{} / {}",
                sc.name,
                step.name.clone().unwrap_or_else(|| path.clone())
            )
            .chars()
            .map(|c| {
                if c == '→' {
                    '>'
                } else if c.is_ascii() && !c.is_ascii_control() {
                    c
                } else {
                    '?'
                }
            })
            .collect::<String>(),
        )
        .header(
            "x-forwarded-for",
            vars.get("ip").cloned().unwrap_or_default(),
        )
        .header(
            "cf-connecting-ip",
            vars.get("ip").cloned().unwrap_or_default(),
        );
    if let Some(ck) = cookie_header(vars) {
        req = req.header("cookie", ck);
    }
    for (k, v) in sc.headers.iter().chain(step.headers.iter()) {
        let v = render(v, vars, seed);
        if !v.is_empty() && !v.ends_with(' ') {
            req = req.header(k.as_str(), v);
        }
    }
    if let Some(form) = &step.form {
        let pairs: Vec<(String, String)> = form
            .iter()
            .map(|(k, v)| (k.clone(), render(v, vars, seed)))
            .collect();
        req = req.form(&pairs);
    } else if let Some(body) = &step.json {
        req = req.json(&render_json(body, vars, seed));
    }
    let t = Instant::now();
    let resp = req.send().await;
    let ms = t.elapsed().as_secs_f64() * 1000.0;
    match resp {
        Err(e) => (false, ms, format!("unreachable: {e}")),
        Ok(r) => {
            let status = r.status().as_u16();
            save_cookies(vars, r.headers());
            let text = r.text().await.unwrap_or_default();
            let passed = match step.expect {
                Some(code) => status == code,
                None => status < 400,
            };
            if passed {
                remember(vars, &path, &text);
            }
            if passed && !step.save.is_empty() {
                let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                for (name, path) in &step.save {
                    match dig(&v, path) {
                        Some(Value::String(s)) => {
                            vars.insert(name.clone(), s.clone());
                        }
                        // nothing to save (an empty list): later steps that need it are skipped
                        Some(Value::Null) | None => {
                            vars.remove(name);
                        }
                        Some(other) => {
                            vars.insert(name.clone(), other.to_string());
                        }
                    }
                }
            }
            let snippet: String = text.chars().take(160).collect();
            (
                passed,
                ms,
                if passed {
                    String::new()
                } else {
                    format!("{status}: {snippet}")
                },
            )
        }
    }
}

/// Polls the simulated mailbox for the newest email to {{ident}} and saves the regex capture.
async fn read_mail(
    client: &reqwest::Client,
    mail_port: u16,
    pattern: &str,
    step: &Step,
    vars: &mut HashMap<String, String>,
) -> (bool, f64, String) {
    let t = Instant::now();
    let to = vars.get("ident").cloned().unwrap_or_default();
    let base = format!("http://127.0.0.1:{mail_port}");
    let re = match Regex::new(pattern) {
        Ok(r) => r,
        Err(e) => return (false, 0.0, format!("bad mailbox regex: {e}")),
    };
    for _ in 0..20 {
        let url = format!(
            "{base}/api/v1/search?query={}&limit=1",
            crate::aws::enc(&format!("to:\"{to}\""))
        );
        if let Ok(r) = client.get(&url).send().await {
            if let Ok(v) = r.json::<Value>().await {
                if let Some(id) = v["messages"][0]["ID"].as_str() {
                    if let Ok(m) = client
                        .get(format!("{base}/api/v1/message/{id}"))
                        .send()
                        .await
                    {
                        if let Ok(m) = m.json::<Value>().await {
                            let text = format!(
                                "{} {}",
                                m["Subject"].as_str().unwrap_or(""),
                                m["Text"].as_str().unwrap_or("")
                            );
                            if let Some(c) = re.captures(&text) {
                                let val = c
                                    .get(1)
                                    .or(c.get(0))
                                    .map(|x| x.as_str().to_string())
                                    .unwrap_or_default();
                                for k in step.save.keys() {
                                    vars.insert(k.clone(), val.clone());
                                }
                                let _ = client
                                    .delete(format!("{base}/api/v1/messages"))
                                    .json(&json!({"IDs": [id]}))
                                    .send()
                                    .await;
                                return (true, t.elapsed().as_secs_f64() * 1000.0, String::new());
                            }
                        }
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    (
        false,
        t.elapsed().as_secs_f64() * 1000.0,
        format!("no email to {to} in the mailbox after 10 s"),
    )
}

/// True when the step's path, body, form or headers use a {{var}} that no earlier step produced.
fn needs_missing(step: &Step, vars: &HashMap<String, String>) -> bool {
    let re = Regex::new(r"\{\{\s*([A-Za-z_][A-Za-z0-9_]*)\s*\}\}").unwrap();
    let form_text = step
        .form
        .as_ref()
        .map(|f| f.values().cloned().collect::<Vec<_>>().join(" "))
        .unwrap_or_default();
    let hdr_text = step.headers.values().cloned().collect::<Vec<_>>().join(" ");
    let text = format!(
        "{} {} {} {}",
        step.path,
        step.json
            .as_ref()
            .map(|j| j.to_string())
            .unwrap_or_default(),
        form_text,
        hdr_text
    );
    let missing = re
        .captures_iter(&text)
        .any(|c| !vars.contains_key(&c[1]) && !matches!(&c[1], "vu" | "iter" | "ip" | "uuid"));
    missing
}

/// Keeps the last few JSON responses of this user, for {{id:RESOURCE}} resolution.
fn remember(vars: &mut HashMap<String, String>, path: &str, body: &str) {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return;
    };
    let mut recent: Vec<Value> = vars
        .get("__recent")
        .and_then(|r| serde_json::from_str(r).ok())
        .unwrap_or_default();
    recent.insert(0, json!({"path": path, "body": v}));
    recent.truncate(5);
    vars.insert("__recent".into(), Value::Array(recent).to_string());
}

fn find_key<'a>(v: &'a Value, keys: &[String]) -> Option<&'a Value> {
    match v {
        Value::Object(m) => {
            for k in keys {
                if let Some(x) = m.get(k).filter(|x| x.is_number() || x.is_string()) {
                    return Some(x);
                }
            }
            m.values().find_map(|x| find_key(x, keys))
        }
        Value::Array(a) => a.iter().find_map(|x| find_key(x, keys)),
        _ => None,
    }
}

/// {{id:patients:N}} → an id the user just saw: `id` from a list at …/patients, else a
/// `patientId` / `patient_id` field in a recent response, else a random 1..N.
fn resolve_ids(t: &str, vars: &HashMap<String, String>) -> String {
    let re = Regex::new(r"\{\{\s*id:([A-Za-z0-9_-]+):(\d+)\s*\}\}").unwrap();
    let recent: Vec<Value> = vars
        .get("__recent")
        .and_then(|r| serde_json::from_str(r).ok())
        .unwrap_or_default();
    re.replace_all(t, |c: &regex::Captures| {
        let res = &c[1];
        let one = res
            .strip_suffix("ies")
            .map(|x| format!("{x}y"))
            .unwrap_or_else(|| res.trim_end_matches('s').to_string());
        for r in &recent {
            let p = r["path"]
                .as_str()
                .unwrap_or("")
                .split('?')
                .next()
                .unwrap_or("")
                .trim_end_matches('/')
                .to_string();
            if p.ends_with(&format!("/{res}")) {
                let list = if r["body"].is_array() {
                    r["body"].clone()
                } else {
                    r["body"]["items"].clone()
                };
                if let Some(id) = list.get(0).and_then(|x| x.get("id")) {
                    return id
                        .as_str()
                        .map(String::from)
                        .unwrap_or_else(|| id.to_string());
                }
            }
        }
        let keys = vec![format!("{one}Id"), format!("{one}_id"), format!("{one}ID")];
        for r in &recent {
            if let Some(id) = find_key(&r["body"], &keys) {
                return id
                    .as_str()
                    .map(String::from)
                    .unwrap_or_else(|| id.to_string());
            }
        }
        let n: u64 = c[2].parse().unwrap_or(50);
        (1 + (vars
            .get("iter")
            .and_then(|i| i.parse::<u64>().ok())
            .unwrap_or(1)
            * 7919)
            % n.max(1))
        .to_string()
    })
    .to_string()
}
