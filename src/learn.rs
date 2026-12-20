//! Learns the *shape* of a real database (statistics only) so fake data looks like it.
//!
//! Read: per column null rate; category frequencies (values shared by ≥ K rows only);
//! numeric deciles; date ages (deciles, days) and hour-of-day mix; boolean true rate;
//! children-per-parent percentiles for every foreign key; and, for the strongest pair
//! of category columns per table, which values occur together (≥ K rows).
//! Never read: identity, contact or free-text columns (names, emails, phones,
//! addresses, passwords, tokens, notes, messages, reasons…) or ids. Nothing leaves the
//! machine; the profile is written to .prodview/profile.json.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// Minimum rows sharing a value before it may appear in the profile.
pub const K: i64 = 5;

/// Privacy filter: excludes identity, contact, credential, medical and free-text columns.
/// Short tokens (`ip`, `pan`, `lat`, `lon`, `lng`, `dob`, `ssn`, `cvv`, `otp`, `pin`, `key`)
/// match whole underscore/camelCase tokens so `subscription_tier` and `platform` stay learnable.
pub fn is_sensitive(col: &str) -> bool {
    let c = col.to_lowercase();
    if c == "id" || c.ends_with("_id") || (c.ends_with("id") && c.len() <= 4) {
        return true;
    }
    let substrings = [
        "email",
        "phone",
        "mobile",
        "name",
        "address",
        "street",
        "city",
        "zip",
        "pincode",
        "postal",
        "password",
        "passwd",
        "hash",
        "token",
        "secret",
        "aadhaar",
        "passport",
        "license",
        "licence",
        "birth",
        "note",
        "description",
        "content",
        "body",
        "message",
        "reason",
        "comment",
        "summary",
        "bio",
        "text",
        "detail",
        "url",
        "photo",
        "image",
        "avatar",
        "salt",
        "signature",
        "account",
        "iban",
        "card",
        "external",
        "reg_number",
        "qualification",
        "triage",
        "diagnosis",
        "symptom",
        "prescription",
        "medication",
        "allerg",
        "history",
    ];
    if substrings.iter().any(|w| c.contains(w)) {
        return true;
    }
    let exact_tokens = [
        "ip", "pan", "lat", "lng", "lon", "dob", "ssn", "cvv", "otp", "pin", "code", "key",
    ];
    let tokens: Vec<String> = col
        .split(|ch: char| ch == '_' || ch == '-' || ch.is_whitespace())
        .flat_map(|part| {
            let mut out = vec![];
            let mut cur = String::new();
            for ch in part.chars() {
                if ch.is_uppercase()
                    && !cur.is_empty()
                    && cur.chars().last().is_some_and(|p| p.is_lowercase())
                {
                    out.push(std::mem::take(&mut cur).to_lowercase());
                }
                cur.push(ch);
            }
            if !cur.is_empty() {
                out.push(cur.to_lowercase());
            }
            out
        })
        .collect();
    tokens.iter().any(|t| exact_tokens.contains(&t.as_str()))
}

/// Runs a SQL script (on stdin) in a single ephemeral `postgres:17-alpine` container,
/// passing connection URL via env so credentials do not appear on the host `ps` list.
async fn query_script(url: &str, sql: &str) -> Result<String> {
    let env_path = std::env::temp_dir().join(format!(
        "prodview-learn-{}-{}.env",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    std::fs::write(
        &env_path,
        format!("PV_DB_URL={}\n", url.replace(['\r', '\n'], "")),
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&env_path, std::fs::Permissions::from_mode(0o600));
    }
    let mut child = Command::new("docker")
        .args([
            "run",
            "--rm",
            "-i",
            "--add-host",
            "host.docker.internal:host-gateway",
            "--env-file",
        ])
        .arg(&env_path)
        .args([
            "postgres:17-alpine",
            "sh",
            "-c",
            "psql \"$PV_DB_URL\" -At -v ON_ERROR_STOP=1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("docker is required to read the source database")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(sql.as_bytes()).await?;
    }
    let out = child.wait_with_output().await?;
    let _ = std::fs::remove_file(&env_path);
    if !out.status.success() {
        bail!(
            "{}",
            String::from_utf8_lossy(&out.stderr)
                .lines()
                .find(|l| l.contains("ERROR") || l.contains("FATAL"))
                .unwrap_or("query failed")
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

async fn query(url: &str, sql: &str) -> Result<String> {
    query_script(url, sql).await
}

/// SQLAlchemy-style URL → plain libpq URL reachable from a container.
pub fn normalize(url: &str) -> String {
    let u = url.trim().trim_matches(|c| c == '"' || c == '\'');
    let u = regex::Regex::new(r"^postgres(ql)?(\+[a-z0-9]+)?://")
        .unwrap()
        .replace(u, "postgresql://")
        .to_string();
    u.replace("@127.0.0.1", "@host.docker.internal")
        .replace("@localhost", "@host.docker.internal")
}

pub async fn learn(url: &str) -> Result<(Value, Vec<String>)> {
    let url = normalize(url);
    let mut excluded = vec![];
    // Batch metadata lookup into a single container invocation.
    let meta = query(
        &url,
        "SELECT json_build_object(\
           'cols', (SELECT coalesce(json_agg(json_build_object('t', c.table_name, 'c', c.column_name, 'type', c.data_type)), '[]') \
                    FROM information_schema.columns c JOIN information_schema.tables t ON t.table_name = c.table_name AND t.table_schema = c.table_schema \
                    WHERE c.table_schema = 'public' AND t.table_type = 'BASE TABLE'), \
           'fks', (SELECT coalesce(json_agg(json_build_object('t', tc.relname, 'c', a.attname, 'rt', rc.relname)), '[]') \
                   FROM pg_constraint k JOIN pg_class tc ON tc.oid = k.conrelid JOIN pg_class rc ON rc.oid = k.confrelid \
                   JOIN pg_namespace n ON n.oid = tc.relnamespace \
                   JOIN pg_attribute a ON a.attrelid = tc.oid AND a.attnum = k.conkey[1] WHERE k.contype = 'f' AND n.nspname = 'public')\
         );",
    )
    .await?;
    let meta: Value = serde_json::from_str(&meta)?;
    let cols = &meta["cols"];
    let fks = &meta["fks"];
    let mut tables: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for c in cols.as_array().into_iter().flatten() {
        tables
            .entry(c["t"].as_str().unwrap_or("").into())
            .or_default()
            .push((
                c["c"].as_str().unwrap_or("").into(),
                c["type"].as_str().unwrap_or("").into(),
            ));
    }
    let q = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let mut profile = json!({"k": K, "tables": {}});

    // One SQL script for row counts across all tables.
    let count_sql = if tables.is_empty() {
        String::new()
    } else {
        format!(
            "SELECT json_object_agg(t, n) FROM ({}) x;",
            tables
                .keys()
                .map(|t| format!("SELECT {} AS t, count(*) AS n FROM {}", lit(t), q(t)))
                .collect::<Vec<_>>()
                .join(" UNION ALL ")
        )
    };
    let counts: Value = if count_sql.is_empty() {
        json!({})
    } else {
        serde_json::from_str(&query(&url, &count_sql).await?).unwrap_or(json!({}))
    };

    for (t, columns) in &tables {
        let rows = counts[t].as_i64().unwrap_or(0);
        let mut tp = json!({"rows": rows, "columns": {}});
        if rows < K {
            profile["tables"][t] = tp;
            continue;
        }
        // Build one batched SELECT per table covering all non-sensitive columns.
        let mut col_exprs: Vec<String> = vec![];
        let mut categorical = vec![];
        let mut meta_cols: Vec<(String, String)> = vec![];
        for (c, ty) in columns {
            if is_sensitive(c) {
                excluded.push(format!("{t}.{c}"));
                continue;
            }
            let qc = q(c);
            let expr = match ty.as_str() {
                "character varying" | "text" | "character" | "USER-DEFINED" => {
                    categorical.push(c.clone());
                    format!(
                        "json_build_object('null', (SELECT round(avg(({qc} IS NULL)::int)::numeric, 4) FROM {qt}), \
                         'distinct', (SELECT count(DISTINCT {qc}) FROM {qt}), \
                         'freq', (SELECT coalesce(json_object_agg(v, n), '{{}}') FROM (SELECT {qc}::text v, count(*) n FROM {qt} WHERE {qc} IS NOT NULL GROUP BY 1 HAVING count(*) >= {K}) x))",
                        qt = q(t)
                    )
                }
                "smallint" | "integer" | "bigint" | "numeric" | "real" | "double precision" => format!(
                    "json_build_object('null', (SELECT round(avg(({qc} IS NULL)::int)::numeric, 4) FROM {qt}), \
                     'deciles', (SELECT to_json(percentile_cont(ARRAY[0,0.1,0.2,0.3,0.4,0.5,0.6,0.7,0.8,0.9,1]) WITHIN GROUP (ORDER BY {qc}::float8)) FROM {qt} HAVING count({qc}) >= {K}))",
                    qt = q(t)
                ),
                "boolean" => format!(
                    "json_build_object('null', (SELECT round(avg(({qc} IS NULL)::int)::numeric, 4) FROM {qt}), \
                     'true', (SELECT round(avg({qc}::int)::numeric, 4) FROM {qt}))",
                    qt = q(t)
                ),
                "date" | "timestamp with time zone" | "timestamp without time zone" => {
                    let hours = if ty != "date" {
                        format!(", 'hours', (SELECT coalesce(json_object_agg(h, n), '{{}}') FROM (SELECT extract(hour FROM {qc})::int h, count(*) n FROM {qt} WHERE {qc} IS NOT NULL GROUP BY 1 HAVING count(*) >= {K}) x)", qt = q(t))
                    } else {
                        String::new()
                    };
                    format!(
                        "json_build_object('null', (SELECT round(avg(({qc} IS NULL)::int)::numeric, 4) FROM {qt}), \
                         'age_days', (SELECT to_json(percentile_cont(ARRAY[0,0.1,0.2,0.3,0.4,0.5,0.6,0.7,0.8,0.9,1]) WITHIN GROUP (ORDER BY extract(epoch FROM (now() - {qc}::timestamptz)) / 86400)) FROM {qt} HAVING count({qc}) >= {K}){hours})",
                        qt = q(t)
                    )
                }
                _ => continue,
            };
            col_exprs.push(format!("{}, {}", lit(c), expr));
            meta_cols.push((c.clone(), ty.clone()));
        }
        let mut usable_cat = vec![];
        if !col_exprs.is_empty() {
            let sql = format!("SELECT json_build_object({});", col_exprs.join(", "));
            if let Ok(raw) = query(&url, &sql).await {
                if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) {
                    for (c, _) in &meta_cols {
                        if let Some(mut cp) = map.get(c).cloned() {
                            if let Some(distinct) = cp.get("distinct").and_then(|v| v.as_i64()) {
                                if distinct == 0 || distinct > 30 {
                                    excluded.push(format!(
                                        "{t}.{c} (too many distinct values to be a category)"
                                    ));
                                    continue;
                                }
                                if let Some(obj) = cp.as_object_mut() {
                                    obj.remove("distinct");
                                }
                                usable_cat.push(c.clone());
                            }
                            tp["columns"][c] = cp;
                        }
                    }
                }
            }
        }
        // Joint distribution for strongest pair of usable categorical columns (single batched query).
        if usable_cat.len() >= 2 {
            let mut pairs_sql = vec![];
            let mut pair_names = vec![];
            for i in 0..usable_cat.len() {
                for j in i + 1..usable_cat.len() {
                    let (a, b) = (&usable_cat[i], &usable_cat[j]);
                    pair_names.push((a.clone(), b.clone()));
                    pairs_sql.push(format!(
                        "(SELECT coalesce(json_agg(json_build_array(a, b, n)), '[]') FROM (SELECT {}::text a, {}::text b, count(*) n FROM {} WHERE {} IS NOT NULL AND {} IS NOT NULL GROUP BY 1, 2 HAVING count(*) >= {K}) x)",
                        q(a), q(b), q(t), q(a), q(b)
                    ));
                }
            }
            if !pairs_sql.is_empty() {
                let sql = format!("SELECT json_build_array({});", pairs_sql.join(", "));
                if let Ok(raw) = query(&url, &sql).await {
                    if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&raw) {
                        let mut best: Option<(String, String, Value, usize)> = None;
                        for ((a, b), v) in pair_names.into_iter().zip(arr) {
                            let n = v.as_array().map(|x| x.len()).unwrap_or(0);
                            if n >= 2 && best.as_ref().is_none_or(|x| n > x.3) {
                                best = Some((a, b, v, n));
                            }
                        }
                        if let Some((a, b, v, _)) = best {
                            tp["joint"] = json!({"a": a, "b": b, "pairs": v});
                        }
                    }
                }
            }
        }
        profile["tables"][t] = tp;
    }
    // Children per parent for every foreign key (single batched query).
    let mut fanout = json!({});
    let fk_list: Vec<(String, String)> = fks
        .as_array()
        .into_iter()
        .flatten()
        .map(|f| {
            (
                f["t"].as_str().unwrap_or("").to_string(),
                f["c"].as_str().unwrap_or("").to_string(),
            )
        })
        .filter(|(t, c)| !t.is_empty() && !c.is_empty())
        .collect();
    if !fk_list.is_empty() {
        let sql = format!(
            "SELECT json_build_object({});",
            fk_list
                .iter()
                .map(|(t, c)| format!(
                    "{}, (SELECT to_json(percentile_cont(ARRAY[0.5,0.9,0.99]) WITHIN GROUP (ORDER BY n)) FROM (SELECT count(*) n FROM {} WHERE {} IS NOT NULL GROUP BY {}) x)",
                    lit(&format!("{t}.{c}")), q(t), q(c), q(c)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        );
        if let Ok(raw) = query(&url, &sql).await {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                fanout = v;
            }
        }
    }
    profile["fanout"] = fanout;
    Ok((profile, excluded))
}
