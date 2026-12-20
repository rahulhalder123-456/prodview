//! Root-cause analysis by time-series attribution, no AI.
//! Every 5 s it records a window: requests (count, errors, p95, per journey step),
//! database time per SQL statement (from pg_stat_statements deltas) and chaos events.
//! When latency or errors leave their baseline (median of the previous windows), it
//! explains the incident with numbers: which steps slowed, which queries own the
//! extra database time (share of the delta and Pearson correlation with p95 over the
//! last two minutes), whether traffic rose, and what chaos coincided.

use crate::hub::{now_ms, Hub};
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

const WINDOW_MS: i64 = 5000;

#[derive(Clone, Default)]
struct Window {
    count: usize,
    errors: usize,
    p95: f64,
    steps: BTreeMap<String, (usize, f64)>, // label -> (count, p95)
    errors_by: BTreeMap<String, usize>,    // "step: status" -> count
    query_ms: BTreeMap<String, f64>,       // statement -> ms of DB time in this window
    chaos: Vec<String>,
    users: f64,                            // concurrent simulated users
    bytes: BTreeMap<String, (f64, usize)>, // step -> (response bytes sum, count)
    cpu: BTreeMap<String, (f64, f64)>,     // container -> (CPU % of one core, limit in cores)
}

/// CPU use of every service container of the project, as % of one core, with each limit.
async fn cpu_sample(
    containers: &[String],
    limits: &BTreeMap<String, f64>,
) -> BTreeMap<String, (f64, f64)> {
    let mut out = BTreeMap::new();
    if containers.is_empty() {
        return out;
    }
    let mut args = vec!["stats", "--no-stream", "--format", "{{.Name}} {{.CPUPerc}}"];
    for c in containers {
        args.push(c.as_str());
    }
    let Ok(o) = tokio::process::Command::new("docker")
        .args(&args)
        .output()
        .await
    else {
        return out;
    };
    for line in String::from_utf8_lossy(&o.stdout).lines() {
        let mut it = line.split_whitespace();
        let (Some(name), Some(pct)) = (it.next(), it.next()) else {
            continue;
        };
        let pct: f64 = pct.trim_end_matches('%').parse().unwrap_or(0.0);
        let limit = limits
            .iter()
            .find(|(k, _)| name.starts_with(k.as_str()))
            .map(|(_, v)| *v)
            .unwrap_or(0.0);
        out.insert(name.to_string(), (pct, limit));
    }
    out
}

fn p95(v: &mut [f64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(f64::total_cmp);
    v[((v.len() as f64 - 1.0) * 0.95).round() as usize]
}

fn median(mut v: Vec<f64>) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

fn pearson(x: &[f64], y: &[f64]) -> f64 {
    let n = x.len().min(y.len()) as f64;
    if n < 4.0 {
        return 0.0;
    }
    let (mx, my) = (x.iter().sum::<f64>() / n, y.iter().sum::<f64>() / n);
    let (mut sxy, mut sxx, mut syy) = (0.0, 0.0, 0.0);
    for (a, b) in x.iter().zip(y) {
        sxy += (a - mx) * (b - my);
        sxx += (a - mx).powi(2);
        syy += (b - my).powi(2);
    }
    if sxx == 0.0 || syy == 0.0 {
        0.0
    } else {
        sxy / (sxx * syy).sqrt()
    }
}

pub fn active_chaos_msgs(events: &[Value], now: i64) -> Vec<String> {
    let mut out = Vec::new();
    for e in events {
        let ts = e["ts"].as_i64().unwrap_or(0);
        let until = e["until"].as_i64().unwrap_or(0);
        if ts >= now - 2 * WINDOW_MS || until >= now {
            let msg = e["msg"].as_str().unwrap_or("");
            if !msg.is_empty() && !out.iter().any(|x| x == msg) {
                out.push(msg.to_string());
            }
        }
    }
    out
}

fn short(q: &str) -> String {
    let q = q.split_whitespace().collect::<Vec<_>>().join(" ");
    if q.len() > 90 {
        format!(
            "{}…",
            &q[..q.char_indices().nth(89).map(|(i, _)| i).unwrap_or(q.len())]
        )
    } else {
        q
    }
}

pub fn start(p: &crate::project::Project, hub: Hub) {
    let names = crate::runtime::Names {
        project: crate::runtime::slug(&p.name),
    };
    // Exact container prefix -> CPU limit per service task, in cores (cpu units / 1024)
    let limits: BTreeMap<String, f64> = p
        .services
        .iter()
        .map(|s| {
            (
                format!("pv-{}-svc-{}-", names.project, s.name),
                s.cpu as f64 / 1024.0,
            )
        })
        .collect();
    let mut containers: Vec<String> = p
        .services
        .iter()
        .flat_map(|s| (0..s.replicas.max(1)).map(|r| names.svc(&s.name, r)))
        .collect();
    for d in &p.databases {
        containers.push(names.db(&d.name));
    }
    tokio::spawn(async move {
        let mut hist: VecDeque<Window> = VecDeque::new();
        let mut prev_totals: BTreeMap<String, f64> = BTreeMap::new();
        let mut last_incident: BTreeMap<&'static str, i64> = BTreeMap::new();
        let mut incidents: VecDeque<Value> = VecDeque::new();
        // per step: typical response size and p50 at the start of the run (first windows seen)
        let mut first: BTreeMap<String, (f64, f64, usize)> = BTreeMap::new(); // bytes avg, p50, windows
        let mut last_growth: i64 = 0;
        loop {
            tokio::time::sleep(Duration::from_millis(WINDOW_MS as u64)).await;
            let now = now_ms();
            let snap = hub.snapshot_full();
            // ---- build the window ----
            let mut w = Window::default();
            let mut lat = vec![];
            let mut by_step: BTreeMap<String, Vec<f64>> = BTreeMap::new();
            for r in snap["all_requests"].as_array().into_iter().flatten() {
                if r["ts"].as_i64().unwrap_or(0) < now - WINDOW_MS {
                    continue;
                }
                let ms = r["ms"].as_f64().unwrap_or(0.0);
                let status = r["status"].as_u64().unwrap_or(0);
                lat.push(ms);
                w.count += 1;
                let label = r["scenario"].as_str().map(String::from).unwrap_or_else(|| {
                    format!(
                        "{} {}",
                        r["method"].as_str().unwrap_or(""),
                        crate::flows::template(r["path"].as_str().unwrap_or(""))
                    )
                });
                by_step.entry(label.clone()).or_default().push(ms);
                let b = w.bytes.entry(label.clone()).or_default();
                b.0 += r["bytes"].as_f64().unwrap_or(0.0);
                b.1 += 1;
                if status >= 500 || status == 0 {
                    w.errors += 1;
                    *w.errors_by
                        .entry(format!("{label} → {status}"))
                        .or_default() += 1;
                }
            }
            w.p95 = p95(&mut lat);
            for (k, mut v) in by_step {
                w.steps.insert(k, (v.len(), p95(&mut v)));
            }
            for (_, d) in snap["db"]["postgres"].as_object().into_iter().flatten() {
                for q in d["top"].as_array().into_iter().flatten() {
                    let text = q["query"].as_str().unwrap_or("").to_string();
                    let total = q["total_ms"].as_f64().unwrap_or(0.0);
                    if let Some(prev) = prev_totals.get(&text) {
                        w.query_ms.insert(text.clone(), (total - prev).max(0.0));
                    }
                    prev_totals.insert(text, total);
                }
            }
            w.users = snap["scenarios"]["active_users"].as_f64().unwrap_or(0.0);
            w.cpu = cpu_sample(&containers, &limits).await;
            if let Some(evts) = snap["chaos"].as_array() {
                w.chaos = active_chaos_msgs(evts, now);
            }
            // ---- slow trend: data growth (a gradual climb never trips the spike detector) ----
            let mut growth: Vec<String> = vec![];
            for (step, (sum, n)) in &w.bytes {
                if *n == 0 {
                    continue;
                }
                let avg = sum / *n as f64;
                let p = w.steps.get(step).map(|s| s.1).unwrap_or(0.0);
                let e = first.entry(step.clone()).or_insert((0.0, 0.0, 0));
                if e.2 < 6 {
                    // learn the starting point from the first six windows with this step
                    e.0 = (e.0 * e.2 as f64 + avg) / (e.2 + 1) as f64;
                    e.1 = (e.1 * e.2 as f64 + p) / (e.2 + 1) as f64;
                    e.2 += 1;
                    continue;
                }
                if avg > 3.0 * e.0.max(1.0) && avg > 2048.0 {
                    let kb = |b: f64| {
                        if b >= 1024.0 * 1024.0 {
                            format!("{:.1} MB", b / 1048576.0)
                        } else {
                            format!("{:.0} KB", b / 1024.0)
                        }
                    };
                    growth.push(format!("response of {step} grew {} → {} ({:.0}×) since the run started{}: data growth, the endpoint returns an unbounded list → paginate it",
                        kb(e.0.max(1.0)), kb(avg), avg / e.0.max(1.0),
                        if e.1 > 0.0 && p > 2.0 * e.1 { format!(", and its p95 went {:.0} → {:.0} ms", e.1, p) } else { String::new() }));
                }
            }
            if !growth.is_empty() && now - last_growth > 600_000 {
                last_growth = now;
                growth.sort();
                let inc = json!({"ts": now, "kind": "growth", "headline": format!("{} endpoint(s) keep returning more data as the database grows", growth.len()), "evidence": growth.clone()});
                hub.phase(format!("trend: {} endpoint(s) growing", growth.len()));
                incidents.push_front(inc);
                incidents.truncate(30);
                hub.set_rca(json!(incidents));
            }
            // ---- detect against the baseline (previous 12 windows with traffic) ----
            let base: Vec<&Window> = hist
                .iter()
                .rev()
                .filter(|x| x.count >= 5)
                .take(12)
                .collect();
            if base.len() >= 4 && w.count >= 5 {
                let base_p95 = median(base.iter().map(|x| x.p95).collect());
                let base_err = median(
                    base.iter()
                        .map(|x| x.errors as f64 / x.count.max(1) as f64)
                        .collect(),
                );
                let base_rps = median(base.iter().map(|x| x.count as f64).collect());
                let err_rate = w.errors as f64 / w.count as f64;
                let slow = w.p95 > (2.0 * base_p95).max(base_p95 + 150.0);
                let failing = err_rate > 0.02 && err_rate > 3.0 * base_err;
                let kind: Option<&'static str> = if failing {
                    Some("errors")
                } else if slow {
                    Some("latency")
                } else {
                    None
                };
                if let Some(kind) = kind {
                    if now - last_incident.get(kind).copied().unwrap_or(0) > 30_000 {
                        last_incident.insert(kind, now);
                        let mut ev: Vec<String> = vec![];
                        let headline = if kind == "errors" {
                            format!(
                                "{:.1}% of requests failing (baseline {:.1}%)",
                                100.0 * err_rate,
                                100.0 * base_err
                            )
                        } else {
                            format!(
                                "p95 latency {:.0} ms (baseline {:.0} ms, {:.1}×)",
                                w.p95,
                                base_p95,
                                w.p95 / base_p95.max(1.0)
                            )
                        };
                        // traffic
                        let ratio = w.count as f64 / base_rps.max(1.0);
                        if ratio > 1.5 {
                            ev.push(format!(
                                "traffic is {ratio:.1}× its baseline ({:.1} → {:.1} req/s)",
                                base_rps / 5.0,
                                w.count as f64 / 5.0
                            ));
                        }
                        // saturation: more users, no more throughput
                        let base_users = median(base.iter().map(|x| x.users).collect());
                        if base_users > 0.0
                            && w.users > 1.5 * base_users
                            && ratio < 0.6 * (w.users / base_users)
                        {
                            ev.push(format!("concurrent users {base_users:.0} → {:.0} ({:.1}×) but throughput only {ratio:.1}×: requests are queuing, the service is saturated",
                                w.users, w.users / base_users));
                        }
                        // CPU: tasks at their limit are the bottleneck
                        for (name, (pct, limit)) in &w.cpu {
                            if *limit > 0.0 {
                                let used = pct / 100.0 / limit;
                                if used > 0.85 {
                                    ev.push(format!("{name} uses {:.0}% of its {limit} vCPU limit: CPU-bound (more tasks or a bigger task size)", 100.0 * used.min(1.5)));
                                }
                            } else if *pct > 90.0 {
                                ev.push(format!("{name} at {pct:.0}% of a core"));
                            }
                        }
                        // chaos
                        for c in &w.chaos {
                            ev.push(format!("coincides with chaos: {c}"));
                        }
                        // errors by step and status
                        let mut errs: Vec<(&String, &usize)> = w.errors_by.iter().collect();
                        errs.sort_by(|a, b| b.1.cmp(a.1));
                        for (k, n) in errs.iter().take(3) {
                            ev.push(format!("{n} failure(s): {k}"));
                        }
                        // steps that slowed the most
                        let mut slowed: Vec<(String, f64, f64)> = w
                            .steps
                            .iter()
                            .filter(|(_, (n, _))| *n >= 2)
                            .filter_map(|(k, (_, p))| {
                                let b = median(
                                    base.iter()
                                        .filter_map(|x| x.steps.get(k).map(|s| s.1))
                                        .collect(),
                                );
                                (b > 0.0 && *p > 1.5 * b && *p - b > 50.0)
                                    .then(|| (k.clone(), b, *p))
                            })
                            .collect();
                        slowed.sort_by(|a, b| (b.2 - b.1).total_cmp(&(a.2 - a.1)));
                        for (k, b, p) in slowed.iter().take(3) {
                            ev.push(format!("step slowed: {k} {b:.0} → {p:.0} ms"));
                        }
                        // database time: share of the increase per statement, and correlation with p95
                        let base_db: BTreeMap<&String, f64> = w
                            .query_ms
                            .keys()
                            .map(|k| {
                                (
                                    k,
                                    median(
                                        base.iter()
                                            .filter_map(|x| x.query_ms.get(k).copied())
                                            .collect(),
                                    ),
                                )
                            })
                            .collect();
                        let deltas: Vec<(&String, f64)> = w
                            .query_ms
                            .iter()
                            .map(|(k, v)| (k, v - base_db.get(k).copied().unwrap_or(0.0)))
                            .filter(|(_, d)| *d > 0.0)
                            .collect();
                        let total: f64 = deltas.iter().map(|(_, d)| d).sum();
                        if total > 50.0 {
                            let series_p95: Vec<f64> = hist
                                .iter()
                                .rev()
                                .take(24)
                                .rev()
                                .map(|x| x.p95)
                                .chain(std::iter::once(w.p95))
                                .collect();
                            let mut ranked = deltas.clone();
                            ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
                            for (q, d) in ranked.iter().take(2) {
                                let series_q: Vec<f64> = hist
                                    .iter()
                                    .rev()
                                    .take(24)
                                    .rev()
                                    .map(|x| x.query_ms.get(*q).copied().unwrap_or(0.0))
                                    .chain(std::iter::once(w.query_ms[*q]))
                                    .collect();
                                ev.push(format!("{:.0}% of the extra database time ({:.0} ms/5 s) is `{}` (correlation with p95 r = {:.2})",
                                    100.0 * d / total, d, short(q), pearson(&series_q, &series_p95)));
                            }
                        }
                        for g in growth.iter().take(3) {
                            ev.push(g.clone());
                        }
                        if ev.is_empty() {
                            ev.push("no single step, query or event stands out: look at the Logs tab around this time".into());
                        }
                        let inc =
                            json!({"ts": now, "kind": kind, "headline": headline, "evidence": ev});
                        hub.phase(format!("incident: {headline}"));
                        incidents.push_front(inc);
                        incidents.truncate(30);
                        hub.set_rca(json!(incidents));
                    }
                }
            }
            hist.push_back(w);
            while hist.len() > 60 {
                hist.pop_front();
            }
        }
    });
}
