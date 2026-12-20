//! After the app is healthy: make sure the database has a schema (run the project's
//! own migrations if it is empty), fill it with fake data, then read the app's
//! OpenAPI/Swagger document (or fall back to source-code route scanning) and turn
//! its endpoints into browsing and logged-in journeys.

use crate::hub::Hub;
use crate::plan;
use crate::project::{Project, Scenario, Step};
use crate::runtime::{mysql_exec, mysql_value, psql_value, Names};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::process::Command;

pub type SharedScenarios = Arc<Mutex<Vec<Scenario>>>;

async fn sh(args: &[&str]) -> (bool, String) {
    match Command::new("docker").args(args).output().await {
        Ok(o) => (
            o.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ),
        ),
        Err(e) => (false, e.to_string()),
    }
}

/// Natural numeric filename comparison (`2_user.sql` < `10_article.sql`).
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let (mut ia, mut ib) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (ia.peek().copied(), ib.peek().copied()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(ca), Some(cb)) if ca.is_ascii_digit() && cb.is_ascii_digit() => {
                let mut na = String::new();
                while let Some(&c) = ia.peek() {
                    if c.is_ascii_digit() {
                        na.push(c);
                        ia.next();
                    } else {
                        break;
                    }
                }
                let mut nb = String::new();
                while let Some(&c) = ib.peek() {
                    if c.is_ascii_digit() {
                        nb.push(c);
                        ib.next();
                    } else {
                        break;
                    }
                }
                let ord = na
                    .parse::<u128>()
                    .unwrap_or(0)
                    .cmp(&nb.parse::<u128>().unwrap_or(0))
                    .then_with(|| na.len().cmp(&nb.len()));
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            (Some(ca), Some(cb)) => {
                let ord = ca.cmp(&cb);
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
                ia.next();
                ib.next();
            }
        }
    }
}

async fn table_count(container: &str, db: &str, port: &str, is_mysql: bool) -> i64 {
    if is_mysql {
        mysql_value(
            container,
            db,
            port,
            &format!(
                "SELECT count(*) FROM information_schema.tables WHERE table_schema = '{}'",
                db.replace('\'', "''")
            ),
        )
        .await
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
    } else {
        psql_value(container, db, port, "SELECT count(*) FROM information_schema.tables WHERE table_schema = 'public' AND table_type = 'BASE TABLE'")
            .await.ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0)
    }
}

/// Runs the project's migrations inside the first task when the database is empty.
#[allow(clippy::too_many_arguments)]
async fn migrate(
    p: &Project,
    names: &Names,
    container: &str,
    db: &str,
    port: &str,
    is_mysql: bool,
    override_cmd: Option<&str>,
    hub: &Hub,
) {
    if table_count(container, db, port, is_mysql).await > 0 {
        return;
    }
    // (the migrate command above may create the base schema the .sql patches build on)
    let task = names.svc(&p.services[0].name, 0);
    let mcmd = override_cmd
        .map(String::from)
        .or_else(|| p.analysis.migrate_cmd.clone());
    if let Some(cmd) = mcmd.clone() {
        hub.phase(format!(
            "{db}: empty, running the project's migrate command `{cmd}`"
        ));
        let (ok, out) = sh(&["exec", &task, "sh", "-c", &cmd]).await;
        let tail: String = out.lines().rev().take(2).collect::<Vec<_>>().join(" | ");
        hub.phase(format!(
            "{db}: `{cmd}` {} ({}) → {} table(s)",
            if ok { "done" } else { "failed" },
            tail.chars().take(160).collect::<String>(),
            table_count(container, db, port, is_mysql).await
        ));
    }
    let Some(tool) = p.analysis.migrations.clone() else {
        if mcmd.is_none() {
            hub.phase(format!("{db}: empty and no migrations found; the app must create its schema or set a seed file"));
        }
        return;
    };
    if table_count(container, db, port, is_mysql).await > 0 {
        return;
    }
    hub.phase(format!("{db}: empty, running {tool} migrations"));
    let (ok, out) = match tool.as_str() {
        "alembic" => {
            sh(&[
                "exec",
                &task,
                "sh",
                "-c",
                "alembic upgrade head || poetry run alembic upgrade head",
            ])
            .await
        }
        "django" => {
            sh(&[
                "exec",
                &task,
                "sh",
                "-c",
                "python manage.py migrate --noinput",
            ])
            .await
        }
        "prisma" if mcmd.is_some() => (true, "via the prisma command above".into()),
        "prisma" => sh(&["exec", &task, "sh", "-c", "npx prisma migrate deploy"]).await,
        _ => {
            // plain .sql files, in natural numeric order
            let dir = p
                .analysis
                .migrations_dir
                .clone()
                .unwrap_or_else(|| p.services[0].path.join("migrations"));
            let mut files: Vec<_> = std::fs::read_dir(&dir)
                .into_iter()
                .flatten()
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|x| {
                    x.extension().is_some_and(|e| e == "sql")
                        && !x.to_string_lossy().contains(".down.")
                })
                .collect();
            files.sort_by(|a, b| {
                natural_cmp(
                    a.file_name().and_then(|n| n.to_str()).unwrap_or(""),
                    b.file_name().and_then(|n| n.to_str()).unwrap_or(""),
                )
            });
            let mut errors = 0;
            for f in &files {
                let sql = std::fs::read(f).unwrap_or_default();
                errors += if is_mysql {
                    mysql_exec(names, db, port, sql).await.unwrap_or(1)
                } else {
                    crate::runtime::psql(names, db, port, sql)
                        .await
                        .unwrap_or(1)
                };
            }
            (
                errors == 0,
                format!("{} file(s), {errors} statement error(s)", files.len()),
            )
        }
    };
    let tail: String = out.lines().rev().take(3).collect::<Vec<_>>().join(" | ");
    hub.phase(format!(
        "{db}: {tool} migrations {} ({tail})",
        if ok { "applied" } else { "failed" }
    ));
}

pub fn start(p: &Project, hub: Hub, alb_port: u16, mail_port: u16, scenarios: SharedScenarios) {
    let p = p.clone();
    tokio::spawn(async move {
        // wait until every service is up (its own start-up may create the schema)
        for _ in 0..180 {
            let ready = p.services.iter().all(|s| {
                hub.node(&format!("svc:{}", s.name))
                    .is_some_and(|n| n.status == "running")
            });
            if ready {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let names = Names {
            project: crate::runtime::slug(&p.name),
        };
        let mut id_ranges: BTreeMap<String, i64> = BTreeMap::new();
        for (i, d) in p.databases.iter().enumerate() {
            if d.engine.contains("mongo") {
                if p.fakedata.enabled {
                    let models: Vec<_> = p
                        .services
                        .iter()
                        .flat_map(|s| crate::mongoschema::models(&s.path))
                        .collect();
                    if models.is_empty() {
                        hub.phase(format!(
                            "{}: no mongoose schemas found in the code; MongoDB left empty",
                            d.name
                        ));
                        continue;
                    }
                    let port = plan::db_port_for(&d.engine, i).to_string();
                    let js = crate::mongoschema::script(&models, p.fakedata.rows.min(5000));
                    let out = crate::runtime::mongo_eval(&names.db(&d.name), &d.name, &port, &js)
                        .await
                        .unwrap_or_default();
                    let counts: BTreeMap<String, i64> = out
                        .lines()
                        .rev()
                        .find_map(|l| serde_json::from_str(l.trim()).ok())
                        .unwrap_or_default();
                    let filled: Vec<_> = counts.iter().filter(|(_, n)| **n > 0).collect();
                    let total: i64 = filled.iter().map(|(_, n)| **n).sum();
                    hub.phase(format!(
                        "{}: fake data in {} collection(s), {total} documents (from {} mongoose model(s))",
                        d.name,
                        filled.len(),
                        models.len()
                    ));
                    hub.update(
                        &format!("mongo:{}", d.name),
                        "running",
                        None,
                        json!({"fakedata": {"filled": filled.iter().map(|(c, n)| json!({"table": c, "rows": n})).collect::<Vec<_>>(), "skipped": []}}),
                    );
                }
                continue;
            }
            let is_mysql = d.engine.contains("mysql");
            let (container, port) = (
                names.db(&d.name),
                plan::db_port_for(&d.engine, i).to_string(),
            );
            if d.seed.is_none() {
                migrate(
                    &p,
                    &names,
                    &container,
                    &d.name,
                    &port,
                    is_mysql,
                    d.migrate.as_deref(),
                    &hub,
                )
                .await;
            }
            if p.fakedata.enabled {
                let rep = if is_mysql {
                    crate::fakedata::fill_mysql(&container, &d.name, &port, p.fakedata.rows, &hub)
                        .await
                } else {
                    let profile: Option<Value> =
                        std::fs::read_to_string(p.root.join(".prodview/profile.json"))
                            .ok()
                            .and_then(|t| serde_json::from_str(&t).ok());
                    if profile.is_some() {
                        hub.phase(format!(
                            "{}: fake data follows the learned profile (.prodview/profile.json)",
                            d.name
                        ));
                    }
                    crate::fakedata::fill(
                        &container,
                        &d.name,
                        &port,
                        p.fakedata.rows,
                        &hub,
                        profile.as_ref(),
                    )
                    .await
                };
                let total: i64 = rep.filled.iter().map(|(_, n)| n).sum();
                hub.phase(format!(
                    "{}: fake data in {} table(s), {total} rows; {} table(s) left as they were",
                    d.name,
                    rep.filled.len(),
                    rep.skipped.len()
                ));
                hub.update(
                    &format!("rds:{}", d.name),
                    "running",
                    None,
                    json!({"fakedata": crate::fakedata::summary(&rep)}),
                );
                if !is_mysql {
                    let _ = psql_value(
                        &container,
                        &d.name,
                        &port,
                        "SELECT pg_stat_statements_reset()",
                    )
                    .await;
                }
            }
            // row counts per table, to fill {id} path parameters with ids that exist
            if is_mysql {
                if let Ok(t) = mysql_value(&container, &d.name, &port, &format!("SELECT table_name, IFNULL(table_rows, 0) FROM information_schema.tables WHERE table_schema = '{}'", d.name.replace('\'', "''"))).await {
                    for line in t.lines() {
                        if let Some((k, v)) = line.split_once('\t') {
                            id_ranges.insert(k.to_string(), v.trim().parse().unwrap_or(0));
                        }
                    }
                }
            } else if let Ok(t) = psql_value(&container, &d.name, &port,
                "SELECT coalesce(json_object_agg(relname, n_live_tup), '{}') FROM pg_stat_user_tables").await {
                if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&t) {
                    for (k, v) in m {
                        id_ranges.insert(k, v.as_i64().unwrap_or(0));
                    }
                }
            }
        }
        discover_api(&p, &hub, alb_port, mail_port, &scenarios, &id_ranges).await;
    });
}

fn singular(s: &str) -> String {
    s.strip_suffix("ies")
        .map(|x| format!("{x}y"))
        .or_else(|| s.strip_suffix('s').map(String::from))
        .unwrap_or_else(|| s.to_string())
}

fn normalize_route_path(raw: &str) -> String {
    let mut p = raw.trim().to_string();
    // Convert Django regex groups before touching `?` (since `(?P<name>...)` contains `?`).
    let dj_re = Regex::new(r"\(\?P<([a-zA-Z0-9_]+)>[^)]+\)").unwrap();
    p = dj_re.replace_all(&p, "{$1}").to_string();
    let dj_path = Regex::new(r"<(?:[a-zA-Z0-9_]+:)?([a-zA-Z0-9_]+)>").unwrap();
    p = dj_path.replace_all(&p, "{$1}").to_string();
    p = p.replace("/?", "");
    p = p.split('?').next().unwrap_or("").to_string();
    p = p.trim_start_matches('^').trim_end_matches('$').to_string();
    // Express/Gin :param -> {param}
    let colon_re = Regex::new(r":([a-zA-Z_][a-zA-Z0-9_]*)").unwrap();
    p = colon_re.replace_all(&p, "{$1}").to_string();
    while p.contains("//") {
        p = p.replace("//", "/");
    }
    if !p.starts_with('/') {
        p = format!("/{p}");
    }
    if p.len() > 1 {
        p = p.trim_end_matches('/').to_string();
    }
    p
}

/// Deterministic fallback route extraction from source code when a service does not
/// publish an OpenAPI/Swagger JSON document. Covers Express, Fastify, NestJS, Axum,
/// Actix, Gin, Echo, FastAPI, Flask, and Django.
pub fn scan_source_routes(dir: &Path) -> Vec<(String, String)> {
    let mut prefix = String::new();
    let mut routes: BTreeSet<(String, String)> = BTreeSet::new();

    let prefix_pats = [
        Regex::new(r#"setGlobalPrefix\(\s*['"]([^'"]+)['"]"#).unwrap(),
        Regex::new(r#"\.use\(\s*['"](/api(?:/v\d+)?)['"]\s*,"#).unwrap(),
        Regex::new(r#"APIRouter\([^)]*prefix\s*=\s*['"]([^'"]+)['"]"#).unwrap(),
        Regex::new(r#"\.Group\(\s*['"](/api(?:/v\d+)?)['"]\s*\)"#).unwrap(),
    ];
    let expr_re = Regex::new(r#"\.(get|post|put|patch|delete|GET|POST|PUT|PATCH|DELETE|Get|Post|Put|Patch|Delete)\(\s*['"]([^'"]+)['"]"#).unwrap();
    let nest_ctrl = Regex::new(r#"@Controller\(\s*['"]([^'"]*)['"]"#).unwrap();
    let nest_m =
        Regex::new(r#"@(Get|Post|Put|Patch|Delete)\(\s*(?:['"]([^'"]*)['"])?\s*\)"#).unwrap();
    let spring_cls =
        Regex::new(r#"@RequestMapping\(\s*(?:(?:value|path)\s*=\s*)?['"]([^'"]*)['"]"#).unwrap();
    let spring_m = Regex::new(
        r#"@(Get|Post|Put|Patch|Delete)Mapping(?:\(\s*(?:(?:value|path)\s*=\s*)?['"]([^'"]*)['"])?"#,
    )
    .unwrap();
    let go_call_re = Regex::new(
        r#"\b([a-zA-Z_]\w*)\.([A-Z]\w*)\(\s*[a-zA-Z_]\w*\.Group\(\s*"(/[^"]*)"\s*\)\s*\)"#,
    )
    .unwrap();
    let go_func_re =
        Regex::new(r#"(?m)^func\s+([A-Z]\w*)\(\s*([a-zA-Z_]\w*)\s+\*gin\.RouterGroup\s*\)\s*\{"#)
            .unwrap();
    let axum_re = Regex::new(r#"\.route\(\s*"([^"]+)"\s*,\s*([^\n;]+)"#).unwrap();
    let axum_m = Regex::new(r"\b(get|post|put|patch|delete)\(").unwrap();
    let actix_re = Regex::new(r#"#\[(get|post|put|patch|delete)\(\s*"([^"]+)"\s*\)\]"#).unwrap();
    let py_re =
        Regex::new(r#"@[a-zA-Z0-9_]+\.(get|post|put|patch|delete)\(\s*['"]([^'"]+)['"]"#).unwrap();
    let flask_re = Regex::new(r#"@[a-zA-Z0-9_]+\.route\(\s*['"]([^'"]+)['"]"#).unwrap();
    let dj_re = Regex::new(r#"\b(?:url|re_path|path)\(\s*r?['"]([^'"]+)['"]"#).unwrap();

    let files: Vec<_> = walkdir::WalkDir::new(dir)
        .max_depth(6)
        .into_iter()
        .filter_entry(|e| {
            let n = e.file_name().to_string_lossy();
            !matches!(
                n.as_ref(),
                "node_modules"
                    | ".git"
                    | "target"
                    | "dist"
                    | "build"
                    | ".venv"
                    | "venv"
                    | "tests"
                    | "test"
                    | "__tests__"
                    | "vendor"
                    | "e2e"
            )
        })
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter(|e| {
            matches!(
                e.path().extension().and_then(|x| x.to_str()),
                Some("ts" | "js" | "rs" | "go" | "py" | "java" | "kt")
            )
        })
        .take(200)
        .collect();

    let chain_re = Regex::new(r#"\.route\(\s*['"]([^'"]+)['"]\s*\)"#).unwrap();
    let chain_m = Regex::new(r"\.(get|post|put|patch|delete)\s*\(").unwrap();
    let mounts = express_mounts(
        &files
            .iter()
            .map(|e| e.path().to_path_buf())
            .collect::<Vec<_>>(),
    );
    let mut go_mounts: BTreeMap<String, String> = BTreeMap::new(); // "pkg.Func" -> "/api/articles"
    for e in &files {
        if e.path().extension().and_then(|x| x.to_str()) != Some("go") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(e.path()) else {
            continue;
        };
        let gp = prefix_pats[3]
            .captures(&text)
            .map(|c| normalize_route_path(&c[1]))
            .unwrap_or_default();
        for c in go_call_re.captures_iter(&text) {
            let full = normalize_route_path(&format!("{gp}/{}", &c[3]));
            go_mounts.insert(format!("{}.{}", &c[1], &c[2]), full);
        }
    }

    // First pass: detect global API prefix.
    for e in &files {
        let Ok(text) = std::fs::read_to_string(e.path()) else {
            continue;
        };
        let head = if text.len() > 131_072 {
            &text[..text.floor_char_boundary(131_072)]
        } else {
            &text
        };
        for re in &prefix_pats {
            if let Some(c) = re.captures(head) {
                let p = normalize_route_path(&c[1]);
                if p != "/" && prefix.is_empty() {
                    prefix = p;
                }
            }
        }
    }

    for e in &files {
        let ext = e.path().extension().and_then(|x| x.to_str()).unwrap_or("");
        let Ok(text) = std::fs::read_to_string(e.path()) else {
            continue;
        };
        let body = if text.len() > 131_072 {
            &text[..text.floor_char_boundary(131_072)]
        } else {
            &text
        };
        let add = |routes: &mut BTreeSet<(String, String)>,
                   method: &str,
                   raw: &str,
                   apply_prefix: bool| {
            if raw.is_empty() || raw.contains('*') || raw.contains(' ') {
                return;
            }
            let p = normalize_route_path(raw);
            let full = if apply_prefix && !prefix.is_empty() && !p.starts_with(&prefix) {
                normalize_route_path(&format!("{prefix}/{p}"))
            } else {
                p
            };
            routes.insert((method.to_lowercase(), full));
        };
        match ext {
            "ts" | "js" => {
                if let Some(ctrl) = nest_ctrl.captures(body) {
                    let base = ctrl[1].to_string();
                    for c in nest_m.captures_iter(body) {
                        let sub = c.get(2).map(|m| m.as_str()).unwrap_or("");
                        let combined = format!("{base}/{sub}");
                        add(&mut routes, &c[1], &combined, true);
                    }
                } else {
                    let mount = mounts.get(e.path()).cloned().unwrap_or_default();
                    let at = |p: &str| normalize_route_path(&format!("{mount}/{p}"));
                    for c in expr_re.captures_iter(body) {
                        let path = &c[2];
                        if path.starts_with('/') {
                            add(&mut routes, &c[1], &at(path), mount.is_empty());
                        }
                    }
                    // router.route('/x').get(..).post(..)  up to the next .route( or ';'
                    for c in chain_re.captures_iter(body) {
                        let start = c.get(0).unwrap().end();
                        let rest = &body[start..];
                        let end = [rest.find(".route("), rest.find(';')]
                            .into_iter()
                            .flatten()
                            .min()
                            .unwrap_or(rest.len());
                        for m in chain_m.captures_iter(&rest[..end]) {
                            add(&mut routes, &m[1], &at(&c[1]), mount.is_empty());
                        }
                    }
                }
            }
            "rs" => {
                for c in axum_re.captures_iter(body) {
                    for m in axum_m.captures_iter(&c[2]) {
                        add(&mut routes, &m[1], &c[1], false);
                    }
                }
                for c in actix_re.captures_iter(body) {
                    add(&mut routes, &c[1], &c[2], false);
                }
            }
            "go" => {
                let pkg_name = e
                    .path()
                    .parent()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                let mut matched_fn = false;
                for c in go_func_re.captures_iter(body) {
                    let key = format!("{pkg_name}.{}", &c[1]);
                    let Some(base) = go_mounts.get(&key) else {
                        continue;
                    };
                    matched_fn = true;
                    let start = c.get(0).unwrap().end();
                    let fn_body = &body[start
                        ..body[start..]
                            .find("\n}")
                            .map(|i| start + i)
                            .unwrap_or(body.len())];
                    let r_re = Regex::new(&format!(
                        r#"\b{}\.(GET|POST|PUT|PATCH|DELETE)\(\s*"([^"]*)""#,
                        regex::escape(&c[2])
                    ))
                    .unwrap();
                    for rc in r_re.captures_iter(fn_body) {
                        let sub = &rc[2];
                        let full = normalize_route_path(&format!("{base}/{sub}"));
                        add(&mut routes, &rc[1], &full, false);
                    }
                }
                if !matched_fn {
                    for c in expr_re.captures_iter(body) {
                        if c[2].starts_with('/') {
                            add(&mut routes, &c[1], &c[2], !prefix.is_empty());
                        }
                    }
                }
            }
            "java" | "kt" => {
                if body.contains("Mapping") {
                    let base = spring_cls
                        .captures(body)
                        .map(|c| c[1].to_string())
                        .unwrap_or_default();
                    for c in spring_m.captures_iter(body) {
                        let sub = c.get(2).map(|m| m.as_str()).unwrap_or("");
                        let combined = format!("{base}/{sub}");
                        add(&mut routes, &c[1], &combined, false);
                    }
                }
            }
            "py" => {
                for c in py_re.captures_iter(body) {
                    add(&mut routes, &c[1], &c[2], true);
                }
                for c in flask_re.captures_iter(body) {
                    add(&mut routes, "get", &c[1], false);
                }
                if e.file_name() == "urls.py" {
                    for c in dj_re.captures_iter(body) {
                        if !c[1].contains("admin") {
                            add(&mut routes, "get", &c[1], false);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    routes.into_iter().collect()
}

/// Express sub-router mounts: `x.use('/prefix', var)` where `var = require('./file')`.
/// Returns each mounted file's full prefix chain (e.g. user.route.js -> /v1/users).
fn express_mounts(files: &[PathBuf]) -> BTreeMap<PathBuf, String> {
    let req_re = Regex::new(
        r#"(?:const|let|var)\s+([A-Za-z_$][\w$]*)\s*=\s*require\(\s*['"](\.[^'"]+)['"]\s*\)"#,
    )
    .unwrap();
    let imp_re = Regex::new(r#"import\s+([A-Za-z_$][\w$]*)\s+from\s+['"](\.[^'"]+)['"]"#).unwrap();
    let use_re =
        Regex::new(r#"\.use\(\s*['"](/[^'"]*)['"]\s*,\s*(?:[^,()]+,\s*)*([A-Za-z_$][\w$]*)\s*\)"#)
            .unwrap();
    let resolve = |from: &Path, rel: &str| -> Option<PathBuf> {
        let base = from.parent()?.join(rel);
        [
            base.clone(),
            PathBuf::from(format!("{}.js", base.display())),
            PathBuf::from(format!("{}.ts", base.display())),
            base.join("index.js"),
            base.join("index.ts"),
        ]
        .into_iter()
        .find(|p| p.is_file())
        .and_then(|p| p.canonicalize().ok())
    };
    // edges: parent file -> (prefix, child file)
    let mut edges: Vec<(PathBuf, String, PathBuf)> = vec![];
    for f in files {
        let Ok(text) = std::fs::read_to_string(f) else {
            continue;
        };
        let Ok(fc) = f.canonicalize() else { continue };
        let vars: BTreeMap<String, String> = req_re
            .captures_iter(&text)
            .chain(imp_re.captures_iter(&text))
            .map(|c| (c[1].to_string(), c[2].to_string()))
            .collect();
        for c in use_re.captures_iter(&text) {
            if let Some(child) = vars.get(&c[2]).and_then(|rel| resolve(f, rel)) {
                edges.push((fc.clone(), c[1].to_string(), child));
            }
        }
    }
    let mut out: BTreeMap<PathBuf, String> = BTreeMap::new();
    for f in files {
        let Ok(mut cur) = f.canonicalize() else {
            continue;
        };
        let mut chain: Vec<String> = vec![];
        for _ in 0..8 {
            match edges.iter().find(|(_, _, c)| *c == cur) {
                Some((parent, prefix, _)) => {
                    chain.push(prefix.clone());
                    cur = parent.clone();
                }
                None => break,
            }
        }
        if !chain.is_empty() {
            chain.reverse();
            out.insert(f.clone(), normalize_route_path(&chain.join("/")));
        }
    }
    out
}

fn synthetic_openapi(routes: &[(String, String)]) -> Value {
    let mut paths = serde_json::Map::new();
    for (method, path) in routes {
        let entry = paths.entry(path.clone()).or_insert_with(|| json!({}));
        entry[method] = json!({"responses": {"200": {"description": "discovered from source"}}});
    }
    json!({"openapi": "3.0.0", "paths": paths})
}

async fn discover_api(
    p: &Project,
    hub: &Hub,
    alb_port: u16,
    mail_port: u16,
    scenarios: &SharedScenarios,
    ids: &BTreeMap<String, i64>,
) {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let mut doc = Value::Null;
    let mut found_at = String::new();
    for path in [
        "/openapi.json",
        "/swagger.json",
        "/v3/api-docs",
        "/api-docs",
        "/api-docs-json",
        "/docs-json",
        "/api/openapi.json",
        "/api/v1/openapi.json",
        "/docs/openapi.json",
        "/apidoc/openapi.json",
        "/api-docs/openapi.json",
        "/api/swagger.json",
        "/swagger/v1/swagger.json",
    ] {
        if let Ok(r) = client
            .get(format!("http://127.0.0.1:{alb_port}{path}"))
            .send()
            .await
        {
            if r.status().is_success() {
                if let Ok(v) = r.json::<Value>().await {
                    if v.get("paths").is_some() {
                        doc = v;
                        found_at = path.into();
                        break;
                    }
                }
            }
        }
    }
    let from_source = if doc["paths"].as_object().is_none() {
        let mut all_routes = vec![];
        for s in &p.services {
            all_routes.extend(scan_source_routes(&s.path));
        }
        if !all_routes.is_empty() {
            doc = synthetic_openapi(&all_routes);
            found_at = "source-scan".into();
            true
        } else {
            false
        }
    } else {
        false
    };
    let Some(paths) = doc["paths"].as_object() else {
        hub.set_api(json!({"found": false, "done": true, "note": "no OpenAPI document or source routes found; add journeys in prodview.toml"}));
        return;
    };
    let global_auth = doc["security"].as_array().is_some_and(|a| !a.is_empty());
    let (mut public, mut auth, mut writes) = (vec![], vec![], 0usize);
    let mut total = 0usize;
    for (path, item) in paths {
        for (method, op) in item.as_object().into_iter().flatten() {
            if !["get", "post", "put", "patch", "delete"].contains(&method.as_str()) {
                continue;
            }
            total += 1;
            let needs_auth = op
                .get("security")
                .map(|s| s.as_array().is_some_and(|a| !a.is_empty()))
                .unwrap_or(global_auth);
            if method != "get" {
                writes += 1;
                continue;
            }
            // admin, ops and internal routes are not part of a visitor's browsing
            if path.contains("admin")
                || path.contains("/ops")
                || path.contains("internal")
                || path.contains("{*")
            {
                continue;
            }
            if needs_auth {
                auth.push(path.clone())
            } else {
                public.push(path.clone())
            }
        }
    }
    // fill {param} with an id that exists: {patient_id} → patients table
    let param = regex::Regex::new(r"\{([^}]+)\}").unwrap();
    let rand_tok = Regex::new(r"\{\{rand:(\d+):\d+\}\}").unwrap();
    let mut steps = vec![];
    for path in public.iter().take(24) {
        let mut ok = true;
        let filled = param
            .replace_all(path, |c: &regex::Captures| {
                let name = c[1].to_lowercase();
                let base = name
                    .trim_end_matches("_id")
                    .trim_end_matches("id")
                    .trim_end_matches('_');
                let table = ids
                    .keys()
                    .find(|t| singular(t) == base || *t == base || singular(t) == singular(base));
                match table.and_then(|t| ids.get(t)).filter(|n| **n > 0) {
                    Some(n) => format!("{{{{rand:1:{n}}}}}"),
                    None => {
                        ok = false;
                        String::new()
                    }
                }
            })
            .to_string();
        // keep only endpoints that really answer: the document can say "public"
        // while the code still demands a login (403/401)
        let probe_path = rand_tok.replace_all(&filled, "$1").to_string();
        let answers = ok
            && client
                .get(format!("http://127.0.0.1:{alb_port}{probe_path}"))
                .send()
                .await
                .map(|r| r.status().as_u16() < 400)
                .unwrap_or(false);
        if answers {
            steps.push(Step {
                name: Some(path.clone()),
                method: "GET".into(),
                path: filled,
                json: None,
                form: None,
                headers: Default::default(),
                save: Default::default(),
                expect: None,
                once: false,
                mailbox: None,
            });
        }
    }
    let mut api_card = json!({
        "found": true, "at": found_at, "from_source": from_source,
        "operations": total, "public_get": public.len(), "auth_get": auth.len(), "writes": writes,
        "auth_examples": auth.iter().take(8).collect::<Vec<_>>(),
        "done": false,
        "note": if auth.is_empty() { String::new() } else { format!("{} GET endpoint(s) need a login: add a journey with a login step in prodview.toml", auth.len()) },
    });
    if !steps.is_empty() {
        let n = steps.len();
        let sc = Scenario {
            name: "Auto: browse the public API".into(),
            weight: 1.0,
            think_ms: 500,
            vars: Default::default(),
            headers: Default::default(),
            steps,
            lists: Default::default(),
        };
        let mut list = scenarios.lock().unwrap();
        if !list.iter().any(|s| s.name == sc.name) {
            list.push(sc);
        }
        hub.phase(format!(
            "API: {total} operations via {found_at}; journey with {n} public endpoint(s) added"
        ));
    }
    // logged-in journey, inferred from the API and the database (Postgres or MySQL)
    if let Some((i, d)) = p
        .databases
        .iter()
        .enumerate()
        .find(|(_, d)| !d.engine.contains("mongo"))
        .or_else(|| p.databases.iter().enumerate().next())
    {
        let is_mysql = d.engine.contains("mysql");
        let names = Names {
            project: crate::runtime::slug(&p.name),
        };
        let ctx = crate::auth::Ctx {
            p,
            doc: &doc,
            container: names.db(&d.name),
            db: d.name.clone(),
            port: plan::db_port_for(&d.engine, i).to_string(),
            is_mysql,
            alb_port,
            mail_port: if p.mail { Some(mail_port) } else { None },
        };
        let login = match crate::auth::infer(&ctx).await {
            Some((sc, how)) => {
                hub.phase(format!("login inferred: {how}"));
                // journeys learned from logs run as signed-in users: same login in front
                {
                    let login: Vec<Step> = sc.steps.iter().filter(|s| s.once).cloned().collect();
                    let mut list = scenarios.lock().unwrap();
                    for f in list.iter_mut().filter(|s| s.name.starts_with("Flow ")) {
                        if f.steps.iter().any(|s| s.once) {
                            continue;
                        }
                        let mut steps = login.clone();
                        steps.append(&mut f.steps);
                        f.steps = steps;
                        f.lists.extend(sc.lists.clone());
                        f.vars.extend(sc.vars.clone());
                        f.headers.extend(sc.headers.clone());
                    }
                }
                let n = sc.steps.len();
                let name = sc.name.clone();
                let mut list = scenarios.lock().unwrap();
                list.retain(|s| s.name != name);
                list.push(sc);
                json!({"inferred": true, "how": how, "steps": n})
            }
            None => {
                json!({"inferred": false, "how": "no login operation could be inferred and no signing secret was found"})
            }
        };
        api_card["login"] = login;
    } else {
        api_card["login"] =
            json!({"inferred": false, "how": "no SQL database attached for user-account lookup"});
    }
    api_card["done"] = json!(true);
    hub.set_api(api_card);
    hub.set_scenarios_names(
        scenarios
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.name.clone())
            .collect(),
    );
}
