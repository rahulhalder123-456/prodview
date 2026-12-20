//! Learns how users move through the app from access logs, no AI: requests are
//! grouped into sessions (same client, < 30 min apart), ids in URLs become {id},
//! and a first-order Markov chain of "page → next page" is counted. The most likely
//! journeys (beam search from START to END) become scenarios with their real share
//! of traffic and real think times, written to prodview.flows.toml.
//!
//! Formats: nginx/Apache combined or common log, uvicorn/gunicorn access lines,
//! JSON lines with method/path/status/ip/time fields.

use anyhow::{Context, Result};
use regex::Regex;
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone)]
struct Hit {
    client: String,
    ts: Option<i64>,
    method: String,
    path: String,
}

fn parse_time(s: &str) -> Option<i64> {
    // 10/Oct/2026:13:55:36 +0000  or  2026-10-10T13:55:36Z / 2026-10-10 13:55:36
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    if let Some(c) = Regex::new(r"(\d{2})/([A-Za-z]{3})/(\d{4}):(\d{2}):(\d{2}):(\d{2})")
        .unwrap()
        .captures(s)
    {
        let m = months.iter().position(|x| *x == &c[2])? as u32 + 1;
        let d = chrono::NaiveDate::from_ymd_opt(c[3].parse().ok()?, m, c[1].parse().ok()?)?;
        return Some(
            d.and_hms_opt(c[4].parse().ok()?, c[5].parse().ok()?, c[6].parse().ok()?)?
                .and_utc()
                .timestamp(),
        );
    }
    if let Some(c) = Regex::new(r"(\d{4})-(\d{2})-(\d{2})[T ](\d{2}):(\d{2}):(\d{2})")
        .unwrap()
        .captures(s)
    {
        let d = chrono::NaiveDate::from_ymd_opt(
            c[1].parse().ok()?,
            c[2].parse().ok()?,
            c[3].parse().ok()?,
        )?;
        return Some(
            d.and_hms_opt(c[4].parse().ok()?, c[5].parse().ok()?, c[6].parse().ok()?)?
                .and_utc()
                .timestamp(),
        );
    }
    None
}

fn parse_line(line: &str) -> Option<Hit> {
    let line = line.trim();
    if line.starts_with('{') {
        let v: serde_json::Value = serde_json::from_str(line).ok()?;
        let get = |keys: &[&str]| {
            keys.iter()
                .find_map(|k| v.get(*k).and_then(|x| x.as_str()).map(String::from))
        };
        let path = get(&["path", "url", "uri", "request_uri", "route"])?;
        return Some(Hit {
            client: get(&["ip", "client_ip", "remote_addr", "client", "user_id"])
                .unwrap_or_default(),
            ts: get(&["time", "timestamp", "ts", "@timestamp"]).and_then(|t| parse_time(&t)),
            method: get(&["method", "verb"])
                .unwrap_or_else(|| "GET".into())
                .to_uppercase(),
            path,
        });
    }
    let req = Regex::new(r#""([A-Z]+) ([^ "]+)[^"]*" (\d{3})"#)
        .unwrap()
        .captures(line)?;
    let client = Regex::new(r"^(?:INFO:\s+)?([0-9a-fA-F.:]+?)(?::\d+)?\s")
        .unwrap()
        .captures(line)
        .map(|c| c[1].to_string())
        .unwrap_or_default();
    let ts = Regex::new(r"\[([^\]]+)\]")
        .unwrap()
        .captures(line)
        .and_then(|c| parse_time(&c[1]))
        .or_else(|| parse_time(line));
    Some(Hit {
        client,
        ts,
        method: req[1].to_string(),
        path: req[2].to_string(),
    })
}

/// /patients/123?x=1 → /patients/{id}
pub fn template(path: &str) -> String {
    let path = path.split('?').next().unwrap_or(path);
    let seg = Regex::new(r"^([0-9]+|[0-9a-fA-F-]{16,}|[0-9a-fA-F]{24})$").unwrap();
    path.split('/')
        .map(|s| if seg.is_match(s) { "{id}" } else { s })
        .collect::<Vec<_>>()
        .join("/")
}

fn is_noise(p: &str) -> bool {
    let p = p.to_lowercase();
    [
        ".js", ".css", ".png", ".jpg", ".svg", ".ico", ".woff", ".map", "/health", "/metrics",
        "/favicon", "/static/", "/assets/", "/docs", "/openapi",
    ]
    .iter()
    .any(|x| p.contains(x))
}

pub struct Learned {
    pub sessions: usize,
    pub requests: usize,
    pub skipped_writes: usize,
    pub toml: String,
    pub top: Vec<(f64, Vec<String>)>,
}

pub fn learn(files: &[std::path::PathBuf], id_max: u32) -> Result<Learned> {
    let mut hits = vec![];
    for f in files {
        let text =
            std::fs::read_to_string(f).with_context(|| format!("reading {}", f.display()))?;
        hits.extend(text.lines().filter_map(parse_line));
    }
    let requests = hits.len();
    // sessions: per client, split when the gap exceeds 30 minutes (or every 30 lines without times)
    let mut by_client: BTreeMap<String, Vec<Hit>> = BTreeMap::new();
    for h in hits.into_iter().filter(|h| !is_noise(&h.path)) {
        by_client.entry(h.client.clone()).or_default().push(h);
    }
    let mut sessions: Vec<Vec<Hit>> = vec![];
    for (_, mut list) in by_client {
        list.sort_by_key(|h| h.ts.unwrap_or(0));
        let mut cur: Vec<Hit> = vec![];
        for h in list {
            let gap = match (cur.last().and_then(|x| x.ts), h.ts) {
                (Some(a), Some(b)) => b - a > 1800,
                _ => cur.len() >= 30,
            };
            if gap && !cur.is_empty() {
                sessions.push(std::mem::take(&mut cur));
            }
            cur.push(h);
        }
        if !cur.is_empty() {
            sessions.push(cur);
        }
    }
    // Markov chain over "METHOD /template", with think times
    let mut trans: HashMap<String, HashMap<String, f64>> = HashMap::new();
    let mut think: Vec<i64> = vec![];
    let mut skipped_writes = 0;
    for s in &sessions {
        let mut prev = "START".to_string();
        let mut prev_ts: Option<i64> = None;
        for h in s {
            if h.method != "GET" {
                skipped_writes += 1; // bodies are not in access logs: writes cannot be replayed
                continue;
            }
            let node = format!("GET {}", template(&h.path));
            *trans
                .entry(prev.clone())
                .or_default()
                .entry(node.clone())
                .or_default() += 1.0;
            if let (Some(a), Some(b)) = (prev_ts, h.ts) {
                if b - a <= 600 {
                    think.push(b - a);
                }
            }
            prev = node;
            prev_ts = h.ts;
        }
        *trans
            .entry(prev)
            .or_default()
            .entry("END".into())
            .or_default() += 1.0;
    }
    think.sort();
    let think_ms = think
        .get(think.len() / 2)
        .map(|s| (*s as u64) * 1000)
        .unwrap_or(1000)
        .clamp(200, 30_000);
    // beam search for the most probable journeys START → … → END (max 8 pages)
    let prob = |from: &str, to: &str| -> f64 {
        let row = match trans.get(from) {
            Some(r) => r,
            None => return 0.0,
        };
        let total: f64 = row.values().sum();
        row.get(to).copied().unwrap_or(0.0) / total.max(1.0)
    };
    let mut beams: Vec<(f64, Vec<String>)> = vec![(1.0, vec!["START".into()])];
    let mut done: Vec<(f64, Vec<String>)> = vec![];
    for _ in 0..9 {
        let mut next = vec![];
        for (p, path) in &beams {
            let last = path.last().unwrap();
            for (to, _) in trans.get(last).into_iter().flatten() {
                let np = p * prob(last, to);
                if np < 0.002 || (path.contains(to) && to != "END") {
                    continue;
                }
                let mut nw = path.clone();
                nw.push(to.clone());
                if to == "END" {
                    done.push((np, nw))
                } else {
                    next.push((np, nw))
                }
            }
        }
        next.sort_by(|a, b| b.0.total_cmp(&a.0));
        next.truncate(40);
        beams = next;
    }
    done.sort_by(|a, b| b.0.total_cmp(&a.0));
    let top: Vec<(f64, Vec<String>)> = done
        .into_iter()
        .filter(|(_, p)| p.len() > 2)
        .take(6)
        .map(|(p, path)| (p, path[1..path.len() - 1].to_vec()))
        .collect();
    let mut toml = String::from("# Learned from access logs by `prodview learn-flows` (Markov chain of page sequences).\n# Weights are each journey's share of real sessions; think time is the median gap.\n");
    for (i, (p, pages)) in top.iter().enumerate() {
        toml += &format!(
            "\n[[scenario]]\nname = \"Flow {}: {}\"\nweight = {:.3}\nthink_ms = {think_ms}\n",
            i + 1,
            pages
                .iter()
                .map(|x| x.trim_start_matches("GET "))
                .collect::<Vec<_>>()
                .join(" > ")
                .replace('"', "'"),
            p.max(0.001)
        );
        for pg in pages {
            // {id} → {{id:RESOURCE}}: resolved at run time from what the user just saw
            let raw = pg.trim_start_matches("GET ");
            let mut parts: Vec<String> = raw.split('/').map(String::from).collect();
            for i in 0..parts.len() {
                if parts[i] == "{id}" {
                    let res = if i > 0 {
                        parts[i - 1].clone()
                    } else {
                        "item".into()
                    };
                    parts[i] = format!("{{{{id:{res}:{id_max}}}}}");
                }
            }
            let path = parts.join("/");
            toml += &format!(
                "\n  [[scenario.step]]\n  name = \"{}\"\n  path = \"{}\"\n",
                pg.trim_start_matches("GET "),
                path
            );
        }
    }
    Ok(Learned {
        sessions: sessions.len(),
        requests,
        skipped_writes,
        toml,
        top,
    })
}
