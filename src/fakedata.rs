//! Schema-aware fake data for any Postgres database. Reads the live catalog
//! (columns, types, lengths, enums, CHECK ... IN lists, foreign keys, unique keys),
//! orders tables so parents are filled before children, and inserts realistic rows
//! chosen from column names (email, phone, name, status, price, dates …).
//! Only empty tables are filled, so seed files and hand-written fixtures stay intact.

use crate::hub::Hub;
use crate::runtime::psql_value;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

const CATALOG: &str = r#"
SELECT json_build_object(
 'columns', (SELECT coalesce(json_agg(c ORDER BY c.table_name, c.ordinal_position), '[]') FROM (
   SELECT table_name, column_name, data_type, udt_name, is_nullable = 'YES' AS nullable, column_default,
          character_maximum_length AS max_len, is_identity = 'YES' AS identity, is_generated <> 'NEVER' AS generated, ordinal_position
   FROM information_schema.columns WHERE table_schema = 'public') c),
 'tables', (SELECT coalesce(json_agg(t), '[]') FROM (
   SELECT c.relname AS name, c.reltuples::bigint AS est, (SELECT count(*) FROM pg_inherits i WHERE i.inhrelid = c.oid) AS child
   FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = 'public' AND c.relkind IN ('r', 'p')) t),
 'fks', (SELECT coalesce(json_agg(f), '[]') FROM (
   SELECT tc.relname AS table_name, a.attname AS column_name, rc.relname AS ref_table, ra.attname AS ref_column
   FROM pg_constraint k
   JOIN pg_class tc ON tc.oid = k.conrelid JOIN pg_class rc ON rc.oid = k.confrelid
   JOIN pg_namespace n ON n.oid = tc.relnamespace
   JOIN LATERAL unnest(k.conkey, k.confkey) AS u(col, refcol) ON true
   JOIN pg_attribute a ON a.attrelid = tc.oid AND a.attnum = u.col
   JOIN pg_attribute ra ON ra.attrelid = rc.oid AND ra.attnum = u.refcol
   WHERE k.contype = 'f' AND n.nspname = 'public') f),
 'checks', (SELECT coalesce(json_agg(ch), '[]') FROM (
   SELECT tc.relname AS table_name, pg_get_constraintdef(k.oid) AS def
   FROM pg_constraint k JOIN pg_class tc ON tc.oid = k.conrelid JOIN pg_namespace n ON n.oid = tc.relnamespace
   WHERE k.contype = 'c' AND n.nspname = 'public') ch),
 'enums', (SELECT coalesce(json_object_agg(typname, labels), '{}') FROM (
   SELECT t.typname, json_agg(e.enumlabel ORDER BY e.enumsortorder) AS labels
   FROM pg_type t JOIN pg_enum e ON e.enumtypid = t.oid GROUP BY t.typname) en)
)"#;

/// Tables that belong to frameworks and migration tools, never faked.
const SKIP: &[&str] = &[
    "alembic_version",
    "schema_migrations",
    "_prisma_migrations",
    "django_migrations",
    "spatial_ref_sys",
    "knex_migrations",
    "knex_migrations_lock",
    "_sqlx_migrations",
    "flyway_schema_history",
    "seaql_migrations",
    "goose_db_version",
    "ar_internal_metadata",
];

fn q(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}
fn lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}
fn arr(items: &[&str]) -> String {
    format!(
        "ARRAY[{}]",
        items.iter().map(|x| lit(x)).collect::<Vec<_>>().join(",")
    )
}
fn pick(items: &[&str], salt: u32) -> String {
    format!("({})[1 + ((g * {salt}) % {})]", arr(items), items.len())
}

const FIRST: &[&str] = &[
    "Aarav", "Diya", "Kabir", "Ananya", "Vihaan", "Ishita", "Arjun", "Meera", "Rohan", "Sara",
    "Liam", "Emma", "Noah", "Olivia", "Zara", "Yusuf", "Mei", "Hana", "Lucas", "Amara",
];
const LAST: &[&str] = &[
    "Sharma", "Iyer", "Khan", "Das", "Patel", "Nair", "Gupta", "Roy", "Smith", "Garcia", "Kim",
    "Okafor", "Silva", "Müller", "Haddad", "Chen",
];
const CITIES: &[&str] = &[
    "Mumbai",
    "Delhi",
    "Bengaluru",
    "Kolkata",
    "Chennai",
    "Pune",
    "Hyderabad",
    "Ahmedabad",
    "Jaipur",
    "Kochi",
];
const WORDS: &[&str] = &[
    "Follow-up needed next week.",
    "Customer asked about delivery times.",
    "Looks good, approved.",
    "Please check the attached details.",
    "Second request for the same item.",
    "Urgent: needs attention today.",
    "Routine update, nothing unusual.",
    "Resolved after a quick call.",
];
const STATUS: &[&str] = &["active", "pending", "completed", "cancelled"];

/// Expression for one column, by its name and type. `None` = leave it to the default.
fn value(
    table: &str,
    c: &Value,
    enums: &Value,
    checks: &BTreeMap<(String, String), Vec<String>>,
) -> Option<String> {
    let name = c["column_name"].as_str().unwrap_or("").to_lowercase();
    let dt = c["data_type"].as_str().unwrap_or("");
    let udt = c["udt_name"].as_str().unwrap_or("");
    let max_len = c["max_len"].as_u64();
    let has = |words: &[&str]| {
        words.iter().any(|w| {
            name == *w || name.ends_with(&format!("_{w}")) || name.starts_with(&format!("{w}_"))
        })
    };
    let cut = |e: String| match max_len {
        Some(n) => format!("left({e}, {n})"),
        None => e,
    };

    if let Some(values) = checks.get(&(table.to_string(), name.clone())) {
        let v: Vec<&str> = values.iter().map(|s| s.as_str()).collect();
        return if dt == "USER-DEFINED" {
            Some(format!("{}::{}", pick(&v, 7), q(udt)))
        } else {
            Some(pick(&v, 7))
        };
    }
    if let Some(labels) = enums.get(udt).and_then(|l| l.as_array()) {
        let v: Vec<&str> = labels.iter().filter_map(|x| x.as_str()).collect();
        return Some(format!("{}::{}", pick(&v, 7), q(udt)));
    }
    let e = match dt {
        "smallint" | "integer" | "bigint" => {
            if has(&["age"]) {
                "18 + (g * 7) % 62".into()
            } else if has(&["year"]) {
                "2000 + g % 26".into()
            } else if has(&[
                "price", "amount", "rate", "cost", "fee", "salary", "total", "balance",
            ]) {
                "100 + (g * 37) % 4900".into()
            } else if has(&[
                "quantity", "qty", "count", "stock", "rating", "priority", "attempts",
            ]) {
                "1 + (g * 3) % 5".into()
            } else if has(&["duration", "minutes"]) {
                "15 * (1 + g % 8)".into()
            } else if dt == "smallint" {
                "(g % 30000)".into()
            } else {
                "g".into()
            }
        }
        "numeric" | "real" | "double precision" | "money" => {
            if has(&["lat", "latitude"]) {
                "round((8 + (g * 13 % 2700) / 100.0)::numeric, 6)".into()
            } else if has(&["lng", "lon", "longitude"]) {
                "round((68 + (g * 17 % 2900) / 100.0)::numeric, 6)".into()
            } else {
                "round(((g * 37) % 100000 / 100.0)::numeric, 2)".into()
            }
        }
        "boolean" => "(g % 3 <> 0)".into(),
        "uuid" => "gen_random_uuid()".into(),
        "date" => {
            if has(&["due", "expires", "expiry", "end", "scheduled", "deadline"]) {
                "current_date + (g % 90)".into()
            } else {
                "current_date - (g % 365)".into()
            }
        }
        "timestamp with time zone" | "timestamp without time zone" => {
            if has(&["deleted", "archived", "revoked", "banned"]) {
                return Some("NULL".into());
            }
            if has(&["expires", "expiry", "due", "scheduled", "deadline", "until"]) {
                "now() + ((g % 90) || ' days')::interval".into()
            } else {
                "now() - ((g % 365) || ' days')::interval - ((g * 7 % 1440) || ' minutes')::interval".into()
            }
        }
        "time without time zone" | "time with time zone" => {
            "make_time(8 + g % 10, (g % 4) * 15, 0)".into()
        }
        "json" | "jsonb" => format!("'{{}}'::{dt}"),
        "ARRAY" => "'{}'".into(),
        "interval" => "'1 hour'::interval".into(),
        "bytea" => "decode('00', 'hex')".into(),
        "inet" | "cidr" => "('10.0.' || (g / 250 % 250) || '.' || (g % 250 + 1))::inet".into(),
        "character varying" | "text" | "character" | "citext" => {
            let col = name.as_str();
            let tbl_one = table
                .strip_suffix("ies")
                .map(|x| format!("{x}y"))
                .unwrap_or_else(|| table.trim_end_matches('s').to_string());
            let is_non_person_name = [
                "user", "file", "host", "db", "table", "app", "bucket", "class", "domain", "route",
                "path", "dir", "folder", "env", "key", "col",
            ]
            .iter()
            .any(|w| col.contains(w));
            let s = if has(&["email"]) {
                format!("'{tbl_one}' || g || '@prodview.test'")
            } else if col == "name"
                || has(&["full_name", "display_name", "contact_name"])
                || (col.ends_with("name") && !is_non_person_name)
            {
                format!("{} || ' ' || {}", pick(FIRST, 7), pick(LAST, 11))
            } else if has(&["first_name", "firstname", "given_name"]) {
                pick(FIRST, 7)
            } else if has(&["last_name", "lastname", "surname", "family_name"]) {
                pick(LAST, 11)
            } else if has(&["username", "login", "handle"]) {
                "'user_' || g".to_string()
            } else if has(&["phone", "mobile", "tel", "whatsapp"]) {
                "'+91-9' || lpad((g * 7919 % 1000000000)::text, 9, '0')".into()
            } else if has(&[
                "url",
                "website",
                "link",
                "photo",
                "image",
                "avatar",
                "logo",
                "thumbnail",
                "icon",
            ]) {
                format!("'https://example.test/{table}/' || g")
            } else if has(&["city"]) {
                pick(CITIES, 5)
            } else if has(&["country"]) {
                "'India'".into()
            } else if has(&["state", "region"]) && !has(&["status"]) {
                pick(
                    &[
                        "Maharashtra",
                        "Karnataka",
                        "Delhi",
                        "Tamil Nadu",
                        "West Bengal",
                    ],
                    3,
                )
            } else if has(&["address", "street", "line1"]) {
                format!("g || ' ' || {} || ' Road'", pick(LAST, 3))
            } else if has(&["zip", "pincode", "postal"]) {
                "lpad((400000 + g % 99999)::text, 6, '0')".into()
            } else if has(&["status", "state"]) {
                pick(STATUS, 3)
            } else if has(&["gender", "sex"]) {
                pick(&["female", "male", "other"], 1)
            } else if has(&["currency"]) {
                "'INR'".into()
            } else if has(&["lang", "language", "locale"]) {
                "'en'".into()
            } else if has(&[
                "password",
                "hash",
                "token",
                "secret",
                "salt",
                "otp",
                "code",
                "key",
                "signature",
                "nonce",
            ]) {
                format!("md5(g::text || '{col}')")
            } else if has(&["slug", "sku", "ref", "reference", "external_id", "uuid"])
                || col.ends_with("_id")
            {
                format!("'{col}-' || g")
            } else if has(&[
                "description",
                "content",
                "body",
                "notes",
                "note",
                "message",
                "reason",
                "comment",
                "summary",
                "bio",
                "text",
                "details",
            ]) {
                pick(WORDS, 5)
            } else if has(&["title", "subject", "headline", "label"]) {
                format!("'Sample {col} ' || g")
            } else if has(&[
                "type",
                "kind",
                "category",
                "role",
                "service",
                "channel",
                "source",
                "plan",
                "tier",
                "department",
                "specialty",
                "specialization",
            ]) {
                format!("'{}' || (1 + g % 4)", col.trim_end_matches("_type"))
            } else {
                format!("'{col} ' || g")
            };
            cut(s)
        }
        _ => return None,
    };
    Some(e)
}

/// Weighted pick over (value, weight) with a per-row bucket in 0..1000.
fn weighted(items: &[(String, f64)], bucket: &str, cast: &str) -> String {
    if items.len() == 1 {
        return format!("{}{cast}", lit(&items[0].0));
    }
    let total: f64 = items.iter().map(|x| x.1).sum::<f64>().max(1e-9);
    let mut acc = 0.0;
    let mut out = String::from("CASE");
    for (i, (v, w)) in items.iter().enumerate() {
        acc += w / total;
        if i + 1 == items.len() {
            out += &format!(" ELSE {}{cast} END", lit(v));
        } else {
            out += &format!(
                " WHEN {bucket} < {} THEN {}{cast}",
                (acc * 1000.0).round() as i64,
                lit(v)
            );
        }
    }
    out
}

fn decile_expr(d: &[f64], salt: u32) -> String {
    let lo: Vec<String> = d[..10].iter().map(|x| format!("{x}")).collect();
    let hi: Vec<String> = d[1..].iter().map(|x| format!("{x}")).collect();
    let i = format!("(1 + (g * {salt}) % 10)");
    format!("((ARRAY[{lo}]::float8[])[{i}] + ((ARRAY[{hi}]::float8[])[{i}] - (ARRAY[{lo}]::float8[])[{i}]) * (((g * 17 + {salt}) % 100) / 100.0))",
        lo = lo.join(","), hi = hi.join(","))
}

/// Expression for a column from the learned profile, if it has one.
fn learned(c: &Value, prof: &Value, joint: Option<(&str, &Value)>, salt: u32) -> Option<String> {
    let dt = c["data_type"].as_str().unwrap_or("");
    let udt = c["udt_name"].as_str().unwrap_or("");
    let cast = if dt == "USER-DEFINED" {
        format!("::{}", q(udt))
    } else {
        String::new()
    };
    let bucket = format!("((g * 7919 + {salt}) % 1000)");
    if let Some((which, pairs)) = joint {
        let idx = if which == "a" { 0 } else { 1 };
        let items: Vec<(String, f64)> = pairs
            .as_array()?
            .iter()
            .map(|p| {
                (
                    p[idx].as_str().unwrap_or("").to_string(),
                    p[2].as_f64().unwrap_or(1.0),
                )
            })
            .collect();
        // both columns share one bucket so each row gets a real (a, b) combination
        let shared = "((g * 7919 + 4242) % 1000)";
        return Some(weighted(&items, shared, &cast));
    }
    let e = if let Some(freq) = prof["freq"].as_object().filter(|m| !m.is_empty()) {
        let items: Vec<(String, f64)> = freq
            .iter()
            .map(|(k, v)| (k.clone(), v.as_f64().unwrap_or(1.0)))
            .collect();
        weighted(&items, &bucket, &cast)
    } else if let Some(d) = prof["deciles"].as_array().filter(|a| a.len() == 11) {
        let d: Vec<f64> = d.iter().map(|x| x.as_f64().unwrap_or(0.0)).collect();
        let e = decile_expr(&d, salt);
        match dt {
            "smallint" | "integer" | "bigint" => format!("round({e})::{dt}"),
            _ => format!("round({e}::numeric, 2)"),
        }
    } else if let Some(t) = prof["true"].as_f64() {
        format!("({bucket} < {})", (t * 1000.0).round() as i64)
    } else if let Some(d) = prof["age_days"].as_array().filter(|a| a.len() == 11) {
        let d: Vec<f64> = d.iter().map(|x| x.as_f64().unwrap_or(0.0)).collect();
        let days = decile_expr(&d, salt);
        if dt == "date" {
            format!("(current_date - ({days})::int)")
        } else if let Some(h) = prof["hours"].as_object().filter(|m| !m.is_empty()) {
            let items: Vec<(String, f64)> = h
                .iter()
                .map(|(k, v)| (k.clone(), v.as_f64().unwrap_or(1.0)))
                .collect();
            format!("(date_trunc('day', now() - make_interval(secs => ({days}) * 86400)) + make_interval(hours => ({})::int, mins => (g * 7 % 60)))", weighted(&items, &bucket, ""))
        } else {
            format!("(now() - make_interval(secs => ({days}) * 86400))")
        }
    } else {
        return None;
    };
    let null = prof["null"].as_f64().unwrap_or(0.0);
    if null > 0.001 && c["nullable"].as_bool() == Some(true) {
        Some(format!(
            "CASE WHEN ((g * 104729 + {salt}) % 1000) < {} THEN NULL ELSE {e} END",
            (null * 1000.0).round() as i64
        ))
    } else {
        Some(e)
    }
}

pub struct Report {
    pub filled: Vec<(String, i64)>,
    pub skipped: Vec<(String, String)>,
}

/// Fills every empty table in `db` with `rows` fake rows (link tables get 2×).
pub async fn fill(
    container: &str,
    db: &str,
    port: &str,
    rows: u32,
    hub: &Hub,
    profile: Option<&Value>,
) -> Report {
    let mut rep = Report {
        filled: vec![],
        skipped: vec![],
    };
    let Ok(text) = psql_value(container, db, port, CATALOG).await else {
        rep.skipped
            .push(("*".into(), "could not read the catalog".into()));
        return rep;
    };
    let cat: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    let mut cols: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for c in cat["columns"].as_array().into_iter().flatten() {
        cols.entry(c["table_name"].as_str().unwrap_or("").to_string())
            .or_default()
            .push(c.clone());
    }
    let partitions: BTreeSet<String> = cat["tables"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["child"].as_i64().unwrap_or(0) > 0)
        .filter_map(|t| t["name"].as_str().map(String::from))
        .collect();
    let mut fks: BTreeMap<String, Vec<(String, String, String)>> = BTreeMap::new();
    for f in cat["fks"].as_array().into_iter().flatten() {
        fks.entry(f["table_name"].as_str().unwrap_or("").into())
            .or_default()
            .push((
                f["column_name"].as_str().unwrap_or("").into(),
                f["ref_table"].as_str().unwrap_or("").into(),
                f["ref_column"].as_str().unwrap_or("").into(),
            ));
    }
    // CHECK (col = ANY (ARRAY['a', 'b'])) / CHECK (col IN ('a','b')) → allowed values
    let mut checks: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    let re = regex::Regex::new(r#"(?i)\(+\(?\"?([a-z_][a-z0-9_]*)\"?\)?(?:::(?:text|character varying|varchar))?\s*=\s*ANY\s*\(+ARRAY\[(.*?)\]"#).unwrap();
    let re_in = regex::Regex::new(r#"(?i)\b\"?([a-z_][a-z0-9_]*)\"?\s+IN\s*\(([^)]+)\)"#).unwrap();
    let val = regex::Regex::new(r"'((?:[^']|'')*)'").unwrap();
    for ch in cat["checks"].as_array().into_iter().flatten() {
        let def = ch["def"].as_str().unwrap_or("");
        let cap = re.captures(def).or_else(|| re_in.captures(def));
        if let Some(c) = cap {
            let values: Vec<String> = val
                .captures_iter(&c[2])
                .map(|v| v[1].replace("''", "'"))
                .collect();
            if !values.is_empty() {
                checks.insert(
                    (
                        ch["table_name"].as_str().unwrap_or("").into(),
                        c[1].to_lowercase(),
                    ),
                    values,
                );
            }
        }
    }
    // parents before children (self references and cycles are filled with NULL where allowed)
    let mut order: Vec<String> = vec![];
    // real tables only: views (pg_stat_statements …) also appear in information_schema.columns
    let tables: BTreeSet<String> = cat["tables"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["name"].as_str().map(String::from))
        .collect();
    let mut pending: BTreeSet<String> = cols
        .keys()
        .filter(|t| tables.contains(*t) && !SKIP.contains(&t.as_str()) && !partitions.contains(*t))
        .cloned()
        .collect();
    while !pending.is_empty() {
        let ready: Vec<String> = pending
            .iter()
            .filter(|t| {
                fks.get(*t)
                    .into_iter()
                    .flatten()
                    .all(|(_, r, _)| r == *t || !pending.contains(r))
            })
            .cloned()
            .collect();
        let batch = if ready.is_empty() {
            vec![pending.iter().next().unwrap().clone()]
        } else {
            ready
        };
        for t in batch {
            pending.remove(&t);
            order.push(t);
        }
    }
    hub.phase(format!(
        "generating fake data for {} table(s) in {db}",
        order.len()
    ));
    for t in &order {
        let count = psql_value(
            container,
            db,
            port,
            &format!("SELECT count(*) FROM {}", q(t)),
        )
        .await
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(-1);
        if count != 0 {
            if count > 0 {
                rep.skipped
                    .push((t.clone(), format!("already has {count} rows")));
            }
            continue;
        }
        let tfks = fks.get(t).cloned().unwrap_or_default();
        let link_table =
            tfks.len() >= 2 && cols.get(t).map(|c| c.len()).unwrap_or(0) <= tfks.len() + 3;
        let tprof = profile
            .map(|p| &p["tables"][t.as_str()])
            .filter(|v| !v.is_null());
        // learned: keep the real tables' proportions around the configured size
        let n = match (profile, tprof.and_then(|tp| tp["rows"].as_f64())) {
            (Some(p), Some(real)) => {
                let mut all: Vec<f64> = p["tables"]
                    .as_object()
                    .map(|m| {
                        m.values()
                            .filter_map(|v| v["rows"].as_f64())
                            .filter(|x| *x > 0.0)
                            .collect()
                    })
                    .unwrap_or_default();
                all.sort_by(f64::total_cmp);
                let median = all.get(all.len() / 2).copied().unwrap_or(1.0).max(1.0);
                ((rows as f64) * real.max(median / 10.0) / median).clamp(20.0, 5000.0) as u32
            }
            _ => {
                if link_table {
                    rows * 2
                } else {
                    rows
                }
            }
        };
        let joint = tprof.map(|tp| &tp["joint"]).filter(|j| !j.is_null());
        let mut names = vec![];
        let mut exprs = vec![];
        let mut impossible = None;
        for c in cols.get(t).into_iter().flatten() {
            let col = c["column_name"].as_str().unwrap_or("").to_string();
            let default = c["column_default"].as_str().unwrap_or("");
            if c["identity"].as_bool() == Some(true)
                || c["generated"].as_bool() == Some(true)
                || default.starts_with("nextval(")
            {
                continue;
            }
            let nullable = c["nullable"].as_bool().unwrap_or(true);
            let expr = if let Some((_, rt, rc)) = tfks.iter().find(|(fc, _, _)| *fc == col) {
                if rt == t {
                    if nullable {
                        Some("NULL".to_string())
                    } else {
                        impossible = Some(format!("{col} references its own table"));
                        break;
                    }
                } else {
                    // learned skew: a few parents with many children, like the real data
                    let skew = profile
                        .and_then(|p| p["fanout"][format!("{t}.{col}")].as_array().cloned())
                        .and_then(|a| {
                            let (p50, p90) = (a.first()?.as_f64()?, a.get(1)?.as_f64()?);
                            Some((1.0 + (p90 / p50.max(1.0)).ln()).clamp(1.0, 4.0))
                        });
                    let offset = match skew {
                        Some(s) => format!("floor((SELECT count(*) FROM {rt}) * power(((g * 7919) % 1000) / 1000.0, {s:.2}))::bigint", rt = q(rt)),
                        None => format!("((g * 7919) % GREATEST((SELECT count(*) FROM {rt}), 1))", rt = q(rt)),
                    };
                    Some(format!(
                        "(SELECT {rc} FROM {rt} ORDER BY {rc} OFFSET {offset} LIMIT 1)",
                        rc = q(rc),
                        rt = q(rt)
                    ))
                }
            } else {
                let salt = (col.len() as u32) * 131 + 7;
                let in_joint = joint.and_then(|j| {
                    if j["a"] == col.as_str() {
                        Some("a")
                    } else if j["b"] == col.as_str() {
                        Some("b")
                    } else {
                        None
                    }
                });
                tprof
                    .and_then(|tp| {
                        let cp = &tp["columns"][col.as_str()];
                        if cp.is_null() && in_joint.is_none() {
                            None
                        } else {
                            learned(c, cp, in_joint.map(|w| (w, &joint.unwrap()["pairs"])), salt)
                        }
                    })
                    .or_else(|| value(t, c, &cat["enums"], &checks))
            };
            match expr {
                Some(e) => {
                    names.push(q(&col));
                    exprs.push(e);
                }
                None if !nullable && default.is_empty() => {
                    impossible = Some(format!(
                        "no generator for {col} ({})",
                        c["data_type"].as_str().unwrap_or("?")
                    ));
                    break;
                }
                None => {}
            }
        }
        if let Some(why) = impossible {
            rep.skipped.push((t.clone(), why));
            continue;
        }
        if names.is_empty() {
            continue;
        }
        let sql = format!("INSERT INTO {} ({}) SELECT {} FROM generate_series(1, {n}) AS g ON CONFLICT DO NOTHING",
            q(t), names.join(", "), exprs.join(", "));
        match psql_value(container, db, port, &sql).await {
            Ok(out) => {
                let inserted = out
                    .split_whitespace()
                    .last()
                    .and_then(|x| x.parse::<i64>().ok())
                    .unwrap_or(0);
                rep.filled.push((t.clone(), inserted));
            }
            Err(e) => {
                let msg = e.to_string();
                let short = msg
                    .lines()
                    .find(|l| l.contains("ERROR"))
                    .unwrap_or(&msg)
                    .chars()
                    .take(160)
                    .collect();
                rep.skipped.push((t.clone(), short));
            }
        }
    }
    let _ = psql_value(container, db, port, "ANALYZE").await;
    rep
}

pub fn summary(r: &Report) -> Value {
    json!({
        "filled": r.filled.iter().map(|(t, n)| json!({"table": t, "rows": n})).collect::<Vec<_>>(),
        "skipped": r.skipped.iter().map(|(t, why)| json!({"table": t, "why": why})).collect::<Vec<_>>(),
    })
}

fn mq(s: &str) -> String {
    format!("`{}`", s.replace('`', "``"))
}

fn mysql_value_expr(
    table: &str,
    col_name: &str,
    data_type: &str,
    col_type: &str,
    max_len: Option<u64>,
) -> Option<String> {
    let name = col_name.to_lowercase();
    let dt = data_type.to_lowercase();
    let has = |words: &[&str]| {
        words.iter().any(|w| {
            name == *w || name.ends_with(&format!("_{w}")) || name.starts_with(&format!("{w}_"))
        })
    };
    let cut = |e: String| match max_len {
        Some(n) => format!("LEFT({e}, {n})"),
        None => e,
    };
    let tbl_one = table
        .strip_suffix("ies")
        .map(|x| format!("{x}y"))
        .unwrap_or_else(|| table.trim_end_matches('s').to_string());
    if dt == "enum" || dt == "set" {
        let val = regex::Regex::new(r"'((?:[^']|'')*)'").unwrap();
        let items: Vec<String> = val
            .captures_iter(col_type)
            .map(|c| c[1].replace("''", "'"))
            .collect();
        if !items.is_empty() {
            let lits = items.iter().map(|x| lit(x)).collect::<Vec<_>>().join(",");
            return Some(format!("ELT(1 + (g * 7) % {}, {lits})", items.len()));
        }
    }
    let e = match dt.as_str() {
        "tinyint" if col_type.starts_with("tinyint(1)") => "(g % 3 <> 0)".into(),
        "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" => {
            if has(&["age"]) {
                "18 + (g * 7) % 62".into()
            } else if has(&["year"]) {
                "2000 + g % 26".into()
            } else if has(&[
                "price", "amount", "rate", "cost", "fee", "salary", "total", "balance",
            ]) {
                "100 + (g * 37) % 4900".into()
            } else if has(&[
                "quantity", "qty", "count", "stock", "rating", "priority", "attempts",
            ]) {
                "1 + (g * 3) % 5".into()
            } else if dt == "tinyint" {
                "(g % 100)".into()
            } else if dt == "smallint" {
                "(g % 30000)".into()
            } else {
                "g".into()
            }
        }
        "decimal" | "numeric" | "float" | "double" => {
            "ROUND(((g * 37) % 100000) / 100.0, 2)".into()
        }
        "bit" | "boolean" => "(g % 2)".into(),
        "date" => {
            if has(&["due", "expires", "expiry", "end", "scheduled", "deadline"]) {
                "DATE_ADD(CURDATE(), INTERVAL (g % 90) DAY)".into()
            } else {
                "DATE_SUB(CURDATE(), INTERVAL (g % 365) DAY)".into()
            }
        }
        "datetime" | "timestamp" => {
            if has(&["deleted", "archived", "revoked", "banned"]) {
                return Some("NULL".into());
            }
            if has(&["expires", "expiry", "due", "scheduled", "deadline", "until"]) {
                "DATE_ADD(NOW(), INTERVAL (g % 90) DAY)".into()
            } else {
                "DATE_SUB(NOW(), INTERVAL (g % 365) DAY)".into()
            }
        }
        "time" => "SEC_TO_TIME((8 + g % 10) * 3600 + (g % 4) * 900)".into(),
        "json" => "'{}'".into(),
        "blob" | "tinyblob" | "mediumblob" | "longblob" | "binary" | "varbinary" => "X'00'".into(),
        "varchar" | "char" | "text" | "tinytext" | "mediumtext" | "longtext" => {
            let col = name.as_str();
            let is_non_person = [
                "user", "file", "host", "db", "table", "app", "bucket", "class", "domain", "route",
                "path", "dir", "folder", "env", "key", "col",
            ]
            .iter()
            .any(|w| col.contains(w));
            let s = if has(&["email"]) {
                format!("CONCAT('{tbl_one}', g, '@prodview.test')")
            } else if col == "name"
                || has(&["full_name", "display_name"])
                || (col.ends_with("name") && !is_non_person)
            {
                "CONCAT(ELT(1 + (g * 7) % 4, 'Aarav','Diya','Kabir','Ananya'), ' ', ELT(1 + (g * 11) % 4, 'Sharma','Iyer','Smith','Garcia'))".to_string()
            } else if has(&["username", "login", "handle"]) {
                "CONCAT('user_', g)".into()
            } else if has(&["phone", "mobile", "tel"]) {
                "CONCAT('+91-9', LPAD((g * 7919) % 1000000000, 9, '0'))".into()
            } else if has(&["url", "website", "link", "photo", "image", "avatar", "logo"]) {
                format!("CONCAT('https://example.test/{table}/', g)")
            } else if has(&["slug", "sku", "ref", "reference", "external_id", "uuid"]) {
                format!("CONCAT('{col}-', g)")
            } else if has(&["status", "state"]) {
                "ELT(1 + (g * 3) % 4, 'active','pending','completed','cancelled')".into()
            } else if has(&["password", "hash", "token", "secret", "salt", "otp", "code"]) {
                format!("MD5(CONCAT(g, '{col}'))")
            } else if has(&[
                "description",
                "content",
                "body",
                "notes",
                "note",
                "message",
                "bio",
            ]) {
                "ELT(1 + (g * 5) % 4, 'Sample note one.','Routine update.','Looks good, approved.','Follow-up needed.')".into()
            } else if has(&["title", "subject", "headline", "label"]) {
                format!("CONCAT('Sample {col} ', g)")
            } else {
                format!("CONCAT('{col} ', g)")
            };
            cut(s)
        }
        _ => return None,
    };
    Some(e)
}

/// Fills every empty table in a MySQL 8 database in foreign-key order.
pub async fn fill_mysql(container: &str, db: &str, port: &str, rows: u32, hub: &Hub) -> Report {
    use crate::runtime::mysql_value;
    let mut rep = Report {
        filled: vec![],
        skipped: vec![],
    };
    let db_lit = lit(db);
    let cols_sql = format!(
        "SELECT table_name, column_name, data_type, column_type, is_nullable, IFNULL(column_default,''), IFNULL(character_maximum_length,0), extra \
         FROM information_schema.columns WHERE table_schema = {db_lit} ORDER BY table_name, ordinal_position"
    );
    let Ok(col_lines) = mysql_value(container, db, port, &cols_sql).await else {
        rep.skipped
            .push(("*".into(), "could not read MySQL catalog".into()));
        return rep;
    };
    type MysqlCol = (String, String, String, bool, String, Option<u64>, String);
    let mut cols: BTreeMap<String, Vec<MysqlCol>> = BTreeMap::new();
    for line in col_lines.lines().filter(|l| !l.trim().is_empty()) {
        let p: Vec<&str> = line.split('\t').collect();
        if p.len() < 8 {
            continue;
        }
        let max_len = p[6].parse::<u64>().ok().filter(|n| *n > 0);
        cols.entry(p[0].to_string()).or_default().push((
            p[1].into(),
            p[2].into(),
            p[3].into(),
            p[4] == "YES",
            p[5].into(),
            max_len,
            p[7].to_lowercase(),
        ));
    }
    let fk_sql = format!(
        "SELECT table_name, column_name, referenced_table_name, referenced_column_name \
         FROM information_schema.key_column_usage WHERE table_schema = {db_lit} AND referenced_table_name IS NOT NULL"
    );
    let mut fks: BTreeMap<String, Vec<(String, String, String)>> = BTreeMap::new();
    if let Ok(fk_lines) = mysql_value(container, db, port, &fk_sql).await {
        for line in fk_lines.lines().filter(|l| !l.trim().is_empty()) {
            let p: Vec<&str> = line.split('\t').collect();
            if p.len() >= 4 {
                fks.entry(p[0].into())
                    .or_default()
                    .push((p[1].into(), p[2].into(), p[3].into()));
            }
        }
    }
    let mut pending: BTreeSet<String> = cols
        .keys()
        .filter(|t| !SKIP.contains(&t.as_str()))
        .cloned()
        .collect();
    let mut order: Vec<String> = vec![];
    while !pending.is_empty() {
        let ready: Vec<String> = pending
            .iter()
            .filter(|t| {
                fks.get(*t)
                    .into_iter()
                    .flatten()
                    .all(|(_, r, _)| r == *t || !pending.contains(r))
            })
            .cloned()
            .collect();
        let batch = if ready.is_empty() {
            vec![pending.iter().next().unwrap().clone()]
        } else {
            ready
        };
        for t in batch {
            pending.remove(&t);
            order.push(t);
        }
    }
    let max_rows = rows.min(500);
    hub.phase(format!(
        "generating fake data for {} MySQL table(s) in {db}",
        order.len()
    ));
    for t in &order {
        let count = mysql_value(
            container,
            db,
            port,
            &format!("SELECT count(*) FROM {}", mq(t)),
        )
        .await
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(-1);
        if count != 0 {
            if count > 0 {
                rep.skipped
                    .push((t.clone(), format!("already has {count} rows")));
            }
            continue;
        }
        let tfks = fks.get(t).cloned().unwrap_or_default();
        let mut names = vec![];
        let mut exprs = vec![];
        let mut impossible = None;
        for (col, dt, ctype, nullable, default, max_len, extra) in cols.get(t).into_iter().flatten()
        {
            if extra.contains("auto_increment") || extra.contains("generated") {
                continue;
            }
            let expr = if let Some((_, rt, rc)) = tfks.iter().find(|(fc, _, _)| fc == col) {
                if rt == t {
                    if *nullable {
                        Some("NULL".into())
                    } else {
                        impossible = Some(format!("{col} references its own table"));
                        break;
                    }
                } else {
                    Some(format!(
                        "(SELECT {rc} FROM {rt} LIMIT 1)",
                        rc = mq(rc),
                        rt = mq(rt)
                    ))
                }
            } else {
                mysql_value_expr(t, col, dt, ctype, *max_len)
            };
            match expr {
                Some(e) => {
                    names.push(mq(col));
                    exprs.push(e);
                }
                None if !nullable && default.is_empty() => {
                    impossible = Some(format!("no generator for {col} ({dt})"));
                    break;
                }
                None => {}
            }
        }
        if let Some(why) = impossible {
            rep.skipped.push((t.clone(), why));
            continue;
        }
        if names.is_empty() {
            continue;
        }
        let sql = format!(
            "INSERT IGNORE INTO {} ({}) \
             WITH RECURSIVE seq(g) AS (SELECT 1 UNION ALL SELECT g + 1 FROM seq WHERE g < {max_rows}) \
             SELECT {} FROM seq; SELECT ROW_COUNT();",
            mq(t), names.join(", "), exprs.join(", ")
        );
        // Set cte_max_recursion_depth for tables > 1000 rows isn't needed since max_rows <= 500
        match mysql_value(container, db, port, &sql).await {
            Ok(out) => {
                let inserted = out
                    .lines()
                    .last()
                    .and_then(|x| x.trim().parse::<i64>().ok())
                    .unwrap_or(0);
                rep.filled.push((t.clone(), inserted));
            }
            Err(e) => {
                let msg = e.to_string();
                let short = msg
                    .lines()
                    .find(|l| l.contains("ERROR"))
                    .unwrap_or(&msg)
                    .chars()
                    .take(160)
                    .collect();
                rep.skipped.push((t.clone(), short));
            }
        }
    }
    rep
}

#[cfg(test)]
pub fn mysql_expr_for_tests(
    table: &str,
    col: &str,
    dt: &str,
    ctype: &str,
    max_len: Option<u64>,
) -> Option<String> {
    mysql_value_expr(table, col, dt, ctype, max_len)
}
