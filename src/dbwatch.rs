//! Live view inside the datastores. Every 3 s it reads Postgres's own statistics
//! (pg_stat_database, pg_stat_activity, pg_stat_statements, pg_stat_user_tables)
//! and Redis INFO, turns counters into rates, and publishes them to the dashboard.

use crate::hub::Hub;
use crate::plan;
use crate::project::Project;
use crate::runtime::{mongo_eval, mysql_value, psql_value, redis_info, Names};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};

const PG_QUERY: &str = r#"
SELECT json_build_object(
  'db', (SELECT row_to_json(d) FROM (
      SELECT xact_commit + xact_rollback AS xacts, blks_hit, blks_read, tup_returned, tup_fetched,
             tup_inserted, tup_updated, tup_deleted, deadlocks, pg_database_size(current_database()) AS size
      FROM pg_stat_database WHERE datname = current_database()) d),
  'conns', (SELECT coalesce(json_object_agg(st, c), '{}') FROM (
      SELECT coalesce(state, 'background') st, count(*) c FROM pg_stat_activity
      WHERE datname = current_database() AND pid <> pg_backend_pid() GROUP BY 1) a),
  'max_conns', current_setting('max_connections')::int,
  'calls', (SELECT coalesce(sum(calls), 0) FROM pg_stat_statements WHERE dbid = (SELECT oid FROM pg_database WHERE datname = current_database())),
  'top', (SELECT coalesce(json_agg(q), '[]') FROM (
      SELECT left(regexp_replace(query, '\s+', ' ', 'g'), 220) AS query, calls, round(mean_exec_time::numeric, 2) AS mean_ms,
             round(total_exec_time::numeric, 1) AS total_ms, rows
      FROM pg_stat_statements
      WHERE dbid = (SELECT oid FROM pg_database WHERE datname = current_database())
        AND query NOT ILIKE '%pg_stat%' AND query NOT ILIKE 'SET %' AND query NOT ILIKE 'BEGIN%' AND query NOT ILIKE 'COMMIT%'
      ORDER BY total_exec_time DESC LIMIT 10) q),
  'tables', (SELECT coalesce(json_agg(t), '[]') FROM (
      SELECT relname AS name, n_live_tup AS rows, seq_scan, coalesce(idx_scan, 0) AS idx_scan,
             n_tup_ins AS inserts, n_tup_upd AS updates, pg_total_relation_size(relid) AS bytes
      FROM pg_stat_user_tables ORDER BY n_live_tup DESC, relname LIMIT 15) t)
)"#;

fn n(v: &Value, k: &str) -> f64 {
    v[k].as_f64().unwrap_or(0.0)
}

pub fn start(p: &Project, hub: Hub) {
    let names = Names {
        project: crate::runtime::slug(&p.name),
    };
    let dbs: Vec<(String, String, String, String, String)> = p
        .databases
        .iter()
        .enumerate()
        .map(|(i, d)| {
            (
                d.name.clone(),
                names.db(&d.name),
                d.name.clone(),
                plan::db_port_for(&d.engine, i).to_string(),
                d.engine.clone(),
            )
        })
        .collect();
    let caches: Vec<(String, String, String)> = p
        .caches
        .iter()
        .enumerate()
        .map(|(i, c)| {
            (
                c.name.clone(),
                names.cache(&c.name),
                plan::cache_port(i).to_string(),
            )
        })
        .collect();
    tokio::spawn(async move {
        let mut prev: HashMap<String, (Instant, Value)> = HashMap::new();
        loop {
            let mut out = json!({"postgres": {}, "mysql": {}, "mongodb": {}, "redis": {}});
            for (name, container, db, port, engine) in &dbs {
                if engine.contains("mongo") {
                    let js = "JSON.stringify({stats: db.stats(), srv: db.serverStatus({repl:0,metrics:0}).connections || {}, ops: db.serverStatus({repl:0,metrics:0}).opcounters || {}})";
                    if let Ok(raw) = mongo_eval(container, db, port, js).await {
                        if let Ok(cur) =
                            serde_json::from_str::<Value>(raw.lines().last().unwrap_or("{}"))
                        {
                            let ops = n(&cur["ops"], "query")
                                + n(&cur["ops"], "insert")
                                + n(&cur["ops"], "update")
                                + n(&cur["ops"], "delete");
                            let now = Instant::now();
                            let qps = prev
                                .get(&format!("m:{name}"))
                                .map(|(t0, old)| {
                                    ((ops - old.as_f64().unwrap_or(0.0))
                                        / now.duration_since(*t0).as_secs_f64().max(0.5))
                                    .max(0.0)
                                })
                                .unwrap_or(0.0);
                            prev.insert(format!("m:{name}"), (now, json!(ops)));
                            let conns = n(&cur["srv"], "current");
                            out["mongodb"][name] = json!({
                                "qps": qps, "connections": conns, "collections": cur["stats"]["collections"],
                                "objects": cur["stats"]["objects"], "size_bytes": cur["stats"]["storageSize"],
                            });
                            hub.update(
                                &format!("mongo:{name}"),
                                "running",
                                None,
                                json!({"qps": qps, "connections": conns}),
                            );
                        }
                    }
                    continue;
                }
                if engine.contains("mysql") {
                    let q_stat = "SHOW GLOBAL STATUS WHERE Variable_name IN ('Questions','Com_commit','Com_rollback','Threads_connected','Threads_running','Innodb_buffer_pool_read_requests','Innodb_buffer_pool_reads')";
                    let Ok(status_raw) = mysql_value(container, db, port, q_stat).await else {
                        continue;
                    };
                    let mut st: HashMap<String, f64> = HashMap::new();
                    for line in status_raw.lines() {
                        if let Some((k, v)) = line.split_once('\t') {
                            st.insert(k.to_string(), v.trim().parse().unwrap_or(0.0));
                        }
                    }
                    let tbl_sql = format!("SELECT table_name, table_rows, data_length + index_length FROM information_schema.tables WHERE table_schema = '{}' ORDER BY table_rows DESC LIMIT 15", db.replace('\'', "''"));
                    let mut tables = vec![];
                    if let Ok(traw) = mysql_value(container, db, port, &tbl_sql).await {
                        for line in traw.lines() {
                            let parts: Vec<&str> = line.split('\t').collect();
                            if parts.len() >= 3 {
                                tables.push(json!({"name": parts[0], "rows": parts[1].parse::<u64>().unwrap_or(0), "bytes": parts[2].parse::<u64>().unwrap_or(0)}));
                            }
                        }
                    }
                    let q_total = *st.get("Questions").unwrap_or(&0.0);
                    let x_total = st.get("Com_commit").unwrap_or(&0.0)
                        + st.get("Com_rollback").unwrap_or(&0.0);
                    let now = Instant::now();
                    let (qps, tps) = prev
                        .get(&format!("my:{name}"))
                        .map(|(t0, old)| {
                            let dt = now.duration_since(*t0).as_secs_f64().max(0.5);
                            (
                                ((q_total - n(old, "q")) / dt).max(0.0),
                                ((x_total - n(old, "x")) / dt).max(0.0),
                            )
                        })
                        .unwrap_or((0.0, 0.0));
                    prev.insert(
                        format!("my:{name}"),
                        (now, json!({"q": q_total, "x": x_total})),
                    );
                    let reqs = *st.get("Innodb_buffer_pool_read_requests").unwrap_or(&0.0);
                    let reads = *st.get("Innodb_buffer_pool_reads").unwrap_or(&0.0);
                    let hit = if reqs > 0.0 {
                        100.0 * (reqs - reads).max(0.0) / reqs
                    } else {
                        100.0
                    };
                    let conns = *st.get("Threads_connected").unwrap_or(&0.0);
                    let active = *st.get("Threads_running").unwrap_or(&0.0);
                    out["mysql"][name] = json!({
                        "rates": {"qps": qps, "tps": tps},
                        "cache_hit": hit,
                        "connections": {"active": active},
                        "total_connections": conns,
                        "tables": tables,
                    });
                    hub.update(
                        &format!("rds:{name}"),
                        "running",
                        None,
                        json!({"qps": qps, "connections": conns}),
                    );
                    continue;
                }
                let Ok(text) = psql_value(container, db, port, PG_QUERY).await else {
                    continue;
                };
                let Ok(cur) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                let now = Instant::now();
                let d = &cur["db"];
                let mut rates =
                    json!({"qps": 0.0, "tps": 0.0, "rows_read_s": 0.0, "rows_written_s": 0.0});
                if let Some((t0, old)) = prev.get(name) {
                    let dt = now.duration_since(*t0).as_secs_f64().max(0.5);
                    let od = &old["db"];
                    rates = json!({
                        "qps": ((n(&cur, "calls") - n(old, "calls")) / dt).max(0.0),
                        "tps": ((n(d, "xacts") - n(od, "xacts")) / dt).max(0.0),
                        "rows_read_s": ((n(d, "tup_returned") + n(d, "tup_fetched") - n(od, "tup_returned") - n(od, "tup_fetched")) / dt).max(0.0),
                        "rows_written_s": ((n(d, "tup_inserted") + n(d, "tup_updated") + n(d, "tup_deleted")
                            - n(od, "tup_inserted") - n(od, "tup_updated") - n(od, "tup_deleted")) / dt).max(0.0),
                    });
                }
                let (hit, read) = (n(d, "blks_hit"), n(d, "blks_read"));
                let conns = &cur["conns"];
                let total_conns: f64 = conns
                    .as_object()
                    .map(|m| m.values().filter_map(|v| v.as_f64()).sum())
                    .unwrap_or(0.0);
                out["postgres"][name] = json!({
                    "rates": rates,
                    "cache_hit": if hit + read > 0.0 { 100.0 * hit / (hit + read) } else { 100.0 },
                    "connections": conns, "total_connections": total_conns, "max_connections": cur["max_conns"],
                    "size_bytes": d["size"], "deadlocks": d["deadlocks"],
                    "top": cur["top"], "tables": cur["tables"],
                });
                hub.update(
                    &format!("rds:{name}"),
                    "running",
                    None,
                    json!({"qps": rates["qps"], "connections": total_conns}),
                );
                prev.insert(name.clone(), (now, cur));
            }
            for (name, container, port) in &caches {
                let Ok(info) = redis_info(container, port).await else {
                    continue;
                };
                let field = |k: &str| {
                    info.lines()
                        .find_map(|l| l.strip_prefix(&format!("{k}:")))
                        .map(|v| v.trim().to_string())
                        .unwrap_or_default()
                };
                let num = |k: &str| field(k).parse::<f64>().unwrap_or(0.0);
                let (hits, misses) = (num("keyspace_hits"), num("keyspace_misses"));
                let keys: u64 = info
                    .lines()
                    .filter(|l| l.starts_with("db"))
                    .filter_map(|l| {
                        l.split("keys=")
                            .nth(1)?
                            .split(',')
                            .next()?
                            .parse::<u64>()
                            .ok()
                    })
                    .sum();
                out["redis"][name] = json!({
                    "ops_per_sec": num("instantaneous_ops_per_sec"),
                    "hit_rate": if hits + misses > 0.0 { 100.0 * hits / (hits + misses) } else { 0.0 },
                    "hits": hits, "misses": misses, "keys": keys,
                    "memory": field("used_memory_human"), "clients": num("connected_clients"),
                    "commands": num("total_commands_processed"),
                });
                hub.update(
                    &format!("cache:{name}"),
                    "running",
                    None,
                    json!({"ops": num("instantaneous_ops_per_sec"), "keys": keys}),
                );
            }
            hub.set_db(out);
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    });
}
