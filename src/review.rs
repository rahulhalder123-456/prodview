//! Architecture review: rule checks over the plan, the profile and live behaviour,
//! the way a senior reviewer reads a design. Each finding names its severity, what
//! it costs or risks, and the fix. Recomputed with live traffic.

use crate::hub::Hub;
use crate::project::Project;
use crate::sizing::{db_hour, region_factors, sizing};
use serde_json::{json, Value};

const HOURS: f64 = 730.0;

fn f(
    sev: &str,
    area: &str,
    title: String,
    detail: String,
    fix: String,
    monthly_saving: f64,
) -> Value {
    json!({"severity": sev, "area": area, "title": title, "detail": detail, "fix": fix,
           "monthly_saving": (monthly_saving * 100.0).round() / 100.0})
}

/// Countries mapped to the AWS regions that keep data inside them.
fn residency_regions(country: &str) -> &'static [&'static str] {
    match country.to_uppercase().as_str() {
        "IN" => &["ap-south-1", "ap-south-2"],
        "EU" => &[
            "eu-west-1",
            "eu-west-2",
            "eu-west-3",
            "eu-central-1",
            "eu-central-2",
            "eu-north-1",
            "eu-south-1",
            "eu-south-2",
        ],
        "US" => &["us-east-1", "us-east-2", "us-west-1", "us-west-2"],
        "SG" => &["ap-southeast-1"],
        "AU" => &["ap-southeast-2", "ap-southeast-4"],
        "JP" => &["ap-northeast-1", "ap-northeast-3"],
        "GB" | "UK" => &["eu-west-2"],
        _ => &[],
    }
}

const SECRET_HINTS: &[&str] = &[
    "SECRET",
    "PASSWORD",
    "TOKEN",
    "API_KEY",
    "PRIVATE",
    "_KEY",
    "CREDENTIAL",
    "DATABASE_URL",
];

pub fn review(p: &Project, hub: &Hub) -> Value {
    let z = sizing(&p.profile);
    let rf = region_factors(&p.region);
    let snap = hub.snapshot();
    let stats = &snap["stats"];
    let rps: f64 = stats
        .as_object()
        .map(|m| m.values().filter_map(|s| s["rps"].as_f64()).sum())
        .unwrap_or(0.0);
    let mut out: Vec<Value> = vec![];

    // --- compliance ---
    if let Some(cc) = &p.data_residency {
        let ok = residency_regions(cc);
        if ok.is_empty() {
            out.push(f(
                "info",
                "compliance",
                format!("Unknown residency code {cc}"),
                "prodview knows IN, EU, US, SG, AU, JP, GB.".into(),
                "Use one of the known codes.".into(),
                0.0,
            ));
        } else if !ok.contains(&p.region.as_str()) {
            out.push(f(
                "high",
                "compliance",
                format!("Data leaves {cc}: region is {}", p.region),
                format!("data_residency = \"{cc}\" requires {}.", ok.join(" or ")),
                format!("Set region = \"{}\".", ok[0]),
                0.0,
            ));
        } else {
            out.push(f(
                "pass",
                "compliance",
                format!("Data stays in {cc} ({})", p.region),
                "Region matches data_residency.".into(),
                String::new(),
                0.0,
            ));
        }
    } else if !p.databases.is_empty() {
        out.push(f(
            "low",
            "compliance",
            "No data residency declared".into(),
            "Personal or health data usually has to stay in a country (India: DPDP Act).".into(),
            "Add data_residency = \"IN\" (or your country) to prodview.toml.".into(),
            0.0,
        ));
    }

    // --- availability ---
    for s in &p.services {
        if s.replicas < 2 {
            let sev = if s.replicas_explicit || p.profile == "ha" {
                "high"
            } else {
                "medium"
            };
            out.push(f(
                sev,
                "availability",
                format!("{} runs a single task", s.name),
                "One task in one zone: a deploy, crash or zone outage takes the service down."
                    .into(),
                "Set replicas = 2 in prodview.toml so one task runs in each zone.".into(),
                0.0,
            ));
        }
    }
    for d in &p.databases {
        if !z.db_multi_az {
            out.push(f("medium", "availability", format!("Database {} is single-AZ", d.name),
                format!("A zone failure means restoring from backup: roughly 5–15 min down, up to 5 min of writes lost (point-in-time restore). Fine for the {} profile until you sign uptime SLAs.", z.profile),
                format!("Switch to Multi-AZ when you need automatic failover (+${:.0}/month).", db_hour(z.db_class) * HOURS * rf.db), 0.0));
        } else {
            out.push(f(
                "pass",
                "availability",
                format!("Database {} fails over across zones", d.name),
                "Multi-AZ standby in the second zone.".into(),
                String::new(),
                0.0,
            ));
        }
        out.push(f(
            "pass",
            "resilience",
            format!(
                "Backups: {} days with point-in-time restore, encrypted at rest",
                z.db_backup_days
            ),
            format!("{} {}.", d.name, z.db_class),
            String::new(),
            0.0,
        ));
    }
    if z.nat == "instance" {
        out.push(f("low", "availability", "NAT instance is a single point for outbound calls".into(),
            "If it stops, tasks cannot reach external APIs (SMTP, partner APIs); inbound traffic and S3 are unaffected.".into(),
            "Acceptable at this size. Use a NAT gateway when outbound calls become critical.".into(), 0.0));
    } else if z.nat_count < 2 {
        out.push(f(
            "low",
            "availability",
            "One NAT gateway serves both zones".into(),
            "If its zone fails, tasks in the other zone lose outbound internet.".into(),
            "Add a NAT gateway per zone for full zone independence.".into(),
            0.0,
        ));
    }

    // --- cost / right-sizing ---
    if !p.databases.is_empty() && z.db_class.starts_with("db.m") && rps < 50.0 {
        let saving = (db_hour(z.db_class) - db_hour("db.t4g.medium"))
            * HOURS
            * if z.db_multi_az { 2.0 } else { 1.0 }
            * rf.db;
        out.push(f(
            "medium",
            "cost",
            format!("Database oversized for {rps:.1} req/s"),
            format!(
                "{} is sized for sustained load; observed traffic barely touches it.",
                z.db_class
            ),
            "Use db.t4g.medium (burstable ARM) until CPU stays above 60%.".into(),
            saving,
        ));
    }
    if !p.caches.is_empty() && z.cache_class.starts_with("cache.m") && rps < 50.0 {
        let saving = (crate::sizing::cache_hour(z.cache_class) * z.cache_nodes as f64
            - crate::sizing::cache_hour("cache.t4g.micro"))
            * HOURS
            * rf.cache;
        out.push(f(
            "medium",
            "cost",
            "Cache cluster larger than the traffic".into(),
            format!("{} × {} for {rps:.1} req/s.", z.cache_nodes, z.cache_class),
            "Use one cache.t4g.micro, or drop Redis if the app only uses it optionally.".into(),
            saving,
        ));
    }
    if z.nat == "gateway" {
        let gw = z.nat_count as f64 * 0.045 * HOURS * rf.nat;
        out.push(f("low", "cost", format!("NAT gateway costs ${gw:.0}/month before any traffic"),
            "Most outbound bytes are usually S3, which the gateway endpoint already carries for free.".into(),
            "For light outbound traffic a t4g.nano NAT instance costs ~$3.".into(), gw - 3.1));
    }
    if !z.arm {
        out.push(f(
            "low",
            "cost",
            "Tasks run on x86".into(),
            "Graviton (ARM) Fargate is ~20% cheaper for the same size.".into(),
            "Build multi-arch images and set the runtime platform to ARM64.".into(),
            0.0,
        ));
    }

    // --- security ---
    out.push(f(
        "medium",
        "security",
        "No WAF on the public load balancer".into(),
        "Login, OTP and upload endpoints are exposed to credential stuffing and bot traffic."
            .into(),
        "Attach AWS WAF with the managed common + rate-based rules (~$10/month).".into(),
        0.0,
    ));
    for s in &p.services {
        if let Some(file) = &s.env_file {
            let env = crate::runtime::read_env_file(&s.path.join(file));
            let secret_keys: Vec<&String> = env
                .keys()
                .filter(|k| SECRET_HINTS.iter().any(|h| k.to_uppercase().contains(h)))
                .collect();
            if !secret_keys.is_empty() {
                out.push(f("medium", "security", format!("{}: {} secrets come from {}", s.name, secret_keys.len(), file),
                    format!("Keys: {}. Plain env files end up in task definitions and images.", secret_keys.iter().take(8).map(|k| k.as_str()).collect::<Vec<_>>().join(", ")),
                    "Store them in Secrets Manager and reference them from the task definition ($0.40 each/month).".into(), 0.0));
            }
        }
    }
    out.push(f(
        "pass",
        "security",
        "Tasks run in private subnets; only the load balancer is public".into(),
        "Compute security group accepts traffic from the balancer only.".into(),
        String::new(),
        0.0,
    ));

    // --- live behaviour (uses the rolling 60s window so recovered chaos drills clear) ---
    let recent = hub.recent_stats(crate::hub::now_ms());
    if let Some(m) = stats.as_object() {
        for (name, st) in m {
            let cum_total = st["total"].as_f64().unwrap_or(0.0);
            let cum_errors = st["errors"].as_f64().unwrap_or(0.0);
            let (rec_total, rec_errors) = recent
                .get(name)
                .map(|(t, e)| (*t as f64, *e as f64))
                .unwrap_or((0.0, 0.0));
            let (total, errors, window_note) = if rec_total >= 10.0 {
                let earlier = (cum_errors - rec_errors).max(0.0);
                let note = if earlier > 0.0 {
                    format!(" ({earlier:.0} earlier in session)")
                } else {
                    String::new()
                };
                (rec_total, rec_errors, format!(" in the last 60s{note}"))
            } else {
                (cum_total, cum_errors, String::new())
            };
            let p95 = st["p95"].as_f64().unwrap_or(0.0);
            if total >= 20.0 && errors / total > 0.01 {
                out.push(f(
                    "high",
                    "live",
                    format!("{name}: {:.1}% of requests fail", 100.0 * errors / total),
                    format!("{errors:.0} 5xx/unreachable out of {total:.0}{window_note}."),
                    "Check the Logs tab for the failing route.".into(),
                    0.0,
                ));
            }
            if total >= 20.0 && p95 > 500.0 {
                out.push(f(
                    "medium",
                    "live",
                    format!("{name}: p95 latency {p95:.0} ms"),
                    "Users feel anything above ~300 ms.".into(),
                    "Find the slow route in Traffic; add an index or cache.".into(),
                    0.0,
                ));
            }
            if total >= 20.0 && errors == 0.0 && p95 <= 500.0 {
                let detail = if cum_errors > 0.0 {
                    format!("Recovered ({cum_errors:.0} earlier error(s) in session).")
                } else {
                    String::new()
                };
                out.push(f(
                    "pass",
                    "live",
                    format!(
                        "{name}: healthy under {:.1} req/s (p95 {p95:.0} ms, 0 errors)",
                        st["rps"].as_f64().unwrap_or(0.0)
                    ),
                    detail,
                    String::new(),
                    0.0,
                ));
            }
        }
    }
    for n in snap["nodes"].as_array().into_iter().flatten() {
        if n["status"] == "failed" {
            out.push(f(
                "high",
                "provisioning",
                format!("{} failed to provision", n["label"].as_str().unwrap_or("")),
                n["detail"]["error"].as_str().unwrap_or("").to_string(),
                "The same request would fail on real AWS: fix it before deploying.".into(),
                0.0,
            ));
        }
        if n["kind"] == "service" && (n["status"] == "crashed" || n["status"] == "unhealthy") {
            out.push(f(
                "high",
                "live",
                format!(
                    "{} is {}",
                    n["label"].as_str().unwrap_or(""),
                    n["status"].as_str().unwrap_or("")
                ),
                n["detail"]["crashed"].to_string(),
                "Open its logs.".into(),
                0.0,
            ));
        }
    }

    // --- database internals (live) ---
    if let Some(pg) = snap["db"]["postgres"].as_object() {
        for (name, d) in pg {
            let hit = d["cache_hit"].as_f64().unwrap_or(100.0);
            if hit < 95.0 && d["rates"]["qps"].as_f64().unwrap_or(0.0) > 1.0 {
                out.push(f(
                    "medium",
                    "database",
                    format!("{name}: buffer cache hit {hit:.1}%"),
                    "Reads are going to disk; latency rises with load.".into(),
                    "Add memory (next instance size) or index the hot queries.".into(),
                    0.0,
                ));
            }
            let (used, max) = (
                d["total_connections"].as_f64().unwrap_or(0.0),
                d["max_connections"].as_f64().unwrap_or(100.0),
            );
            if used > 0.7 * max {
                out.push(f(
                    "high",
                    "database",
                    format!("{name}: {used:.0}/{max:.0} connections in use"),
                    "New requests will fail to get a connection under more load.".into(),
                    "Add a pooler (RDS Proxy / PgBouncer) or lower per-task pool size.".into(),
                    0.0,
                ));
            }
            for t in d["tables"].as_array().into_iter().flatten() {
                let (rows, seq, idx) = (
                    t["rows"].as_f64().unwrap_or(0.0),
                    t["seq_scan"].as_f64().unwrap_or(0.0),
                    t["idx_scan"].as_f64().unwrap_or(0.0),
                );
                if rows >= 1000.0 && seq > 50.0 && seq > 5.0 * idx {
                    out.push(f("medium", "database", format!("{name}.{}: {seq:.0} full-table scans vs {idx:.0} index scans", t["name"].as_str().unwrap_or("")),
                        format!("{rows:.0} rows read end to end on each scan; cost grows with the table."),
                        "Index the columns in this table's WHERE / ORDER BY (see Database tab, top queries).".into(), 0.0));
                }
            }
            for q in d["top"].as_array().into_iter().flatten().take(3) {
                let mean = q["mean_ms"].as_f64().unwrap_or(0.0);
                if mean > 100.0 && q["calls"].as_f64().unwrap_or(0.0) > 10.0 {
                    out.push(f(
                        "medium",
                        "database",
                        format!("{name}: slow query, {mean:.0} ms average"),
                        q["query"]
                            .as_str()
                            .unwrap_or("")
                            .chars()
                            .take(140)
                            .collect(),
                        "EXPLAIN ANALYZE it; add the missing index or paginate.".into(),
                        0.0,
                    ));
                }
            }
        }
    }
    if let Some(my) = snap["db"]["mysql"].as_object() {
        for (name, d) in my {
            let hit = d["cache_hit"].as_f64().unwrap_or(100.0);
            if hit < 95.0 && d["rates"]["qps"].as_f64().unwrap_or(0.0) > 1.0 {
                out.push(f(
                    "medium",
                    "database",
                    format!("{name} (MySQL): buffer pool hit {hit:.1}%"),
                    "Reads are going to disk; latency rises with load.".into(),
                    "Increase instance memory or add indexes.".into(),
                    0.0,
                ));
            }
        }
    }
    if let Some(mg) = snap["db"]["mongodb"].as_object() {
        for (name, d) in mg {
            if d["connections"].as_f64().unwrap_or(0.0) > 100.0 {
                out.push(f(
                    "medium",
                    "database",
                    format!("{name} (MongoDB): {} active connections", d["connections"]),
                    "High connection count may pressure memory.".into(),
                    "Check driver pool sizing.".into(),
                    0.0,
                ));
            }
        }
    }
    if let Some(rd) = snap["db"]["redis"].as_object() {
        for (name, d) in rd {
            let ops = d["ops"].as_f64().unwrap_or(0.0);
            let hit = d["hit_rate"].as_f64().unwrap_or(100.0);
            if ops > 5.0 && hit < 80.0 {
                out.push(f(
                    "medium",
                    "database",
                    format!("{name} (Redis): cache hit rate {hit:.1}%"),
                    "Most lookups miss Redis and fall through to the database.".into(),
                    "Check TTLs, key naming, or whether eviction is dropping hot keys.".into(),
                    0.0,
                ));
            }
        }
    }
    // --- user journeys (live) ---
    for sc in snap["scenarios"]["list"].as_array().into_iter().flatten() {
        let (it, failed) = (
            sc["iterations"].as_f64().unwrap_or(0.0),
            sc["failed"].as_f64().unwrap_or(0.0),
        );
        if it >= 10.0 && failed / it > 0.02 {
            let worst = sc["steps"]
                .as_array()
                .and_then(|s| s.iter().find(|x| x["failed"].as_u64().unwrap_or(0) > 0))
                .cloned()
                .unwrap_or(Value::Null);
            out.push(f(
                "high",
                "journeys",
                format!(
                    "\"{}\" fails {:.0}% of the time",
                    sc["name"].as_str().unwrap_or(""),
                    100.0 * failed / it
                ),
                format!(
                    "First failing step: {} ({})",
                    worst["name"].as_str().unwrap_or("?"),
                    worst["last_error"].as_str().unwrap_or("")
                ),
                "Open that route in Logs; a user journey failing means lost signups or bookings."
                    .into(),
                0.0,
            ));
        }
    }
    // --- isolation: the simulation must not reach real systems ---
    for s in &p.services {
        let mut env = s
            .env_file
            .as_ref()
            .map(|f| crate::runtime::read_env_file(&s.path.join(f)))
            .unwrap_or_default();
        env.extend(s.env.clone());
        for (k, v) in &env {
            let ku = k.to_uppercase();
            let vl = v.trim().to_lowercase();
            if matches!(
                ku.as_str(),
                "DEBUG" | "FLASK_DEBUG" | "APP_DEBUG" | "DJANGO_DEBUG"
            ) && matches!(vl.as_str(), "true" | "1" | "yes" | "on")
            {
                out.push(f(
                    "medium",
                    "security",
                    format!("{}: {k}={v} enables debug mode", s.name),
                    "Debug mode can expose stack traces, secrets, or interactive debuggers.".into(),
                    format!("Set {k}=false in production."),
                    0.0,
                ));
            }
            if matches!(
                ku.as_str(),
                "CORS_ORIGIN" | "CORS_ORIGINS" | "ALLOWED_ORIGINS" | "ACCESS_CONTROL_ALLOW_ORIGIN"
            ) && vl == "*"
            {
                out.push(f(
                    "medium",
                    "security",
                    format!("{}: {k}=* allows any browser origin", s.name),
                    "Wildcard CORS lets arbitrary sites call your API from a user's browser."
                        .into(),
                    "Restrict CORS to your explicit production frontend domain(s).".into(),
                    0.0,
                ));
            }
            if matches!(ku.as_str(), "NODE_ENV" | "APP_ENV") && vl == "development" {
                out.push(f(
                    "low",
                    "operations",
                    format!("{}: {k}=development", s.name),
                    "Frameworks disable caching, minification, and hardened error output in dev mode.".into(),
                    format!("Set {k}=production for production deployments."),
                    0.0,
                ));
            }
        }
        let verdict = crate::safety::check(&mut env, &[]);
        if !verdict.refused.is_empty() {
            let keys: Vec<&str> = verdict.refused.iter().map(|(k, _)| k.as_str()).collect();
            out.push(f(
                "high",
                "isolation",
                format!(
                    "{}: {} datastore/mail setting(s) point outside the simulation",
                    s.name,
                    keys.len()
                ),
                format!("Refused at startup unless overridden: {}.", keys.join(", ")),
                "Blank or redirect them under [service.env] in prodview.toml.".into(),
                0.0,
            ));
        }
        if !verdict.blanked.is_empty() {
            out.push(f(
                "medium",
                "isolation",
                format!(
                    "{}: {} live credential shape(s) detected",
                    s.name,
                    verdict.blanked.len()
                ),
                format!(
                    "Automatically blanked at runtime: {}.",
                    verdict.blanked.join(", ")
                ),
                "Use test credentials or Secrets Manager references in dev environments.".into(),
                0.0,
            ));
        }
        if !verdict.warned.is_empty() {
            let keys: Vec<String> = verdict
                .warned
                .iter()
                .map(|(k, h)| format!("{k} ({h})"))
                .collect();
            out.push(f(
                "low",
                "isolation",
                format!(
                    "{}: {} external HTTP/WS/gRPC endpoint(s) referenced",
                    s.name,
                    keys.len()
                ),
                format!(
                    "Blocked when egress isolation is on (default): {}.",
                    keys.join(", ")
                ),
                "Blank them in prodview.toml if the app should treat them as disabled.".into(),
                0.0,
            ));
        }
    }

    // --- growth triggers (what to change, and when) ---
    let triggers = vec![
        json!({"when": "paying customers with an uptime SLA", "then": "Multi-AZ database (profile standard)"}),
        json!({"when": "database CPU above 60% for a week", "then": "next database size, or read replica for reports"}),
        json!({"when": "rate limits or sessions shared across many tasks", "then": "Redis with a replica"}),
        json!({"when": "sustained > 50 req/s", "then": "autoscale tasks on CPU 60%, min 2 max 6"}),
    ];

    let rank = |s: &str| match s {
        "high" => 0,
        "medium" => 1,
        "low" => 2,
        "info" => 3,
        _ => 4,
    };
    out.sort_by_key(|v| rank(v["severity"].as_str().unwrap_or("")));
    let count = |s: &str| out.iter().filter(|v| v["severity"] == s).count();
    let score =
        100i64 - 15 * count("high") as i64 - 6 * count("medium") as i64 - 2 * count("low") as i64;
    json!({
        "profile": p.profile, "region": p.region, "rps": rps,
        "score": score.max(0),
        "counts": {"high": count("high"), "medium": count("medium"), "low": count("low"), "pass": count("pass")},
        "findings": out,
        "triggers": triggers,
    })
}
