//! Builds a logged-in user journey with no hand-written config, by deterministic
//! inference over the app's OpenAPI/Swagger document (producer → consumer, the RESTler idea):
//!
//!   1. the login operation is the one whose response carries a token field (top-level or
//!      nested like `{user:{token}}` / `{data:{access_token}}`), or sets a session cookie;
//!   2. supports JSON, `application/x-www-form-urlencoded` (OAuth2 password flow), Swagger 2.0
//!      and OpenAPI 3.0/3.1;
//!   3. each input gets a source: an identity column from Postgres or MySQL (email, username,
//!      phone), a known password set on fake users (bcrypt, Django PBKDF2, or Argon2), or a
//!      code produced by an earlier response or read from the simulated mailbox;
//!   4. supports `Authorization: Bearer`, `Authorization: Token` (RealWorld), API keys, and
//!      session cookies; authenticated reads follow with `{id}` filled from list responses.
//!
//! When no login can be inferred but a signing secret is in the local env (e.g. `JWT_SECRET`,
//! `HMAC_KEY`), HS256 tokens are minted with claim shapes taken from the source code and
//! confirmed against a protected endpoint.

use crate::project::{Project, Scenario, Step};
use crate::runtime::{mysql_value, psql_value};
use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::Argon2;
use hmac::{Hmac, Mac};
use regex::Regex;
use serde_json::{json, Value};
use sha2::Sha256;
use std::collections::BTreeMap;
use std::time::Duration;

pub const TEST_PASSWORD: &str = "Prodview-Test-1";

fn resolve<'a>(doc: &'a Value, s: &'a Value) -> &'a Value {
    if let Some(r) = s.get("$ref").and_then(|r| r.as_str()) {
        let mut cur = doc;
        for part in r.trim_start_matches("#/").split('/') {
            cur = &cur[part];
        }
        return cur;
    }
    s
}

/// Property names of a schema (follows $ref, allOf, arrays of objects).
fn props(doc: &Value, s: &Value) -> Vec<(String, Value)> {
    let s = resolve(doc, s);
    let mut out = vec![];
    if let Some(all) = s.get("allOf").and_then(|a| a.as_array()) {
        for x in all {
            out.extend(props(doc, x));
        }
    }
    if let Some(p) = s.get("properties").and_then(|p| p.as_object()) {
        for (k, v) in p {
            out.push((k.clone(), resolve(doc, v).clone()));
        }
    }
    out
}

fn required(doc: &Value, s: &Value) -> Vec<String> {
    resolve(doc, s)
        .get("required")
        .and_then(|r| r.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Finds a token field at top level or one wrapper object deep (`user.token`, `data.access_token`).
fn find_token_path(doc: &Value, s: &Value) -> Option<String> {
    let fields = props(doc, s);
    for (k, _) in &fields {
        if is_token(k) {
            return Some(k.clone());
        }
    }
    for (k, v) in &fields {
        if v["type"] == "object" || v.get("properties").is_some() || v.get("$ref").is_some() {
            for (nk, _) in props(doc, v) {
                if is_token(&nk) {
                    return Some(format!("{k}.{nk}"));
                }
            }
        }
    }
    None
}

struct Op {
    method: String,
    path: String,
    req: Vec<(String, Value)>,
    req_required: Vec<String>,
    /// Wrapper key when the login body is nested (e.g. `Some("user")` for `{user:{email,password}}`).
    req_wrapper: Option<String>,
    is_form: bool,
    resp: Vec<(String, Value)>,
    token_path: Option<String>,
    resp_is_array: bool,
    secured: bool,
}

fn ops(doc: &Value) -> Vec<Op> {
    let global = doc["security"].as_array().is_some_and(|a| !a.is_empty());
    let mut out = vec![];
    for (path, item) in doc["paths"].as_object().into_iter().flatten() {
        for (method, op) in item.as_object().into_iter().flatten() {
            if !["get", "post", "put", "patch", "delete"].contains(&method.as_str()) {
                continue;
            }
            // OpenAPI 3 JSON, OpenAPI 3 form-urlencoded, or Swagger 2 body parameter
            let json_body = &op["requestBody"]["content"]["application/json"]["schema"];
            let form_body =
                &op["requestBody"]["content"]["application/x-www-form-urlencoded"]["schema"];
            let swagger_body = op["parameters"]
                .as_array()
                .and_then(|arr| arr.iter().find(|p| p["in"] == "body").map(|p| &p["schema"]));
            let (body, is_form) = if !json_body.is_null() {
                (json_body, false)
            } else if !form_body.is_null() {
                (form_body, true)
            } else if let Some(sb) = swagger_body {
                (sb, false)
            } else {
                (&Value::Null, false)
            };
            let mut req = if body.is_null() {
                vec![]
            } else {
                props(doc, body)
            };
            let mut req_required = if body.is_null() {
                vec![]
            } else {
                required(doc, body)
            };
            let mut req_wrapper = None;
            // Unwrap single wrapper object (`{ "user": { "email": ..., "password": ... } }`).
            if req.len() == 1 && !req.iter().any(|(n, _)| is_identity(n) || is_password(n)) {
                let (wk, wv) = req[0].clone();
                let inner = props(doc, &wv);
                if inner.iter().any(|(n, _)| is_identity(n) || is_password(n)) {
                    req_required = required(doc, &wv);
                    req = inner;
                    req_wrapper = Some(wk);
                }
            }
            let ok = op["responses"]
                .as_object()
                .and_then(|r| {
                    r.iter()
                        .find(|(c, _)| c.starts_with('2'))
                        .map(|(_, v)| v.clone())
                })
                .unwrap_or(Value::Null);
            let rs_raw = if !ok["content"]["application/json"]["schema"].is_null() {
                &ok["content"]["application/json"]["schema"]
            } else {
                &ok["schema"] // Swagger 2.0
            };
            let rs = resolve(doc, rs_raw);
            let token_path = find_token_path(doc, rs);
            let (resp, arr) = if rs["type"] == "array" {
                (props(doc, &rs["items"]), true)
            } else {
                (props(doc, rs), false)
            };
            out.push(Op {
                method: method.to_uppercase(),
                path: path.clone(),
                req,
                req_required,
                req_wrapper,
                is_form,
                resp,
                token_path,
                resp_is_array: arr,
                secured: op
                    .get("security")
                    .map(|s| s.as_array().is_some_and(|a| !a.is_empty()))
                    .unwrap_or(global),
            });
        }
    }
    out
}

fn is_token(n: &str) -> bool {
    Regex::new(r"(?i)^(access_?token|token|jwt|id_?token|auth_?token|bearer)$")
        .unwrap()
        .is_match(n)
}
fn is_identity(n: &str) -> bool {
    Regex::new(r"(?i)^(email|e_?mail|username|user_?name|login|phone|mobile|phone_?number)$")
        .unwrap()
        .is_match(n)
}
fn is_password(n: &str) -> bool {
    Regex::new(r"(?i)^(password|pass|passwd|pwd)$")
        .unwrap()
        .is_match(n)
}
fn is_code(n: &str) -> bool {
    Regex::new(r"(?i)(otp|code|pin)$").unwrap().is_match(n) && !n.to_lowercase().contains("country")
}
fn snake(n: &str) -> String {
    let mut o = String::new();
    for (i, c) in n.chars().enumerate() {
        if c.is_uppercase() && i > 0 {
            o.push('_');
        }
        o.push(c.to_ascii_lowercase());
    }
    o
}

/// Value for a non-identity body field from its schema (example, enum, default, type).
fn filler(s: &Value) -> Value {
    if let Some(e) = s.get("example") {
        return e.clone();
    }
    if let Some(e) = s["examples"].as_array().and_then(|a| a.first()) {
        return e.clone();
    }
    if let Some(e) = s["enum"].as_array().and_then(|a| a.first()) {
        return e.clone();
    }
    if let Some(d) = s.get("default") {
        return d.clone();
    }
    match s["type"].as_str() {
        Some("integer") | Some("number") => json!(1),
        Some("boolean") => json!(true),
        _ => json!("prodview"),
    }
}

/// Safe JSON-tree template substitution (avoids breaking JSON escaping on quotes/backslashes).
fn fill_json(v: &Value, vars: &BTreeMap<String, String>) -> Value {
    match v {
        Value::String(s) => {
            let mut out = s.clone();
            for (k, x) in vars {
                out = out.replace(&format!("{{{{{k}}}}}"), x);
            }
            Value::String(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(|x| fill_json(x, vars)).collect()),
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, x)| (k.clone(), fill_json(x, vars)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn fill_str(s: &str, vars: &BTreeMap<String, String>) -> String {
    let mut out = s.to_string();
    for (k, x) in vars {
        out = out.replace(&format!("{{{{{k}}}}}"), x);
    }
    out
}

pub struct Ctx<'a> {
    pub p: &'a Project,
    pub doc: &'a Value,
    pub container: String,
    pub db: String,
    pub port: String,
    pub is_mysql: bool,
    pub alb_port: u16,
    pub mail_port: Option<u16>,
}

impl Ctx<'_> {
    async fn db_value(&self, sql: &str) -> Result<String, anyhow::Error> {
        if self.is_mysql {
            mysql_value(&self.container, &self.db, &self.port, sql).await
        } else {
            psql_value(&self.container, &self.db, &self.port, sql).await
        }
    }
    async fn db_list(&self, sql: &str) -> Vec<String> {
        self.db_value(sql)
            .await
            .map(|s| {
                s.lines()
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    }
    fn quote_id(&self, s: &str) -> String {
        if self.is_mysql {
            format!("`{}`", s.replace('`', "``"))
        } else {
            format!("\"{}\"", s.replace('"', "\"\""))
        }
    }
}

/// Which table holds the app's users: the one with the identity column whose name
/// shows up most in the API paths (doctors → /doctors/me), else the largest one.
async fn identity_tables(c: &Ctx<'_>, column: &str) -> Vec<(String, String)> {
    let safe_col = column.to_lowercase().replace('\'', "");
    let mut rows: Vec<(String, String, i64)> = vec![];
    if c.is_mysql {
        let q = format!(
            "SELECT c.table_name, c.column_name, IFNULL(t.table_rows, 0) FROM information_schema.columns c \
             JOIN information_schema.tables t ON t.table_schema = c.table_schema AND t.table_name = c.table_name \
             WHERE c.table_schema = '{}' AND LOWER(c.column_name) = '{safe_col}'",
            c.db.replace('\'', "''")
        );
        for line in c.db_list(&q).await {
            let p: Vec<&str> = line.split('\t').collect();
            if p.len() >= 3 {
                rows.push((p[0].into(), p[1].into(), p[2].parse().unwrap_or(0)));
            }
        }
    } else {
        let q = format!(
            "SELECT coalesce(json_agg(json_build_object('t', c.table_name, 'col', c.column_name, 'n', s.n_live_tup)), '[]') FROM information_schema.columns c \
             JOIN pg_stat_user_tables s ON s.relname = c.table_name WHERE c.table_schema = 'public' AND lower(c.column_name) = '{safe_col}' AND s.n_live_tup > 0"
        );
        let v: Value = c
            .db_value(&q)
            .await
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(Value::Null);
        for x in v.as_array().into_iter().flatten() {
            rows.push((
                x["t"].as_str().unwrap_or("").to_string(),
                x["col"].as_str().unwrap_or("").to_string(),
                x["n"].as_i64().unwrap_or(0),
            ));
        }
    }
    let paths: String = c.doc["paths"]
        .as_object()
        .map(|m| m.keys().cloned().collect::<Vec<_>>().join(" "))
        .unwrap_or_default();
    rows.sort_by_key(|(t, _, n)| {
        let stem = t.trim_end_matches('s').to_string();
        std::cmp::Reverse((paths.matches(&format!("/{stem}")).count(), *n))
    });
    rows.into_iter().map(|(t, col, _)| (t, col)).collect()
}

/// Returns a logged-in journey and a one-line explanation of how it was derived.
pub async fn infer(c: &Ctx<'_>) -> Option<(Scenario, String)> {
    let all = ops(c.doc);
    // Primary: operations returning a token (top-level or nested).
    let mut logins: Vec<&Op> = all
        .iter()
        .filter(|o| o.method == "POST" && o.token_path.is_some())
        .collect();
    // Secondary: login-like POST routes without declared token schema (e.g. cookie auth or source-scan).
    let login_path_re = Regex::new(
        r"(?i)/(login|signin|sign-in|token|authenticate|auth/login|users/login|session)/?$",
    )
    .unwrap();
    for o in all
        .iter()
        .filter(|o| o.method == "POST" && o.token_path.is_none() && login_path_re.is_match(&o.path))
    {
        logins.push(o);
    }
    logins.sort_by_key(|o| {
        (
            o.token_path.is_none(),
            o.path.contains("admin") || o.path.contains("/ops"),
            o.req_required.len(),
        )
    });
    for login in logins {
        let Some(ident) = login
            .req
            .iter()
            .find(|(n, _)| is_identity(n))
            .map(|(n, _)| n.clone())
        else {
            continue;
        };
        for (table, column) in identity_tables(c, &snake(&ident)).await.into_iter().take(4) {
            if let Some((sc, how)) = from_login(c, &all, login, &table, &column).await {
                if let Some((sc, scheme_note)) = probe(c, sc).await {
                    return Some((sc, format!("{how}{scheme_note}")));
                }
            }
        }
    }
    if let Some(found) = registered(c, &all).await {
        return Some(found);
    }
    if let Some(found) = basic_auth(c, &all).await {
        return Some(found);
    }
    if let Some(found) = api_key_auth(c, &all).await {
        return Some(found);
    }
    minted(c, &all).await
}

/// Candidate `(username, password)` pairs from env vars, Spring `application.yml`/`.properties`
/// defaults (`${SECURITY_USER:user}`), and compose files for HTTP Basic Auth probing.
pub fn basic_auth_candidates(
    service_dir: &std::path::Path,
    env: &BTreeMap<String, String>,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut push_pair = |u: &str, p: &str| {
        if !u.is_empty() && !p.is_empty() && !out.iter().any(|(a, b)| a == u && b == p) {
            out.push((u.to_string(), p.to_string()));
        }
    };
    for (uk, pk) in [
        ("SECURITY_USER", "SECURITY_PASSWORD"),
        ("SPRING_SECURITY_USER_NAME", "SPRING_SECURITY_USER_PASSWORD"),
        ("BASIC_AUTH_USER", "BASIC_AUTH_PASSWORD"),
        ("BASIC_AUTH_USER", "BASIC_AUTH_PASS"),
        ("BASIC_AUTH_USERNAME", "BASIC_AUTH_PASSWORD"),
        ("API_USER", "API_PASSWORD"),
        ("ADMIN_USER", "ADMIN_PASSWORD"),
        ("ADMIN_USERNAME", "ADMIN_PASSWORD"),
    ] {
        if let (Some(u), Some(p)) = (env.get(uk), env.get(pk)) {
            push_pair(u.trim(), p.trim());
        }
    }
    // Parse Spring Boot defaults such as `name: ${SECURITY_USER:user}` / `password: ${SECURITY_PASSWORD:user}`.
    let name_re = Regex::new(r"(?m)^\s*(?:spring\.security\.user\.)?name\s*[:=]\s*(?:\$\{[^:}\s]+:([^}\s]+)\}|([A-Za-z0-9_.-]+))").unwrap();
    let pass_re = Regex::new(r"(?m)^\s*(?:spring\.security\.user\.)?password\s*[:=]\s*(?:\$\{[^:}\s]+:([^}\s]+)\}|([A-Za-z0-9_.!@#$%^-]+))").unwrap();
    for rel in [
        "src/main/resources/application.yml",
        "src/main/resources/application.yaml",
        "src/main/resources/application.properties",
    ] {
        let Ok(text) = std::fs::read_to_string(service_dir.join(rel)) else {
            continue;
        };
        if let Some(sec_pos) = text
            .find("security:")
            .or_else(|| text.find("spring.security.user."))
        {
            let win = &text[sec_pos..text.floor_char_boundary((sec_pos + 400).min(text.len()))];
            let u = name_re
                .captures(win)
                .and_then(|c| c.get(1).or(c.get(2)).map(|m| m.as_str().to_string()));
            let p = pass_re
                .captures(win)
                .and_then(|c| c.get(1).or(c.get(2)).map(|m| m.as_str().to_string()));
            if let (Some(u), Some(p)) = (u, p) {
                push_pair(&u, &p);
            }
        }
    }
    out
}

/// Infers HTTP Basic Auth when a GET endpoint returns 401 (`WWW-Authenticate: Basic`) and
/// a candidate credential from env/config gets 2xx on it.
async fn basic_auth(c: &Ctx<'_>, all: &[Op]) -> Option<(Scenario, String)> {
    let s = c.p.services.first()?;
    let mut env = s
        .env_file
        .as_ref()
        .map(|f| crate::runtime::read_env_file(&s.path.join(f)))
        .unwrap_or_default();
    env.extend(s.env.clone());
    let creds = basic_auth_candidates(&s.path, &env);
    if creds.is_empty() {
        return None;
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .ok()?;
    let get_paths: Vec<&Op> = all
        .iter()
        .filter(|o| o.method == "GET" && !o.path.contains('{'))
        .collect();
    for (user, pass) in creds {
        let header_val = format!("Basic {}", b64(format!("{user}:{pass}").as_bytes(), false));
        let mut verified = Vec::new();
        for op in &get_paths {
            let url = format!("http://127.0.0.1:{}{}", c.alb_port, op.path);
            let Ok(unauth) = client.get(&url).send().await else {
                continue;
            };
            if unauth.status().as_u16() != 401 {
                continue;
            }
            let is_basic = unauth
                .headers()
                .get(reqwest::header::WWW_AUTHENTICATE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|h| h.to_ascii_lowercase().contains("basic"));
            if !is_basic {
                continue;
            }
            if let Ok(ok) = client
                .get(&url)
                .header("Authorization", &header_val)
                .send()
                .await
            {
                if ok.status().is_success() {
                    verified.push(op.path.clone());
                }
            }
        }
        if !verified.is_empty() {
            let steps: Vec<Step> = verified
                .iter()
                .map(|path| Step {
                    name: Some(path.clone()),
                    method: "GET".into(),
                    path: path.clone(),
                    json: None,
                    form: None,
                    headers: Default::default(),
                    save: Default::default(),
                    expect: None,
                    once: false,
                    mailbox: None,
                })
                .collect();
            let first = verified[0].clone();
            let sc = Scenario {
                name: "Auto: Basic Auth user".into(),
                weight: 2.0,
                think_ms: 500,
                vars: Default::default(),
                headers: BTreeMap::from([("Authorization".into(), header_val)]),
                steps,
                lists: Default::default(),
            };
            return Some((
                sc,
                format!("HTTP Basic Auth confirmed for user '{user}' on {first}"),
            ));
        }
    }
    None
}

/// Infers API-key header auth from OpenAPI `securitySchemes` (`type: apiKey, in: header`)
/// using matching env vars (`X-API-Key` -> `X_API_KEY` / `API_KEY`).
async fn api_key_auth(c: &Ctx<'_>, all: &[Op]) -> Option<(Scenario, String)> {
    let s = c.p.services.first()?;
    let mut env = s
        .env_file
        .as_ref()
        .map(|f| crate::runtime::read_env_file(&s.path.join(f)))
        .unwrap_or_default();
    env.extend(s.env.clone());
    let mut header_name: Option<String> = None;
    for schemes in [
        c.doc["components"]["securitySchemes"].as_object(),
        c.doc["securityDefinitions"].as_object(),
    ]
    .into_iter()
    .flatten()
    {
        for sch in schemes.values() {
            if sch["type"]
                .as_str()
                .is_some_and(|t| t.eq_ignore_ascii_case("apikey"))
                && sch["in"]
                    .as_str()
                    .is_some_and(|i| i.eq_ignore_ascii_case("header"))
            {
                if let Some(n) = sch["name"].as_str() {
                    header_name = Some(n.to_string());
                    break;
                }
            }
        }
    }
    let hname = header_name?;
    let env_key = hname.to_uppercase().replace('-', "_");
    let secret = env
        .get(&env_key)
        .or_else(|| env.get("API_KEY"))
        .or_else(|| env.get("X_API_KEY"))
        .filter(|v| !v.is_empty())?
        .clone();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .ok()?;
    let mut verified = Vec::new();
    for op in all
        .iter()
        .filter(|o| o.method == "GET" && !o.path.contains('{'))
    {
        let url = format!("http://127.0.0.1:{}{}", c.alb_port, op.path);
        let Ok(unauth) = client.get(&url).send().await else {
            continue;
        };
        if !matches!(unauth.status().as_u16(), 401 | 403) {
            continue;
        }
        if let Ok(ok) = client.get(&url).header(&hname, &secret).send().await {
            if ok.status().is_success() {
                verified.push(op.path.clone());
            }
        }
    }
    if verified.is_empty() {
        return None;
    }
    let first = verified[0].clone();
    let steps = verified
        .into_iter()
        .map(|path| Step {
            name: Some(path.clone()),
            method: "GET".into(),
            path,
            json: None,
            form: None,
            headers: Default::default(),
            save: Default::default(),
            expect: None,
            once: false,
            mailbox: None,
        })
        .collect();
    let sc = Scenario {
        name: "Auto: API key client".into(),
        weight: 2.0,
        think_ms: 500,
        vars: Default::default(),
        headers: BTreeMap::from([(hname.clone(), secret)]),
        steps,
        lists: Default::default(),
    };
    Some((sc, format!("API key header '{hname}' confirmed on {first}")))
}

/// Dotted path to the first JWT-looking string in a response (e.g. `token.accessToken`).
fn jwt_path(v: &Value, prefix: &str) -> Option<String> {
    match v {
        Value::String(s) if s.split('.').count() == 3 && s.len() > 30 && !s.contains(' ') => {
            Some(prefix.trim_start_matches('.').to_string())
        }
        Value::Object(m) => m
            .iter()
            .find_map(|(k, x)| jwt_path(x, &format!("{prefix}.{k}"))),
        _ => None,
    }
}

/// No account to log in with (e.g. MongoDB, or an empty user table): sign up a pool of
/// test accounts through the app's own sign-up route, then log in as them.
async fn registered(c: &Ctx<'_>, all: &[Op]) -> Option<(Scenario, String)> {
    let signup_re = Regex::new(r"(?i)/(register|signup|sign-up|users)/?$").unwrap();
    let login_re =
        Regex::new(r"(?i)/(login|signin|sign-in|authenticate|token|session)/?$").unwrap();
    let mut signups: Vec<&Op> = all
        .iter()
        .filter(|o| o.method == "POST" && signup_re.is_match(&o.path) && !o.path.contains("admin"))
        .collect();
    signups.sort_by_key(|o| o.path.ends_with("/users"));
    let login = all
        .iter()
        .find(|o| o.method == "POST" && login_re.is_match(&o.path))?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .ok()?;
    let body = |o: &Op, email: &str| -> Value {
        let mut m = serde_json::Map::new();
        let known: Vec<String> = o.req.iter().map(|(n, _)| n.clone()).collect();
        let names = if known.is_empty() {
            vec!["email".to_string(), "password".into()]
        } else {
            known
        };
        for n in names {
            let v = if is_password(&n) {
                json!(TEST_PASSWORD)
            } else if n.to_lowercase().contains("email")
                || is_identity(&n) && !n.to_lowercase().contains("user")
            {
                json!(email)
            } else if n.to_lowercase().contains("user") {
                json!(email.split('@').next().unwrap_or("pvuser"))
            } else if n.to_lowercase().contains("name") {
                json!("Prodview Tester")
            } else {
                continue;
            };
            m.insert(n, v);
        }
        match &o.req_wrapper {
            Some(w) => json!({ w.clone(): Value::Object(m) }),
            None => Value::Object(m),
        }
    };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() % 100_000)
        .unwrap_or(0);
    let post = |path: &str, b: Value| {
        client
            .post(format!("http://127.0.0.1:{}{path}", c.alb_port))
            .header("cf-connecting-ip", "10.250.0.1")
            .json(&b)
            .send()
    };
    for signup in signups {
        let mut idents = vec![];
        for i in 0..20 {
            let email = format!("pv{stamp}x{i}@example.com");
            match post(&signup.path, body(signup, &email)).await {
                Ok(r) if r.status().is_success() => idents.push(email),
                _ => break,
            }
        }
        if idents.is_empty() {
            continue;
        }
        // find where the login response keeps its token
        let r = post(&login.path, body(login, &idents[0])).await.ok()?;
        if !r.status().is_success() {
            continue;
        }
        let v: Value = r.json().await.unwrap_or(Value::Null);
        let Some(token) = login.token_path.clone().or_else(|| jwt_path(&v, "")) else {
            continue;
        };
        let mut lb = body(login, "{{ident}}");
        let mut steps = vec![Step {
            name: Some("log in".into()),
            method: "POST".into(),
            path: login.path.clone(),
            json: Some(std::mem::take(&mut lb)),
            form: None,
            headers: Default::default(),
            save: BTreeMap::from([("token".to_string(), token.clone())]),
            expect: None,
            once: true,
            mailbox: None,
        }];
        steps.extend(authed_reads(all));
        let n = idents.len();
        let sc = Scenario {
            name: "Auto: signed-in user".into(),
            weight: 2.0,
            think_ms: 700,
            vars: BTreeMap::from([("ident".to_string(), "{{pick:idents}}".to_string())]),
            headers: auth_headers_from_spec(c.doc),
            steps,
            lists: BTreeMap::from([("idents".to_string(), idents)]),
        };
        let how = format!(
            "signed up {n} test accounts via POST {}; login = POST {} (returns {token})",
            signup.path, login.path
        );
        if let Some((sc, note)) = probe(c, sc).await {
            return Some((sc, format!("{how}{note}")));
        }
    }
    None
}

async fn from_login(
    c: &Ctx<'_>,
    all: &[Op],
    login: &Op,
    table: &str,
    column: &str,
) -> Option<(Scenario, String)> {
    let qt = c.quote_id(table);
    let qc = c.quote_id(column);
    // newest-first so auto journeys rarely collide with hand-written {{vu:1:N}} tests
    let mut idents = c
        .db_list(&format!(
            "SELECT {qc} FROM {qt} WHERE {qc} IS NOT NULL ORDER BY id DESC LIMIT 500"
        ))
        .await;
    if idents.is_empty() {
        idents = c
            .db_list(&format!(
                "SELECT {qc} FROM {qt} WHERE {qc} IS NOT NULL ORDER BY 1 DESC LIMIT 500"
            ))
            .await;
    }
    if idents.is_empty() {
        return None;
    }
    let token_field = login.token_path.clone();
    let mut steps = vec![];
    let mut how = vec![
        format!(
            "login = {} {} ({})",
            login.method,
            login.path,
            token_field
                .as_deref()
                .map(|f| format!("returns {f}"))
                .unwrap_or_else(|| "cookie/session".into())
        ),
        format!("users from {table}.{column} ({} found)", idents.len()),
    ];
    let mut body = serde_json::Map::new();
    let mut form_body = BTreeMap::new();
    for (name, schema) in &login.req {
        let v = if is_identity(name) {
            json!("{{ident}}")
        } else if is_password(name) {
            if !set_passwords(c, table).await {
                return None;
            }
            how.push(format!("password set on fake users in {table}"));
            json!(TEST_PASSWORD)
        } else if is_code(name) {
            let common = |a: &str, b: &str| {
                a.split('/')
                    .zip(b.split('/'))
                    .take_while(|(x, y)| x == y)
                    .count()
            };
            let sender = all
                .iter()
                .filter(|o| {
                    o.method == "POST"
                        && o.path != login.path
                        && o.req.iter().any(|(n, _)| is_identity(n))
                        && o.req_required.iter().all(|r| is_identity(r))
                        && o.token_path.is_none()
                })
                .max_by_key(|o| {
                    let words = |p: &str| {
                        p.split(|c: char| !c.is_ascii_alphanumeric())
                            .filter(|w| w.len() > 2)
                            .map(|w| w.to_lowercase())
                            .collect::<std::collections::BTreeSet<_>>()
                    };
                    (
                        common(&o.path, &login.path),
                        words(&o.path).intersection(&words(&login.path)).count(),
                    )
                })?;
            let mut sbody = serde_json::Map::new();
            sbody.insert(
                sender.req.iter().find(|(n, _)| is_identity(n))?.0.clone(),
                json!("{{ident}}"),
            );
            let mut save = BTreeMap::new();
            let mut step = Step {
                name: Some("request code".into()),
                method: "POST".into(),
                path: sender.path.clone(),
                json: Some(Value::Object(sbody)),
                form: None,
                headers: Default::default(),
                save: Default::default(),
                expect: None,
                once: true,
                mailbox: None,
            };
            if let Some((field, _)) = sender.resp.iter().find(|(n, _)| is_code(n)) {
                save.insert("code".to_string(), field.clone());
                step.save = save;
                steps.push(step);
                how.push(format!("code from {} response field {field}", sender.path));
            } else if c.mail_port.is_some() {
                steps.push(step);
                steps.push(Step {
                    name: Some("read code from email".into()),
                    method: "MAIL".into(),
                    path: String::new(),
                    json: None,
                    form: None,
                    headers: Default::default(),
                    save: BTreeMap::from([("code".to_string(), String::new())]),
                    expect: None,
                    once: true,
                    mailbox: Some(r"\b(\d{4,8})\b".into()),
                });
                how.push(format!("code read from the email {} sends", sender.path));
            } else {
                return None;
            }
            json!("{{code}}")
        } else if login.req_required.contains(name) {
            filler(schema)
        } else {
            continue;
        };
        if login.is_form {
            form_body.insert(
                name.clone(),
                v.as_str()
                    .map(String::from)
                    .unwrap_or_else(|| v.to_string()),
            );
        } else {
            body.insert(name.clone(), v);
        }
    }
    let save = token_field
        .as_ref()
        .map(|f| BTreeMap::from([("token".to_string(), f.clone())]))
        .unwrap_or_default();
    let payload_json = if login.is_form {
        None
    } else if let Some(w) = &login.req_wrapper {
        let mut outer = serde_json::Map::new();
        outer.insert(w.clone(), Value::Object(body));
        Some(Value::Object(outer))
    } else {
        Some(Value::Object(body))
    };
    steps.push(Step {
        name: Some("log in".into()),
        method: "POST".into(),
        path: login.path.clone(),
        json: payload_json,
        form: if login.is_form { Some(form_body) } else { None },
        headers: Default::default(),
        save,
        expect: None,
        once: true,
        mailbox: None,
    });
    steps.extend(authed_reads(all));
    let mut vars = BTreeMap::new();
    vars.insert("ident".to_string(), "{{pick:idents}}".to_string());
    let headers = if token_field.is_some() {
        auth_headers_from_spec(c.doc)
    } else {
        BTreeMap::new()
    };
    let sc = Scenario {
        name: "Auto: signed-in user".into(),
        weight: 2.0,
        think_ms: 700,
        vars,
        headers,
        steps,
        lists: BTreeMap::from([("idents".to_string(), idents)]),
    };
    Some((sc, how.join("; ")))
}

fn auth_headers_from_spec(doc: &Value) -> BTreeMap<String, String> {
    let schemes = doc["components"]["securitySchemes"]
        .as_object()
        .or_else(|| doc["securityDefinitions"].as_object());
    if let Some(map) = schemes {
        for (_, def) in map {
            if def["type"] == "apiKey" && def["in"] == "header" {
                if let Some(name) = def["name"].as_str() {
                    if !name.eq_ignore_ascii_case("authorization") {
                        return BTreeMap::from([(name.to_string(), "{{token}}".to_string())]);
                    }
                }
            }
        }
    }
    BTreeMap::from([("Authorization".into(), "Bearer {{token}}".into())])
}

/// Authenticated reads: list endpoints first, then detail endpoints fed by the list one level up.
fn authed_reads(all: &[Op]) -> Vec<Step> {
    let skip = |p: &str| {
        p.contains("admin")
            || p.contains("/ops")
            || p.contains("internal")
            || p.contains("/ws")
            || p.contains("{*")
            || p.contains("image")
            || p.contains("download")
    };
    let param = Regex::new(r"\{([^}]+)\}").unwrap();
    let mut steps = vec![];
    let mut saved: BTreeMap<String, String> = BTreeMap::new();
    let mut gets: Vec<&Op> = all
        .iter()
        .filter(|o| o.method == "GET" && o.secured && !skip(&o.path))
        .collect();
    if gets.is_empty() {
        gets = all
            .iter()
            .filter(|o| {
                o.method == "GET"
                    && !skip(&o.path)
                    && !o.path.contains("health")
                    && !o.path.contains("ping")
                    && !o.path.contains("explorer")
                    && !o.path.contains("openapi")
            })
            .collect();
        gets.sort_by_key(|o| (o.path.matches('/').count(), o.path.len()));
    }
    for o in gets.iter().filter(|o| !o.path.contains('{')).take(14) {
        let mut st = Step {
            name: Some(o.path.clone()),
            method: "GET".into(),
            path: o.path.clone(),
            json: None,
            form: None,
            headers: Default::default(),
            save: Default::default(),
            expect: None,
            once: false,
            mailbox: None,
        };
        if o.resp_is_array && o.resp.iter().any(|(n, _)| n == "id") {
            let var = format!("id_{}", o.path.trim_matches('/').replace(['/', '-'], "_"));
            st.save.insert(var.clone(), "0.id".into());
            saved.insert(o.path.trim_end_matches('/').to_string(), var);
        }
        steps.push(st);
    }
    for o in gets
        .iter()
        .filter(|o| o.path.matches('{').count() == 1)
        .take(6)
    {
        let parent = o
            .path
            .split("/{")
            .next()
            .unwrap_or("")
            .trim_end_matches('/')
            .to_string();
        if let Some(var) = saved.get(&parent) {
            let path = param
                .replace(&o.path, format!("{{{{{var}}}}}").as_str())
                .to_string();
            steps.push(Step {
                name: Some(o.path.clone()),
                method: "GET".into(),
                path,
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
    steps
}

fn argon2_hash(pw: &str) -> Option<String> {
    use sha2::Digest;
    let seed = format!(
        "{}:{}:prodview",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    );
    let raw = sha2::Sha256::digest(seed.as_bytes());
    let salt = SaltString::encode_b64(&raw[..16]).ok()?;
    Argon2::default()
        .hash_password(pw.as_bytes(), &salt)
        .ok()
        .map(|h| h.to_string())
}

/// Gives every fake user a known password, hashed the way the app already hashes them.
async fn set_passwords(c: &Ctx<'_>, table: &str) -> bool {
    let safe_table = table.replace('\'', "");
    let cols = if c.is_mysql {
        c.db_list(&format!(
            "SELECT column_name FROM information_schema.columns WHERE table_schema = '{}' AND table_name = '{safe_table}' \
             AND LOWER(column_name) REGEXP '^(hashed_)?pass(word)?(_hash|_digest)?$|^password_hash$|^encrypted_password$'",
            c.db.replace('\'', "''")
        )).await
    } else {
        c.db_list(&format!(
            "SELECT column_name FROM information_schema.columns WHERE table_schema = 'public' AND table_name = '{safe_table}' \
             AND column_name ~* '^(hashed_)?pass(word)?(_hash|_digest)?$|^password_hash$|^encrypted_password$'"
        )).await
    };
    let Some(col) = cols.first() else {
        return false;
    };
    let qt = c.quote_id(table);
    let qc = c.quote_id(col);
    let sample = c
        .db_list(&format!(
            "SELECT {qc} FROM {qt} WHERE {qc} LIKE '$%' OR {qc} LIKE 'pbkdf2%' LIMIT 1"
        ))
        .await;
    let hash = match sample.first().map(|s| s.as_str()) {
        Some(s) if s.starts_with("$argon2") => argon2_hash(TEST_PASSWORD),
        Some(s) if s.starts_with("$2") => bcrypt::hash(TEST_PASSWORD, 10).ok(),
        Some(s) if s.starts_with("pbkdf2_sha256$") => Some(django_pbkdf2(TEST_PASSWORD)),
        // no sample to copy the scheme from: bcrypt is the most common default
        None => bcrypt::hash(TEST_PASSWORD, 10).ok(),
        _ => None,
    };
    let Some(hash) = hash else { return false };
    c.db_value(&format!(
        "UPDATE {qt} SET {qc} = '{}'",
        hash.replace('\'', "''")
    ))
    .await
    .is_ok()
}

fn django_pbkdf2(pw: &str) -> String {
    let (salt, iters) = ("prodviewsalt", 600_000u32);
    let mut mac = Hmac::<Sha256>::new_from_slice(pw.as_bytes()).unwrap();
    mac.update(salt.as_bytes());
    mac.update(&1u32.to_be_bytes());
    let mut u = mac.finalize().into_bytes().to_vec();
    let mut t = u.clone();
    for _ in 1..iters {
        let mut m = Hmac::<Sha256>::new_from_slice(pw.as_bytes()).unwrap();
        m.update(&u);
        u = m.finalize().into_bytes().to_vec();
        for (a, b) in t.iter_mut().zip(&u) {
            *a ^= b;
        }
    }
    format!("pbkdf2_sha256${iters}${salt}${}", b64(&t, false))
}

fn b64(data: &[u8], url: bool) -> String {
    let abc = if url {
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"
    } else {
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
    };
    let mut o = String::new();
    for ch in data.chunks(3) {
        let n = (ch[0] as u32) << 16
            | (*ch.get(1).unwrap_or(&0) as u32) << 8
            | *ch.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= ch.len() {
                o.push(abc[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else if !url {
                o.push('=');
            }
        }
    }
    o
}

fn hs256(secret: &str, claims: &Value) -> String {
    let head = b64(br#"{"alg":"HS256","typ":"JWT"}"#, true);
    let body = b64(claims.to_string().as_bytes(), true);
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(format!("{head}.{body}").as_bytes());
    format!("{head}.{body}.{}", b64(&mac.finalize().into_bytes(), true))
}

const SECRET_ENV_KEYS: &[&str] = &[
    "JWT_SECRET",
    "JWT_SECRET_KEY",
    "JWT_SIGNING_KEY",
    "SECRET_KEY",
    "HMAC_KEY",
    "TOKEN_SECRET",
    "TOKEN_SECRET_KEY",
    "AUTH_SECRET",
    "ACCESS_TOKEN_SECRET",
    "SESSION_SECRET",
    "APP_SECRET",
    "NEXTAUTH_SECRET",
];

/// Fallback: sign HS256 tokens with the app's own secret from the local env (or synthesized sample secret).
async fn minted(c: &Ctx<'_>, all: &[Op]) -> Option<(Scenario, String)> {
    let s = c.p.services.first()?;
    let mut env = s
        .env_file
        .as_ref()
        .map(|f| crate::runtime::read_env_file(&s.path.join(f)))
        .unwrap_or_default();
    env.extend(s.env.clone());
    // Mirror provision::service_env deterministic sample secret fallback
    for key in &c.p.analysis.sample_secret_keys {
        if env.get(key).is_none_or(|v| v.is_empty()) {
            use sha2::Digest;
            let digest =
                sha2::Sha256::digest(format!("prodview-sim-only:{}:{key}", c.p.name).as_bytes());
            env.insert(key.clone(), hex::encode(digest));
        }
    }
    let (key, secret) = SECRET_ENV_KEYS.iter().find_map(|k| {
        env.get(*k)
            .filter(|v| !v.is_empty())
            .map(|v| (k.to_string(), v.clone()))
    })?;
    if env.get("JWT_ALGORITHM").is_some_and(|a| a != "HS256") {
        return None;
    }
    let lit = Regex::new(r#"["']([a-z_]+)["']\s*:\s*["']([A-Za-z_]+)["']"#).unwrap();
    let mut candidates: Vec<serde_json::Map<String, Value>> = vec![serde_json::Map::new()];
    for e in walkdir::WalkDir::new(&s.path)
        .max_depth(6)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        let p = e.path();
        if p.components().any(|c| {
            matches!(
                c.as_os_str().to_str(),
                Some("node_modules" | ".venv" | "target" | ".git")
            )
        }) {
            continue;
        }
        if !matches!(
            p.extension().and_then(|x| x.to_str()),
            Some("py" | "ts" | "js" | "go" | "rs")
        ) {
            continue;
        }
        let text = std::fs::read_to_string(p).unwrap_or_default();
        for (i, _) in text
            .match_indices("\"sub\"")
            .chain(text.match_indices("'sub'"))
        {
            let end = text.floor_char_boundary((i + 300).min(text.len()));
            let window = &text[i..end];
            let mut set = serde_json::Map::new();
            for cap in lit.captures_iter(window) {
                if !["sub", "type", "typ", "alg"].contains(&&cap[1]) {
                    set.insert(cap[1].to_string(), json!(cap[2].to_string()));
                }
            }
            if !candidates.contains(&set) {
                candidates.push(set);
            }
        }
    }
    let me_re = Regex::new(r"/(me|profile|current|whoami|account|user)/?$").unwrap();
    let target = all
        .iter()
        .find(|o| {
            o.method == "GET" && o.secured && !o.path.contains('{') && me_re.is_match(&o.path)
        })
        .or_else(|| {
            all.iter()
                .find(|o| o.method == "GET" && !o.path.contains('{') && me_re.is_match(&o.path))
        })
        .or_else(|| {
            all.iter()
                .find(|o| o.method == "GET" && o.secured && !o.path.contains('{'))
        })?;
    let stem = target
        .path
        .trim_matches('/')
        .split('/')
        .next()
        .unwrap_or("")
        .to_string();
    let mut ids = c
        .db_list(&format!(
            "SELECT id FROM {} ORDER BY id DESC LIMIT 300",
            c.quote_id(&stem)
        ))
        .await;
    if ids.is_empty() {
        for tbl in ["users", "user", "accounts", "members"] {
            ids = c
                .db_list(&format!(
                    "SELECT id FROM {} ORDER BY id DESC LIMIT 300",
                    c.quote_id(tbl)
                ))
                .await;
            if !ids.is_empty() {
                break;
            }
        }
    }
    let first = ids.first()?.clone();
    let exp = chrono::Utc::now().timestamp() + 24 * 3600;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .ok()?;
    let shapes = [json!(first), json!(first.parse::<i64>().unwrap_or(0))];
    for extra in candidates.iter().rev() {
        for sub in shapes.iter() {
            for scheme in ["Bearer", "Token"] {
                let mut claims = extra.clone();
                claims.insert("sub".into(), sub.clone());
                claims.insert("exp".into(), json!(exp));
                claims.insert("iat".into(), json!(exp - 24 * 3600));
                claims.insert("jti".into(), json!("prodview"));
                let tok = hs256(&secret, &Value::Object(claims.clone()));
                let ok = client
                    .get(format!("http://127.0.0.1:{}{}", c.alb_port, target.path))
                    .header("Authorization", format!("{scheme} {tok}"))
                    .send()
                    .await
                    .map(|r| r.status().is_success())
                    .unwrap_or(false);
                if ok {
                    let tokens: Vec<String> = ids
                        .iter()
                        .map(|id| {
                            let mut cl = claims.clone();
                            cl.insert(
                                "sub".into(),
                                if sub.is_string() {
                                    json!(id)
                                } else {
                                    json!(id.parse::<i64>().unwrap_or(0))
                                },
                            );
                            hs256(&secret, &Value::Object(cl))
                        })
                        .collect();
                    let mut steps = vec![Step {
                        name: Some(target.path.clone()),
                        method: "GET".into(),
                        path: target.path.clone(),
                        json: None,
                        form: None,
                        headers: Default::default(),
                        save: Default::default(),
                        expect: None,
                        once: false,
                        mailbox: None,
                    }];
                    steps.extend(
                        authed_reads(all)
                            .into_iter()
                            .filter(|s| s.path != target.path),
                    );
                    let sc = Scenario {
                        name: "Auto: signed-in user (minted tokens)".into(),
                        weight: 2.0,
                        think_ms: 700,
                        vars: BTreeMap::from([(
                            "token".to_string(),
                            "{{pick:tokens}}".to_string(),
                        )]),
                        headers: BTreeMap::from([(
                            "Authorization".into(),
                            format!("{scheme} {{{{token}}}}"),
                        )]),
                        steps,
                        lists: BTreeMap::from([("tokens".to_string(), tokens)]),
                    };
                    let claim_keys: Vec<String> = claims.keys().cloned().collect();
                    return Some((
                        sc,
                        format!(
                            "tokens signed with {key} (HS256, {scheme}), claims {} confirmed on {}",
                            claim_keys.join(", "),
                            target.path
                        ),
                    ));
                }
            }
        }
    }
    None
}

/// Runs the inferred journey once as a real user: login must return a token or session
/// cookie, and only reads that user may really make (status < 400) are kept.
async fn probe(c: &Ctx<'_>, mut sc: Scenario) -> Option<(Scenario, String)> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .ok()?;
    let ident = sc
        .lists
        .get("idents")
        .and_then(|l| l.first())
        .cloned()
        .unwrap_or_default();
    let mut vars: BTreeMap<String, String> = BTreeMap::from([("ident".to_string(), ident.clone())]);
    let mut cookies: Vec<String> = vec![];

    for st in sc.steps.iter().filter(|s| s.once) {
        if let Some(rx) = &st.mailbox {
            let port = c.mail_port?;
            let base = format!("http://127.0.0.1:{port}");
            let mut got = None;
            for _ in 0..20 {
                if let Ok(v) = client
                    .get(format!(
                        "{base}/api/v1/search?query={}&limit=1",
                        crate::aws::enc(&format!("to:\"{ident}\""))
                    ))
                    .send()
                    .await
                {
                    if let Ok(v) = v.json::<Value>().await {
                        if let Some(id) = v["messages"][0]["ID"].as_str() {
                            if let Ok(m) = client
                                .get(format!("{base}/api/v1/message/{id}"))
                                .send()
                                .await
                            {
                                let m: Value = m.json().await.unwrap_or(Value::Null);
                                let text = format!(
                                    "{} {}",
                                    m["Subject"].as_str().unwrap_or(""),
                                    m["Text"].as_str().unwrap_or("")
                                );
                                got = Regex::new(rx).ok().and_then(|r| {
                                    r.captures(&text).and_then(|c| {
                                        c.get(1).or(c.get(0)).map(|x| x.as_str().to_string())
                                    })
                                });
                                if got.is_some() {
                                    break;
                                }
                            }
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            match got {
                Some(v) => {
                    for k in st.save.keys() {
                        vars.insert(k.clone(), v.clone());
                    }
                }
                None => return None,
            }
            continue;
        }
        let mut req = client
            .request(
                st.method.parse().unwrap_or(reqwest::Method::POST),
                format!("http://127.0.0.1:{}{}", c.alb_port, st.path),
            )
            .header("cf-connecting-ip", "10.250.0.1")
            .header("x-forwarded-for", "10.250.0.1");
        if let Some(form) = &st.form {
            let pairs: Vec<(String, String)> = form
                .iter()
                .map(|(k, v)| (k.clone(), fill_str(v, &vars)))
                .collect();
            req = req.form(&pairs);
        } else if let Some(b) = &st.json {
            req = req.json(&fill_json(b, &vars));
        }
        let Ok(r) = req.send().await else { return None };
        if !r.status().is_success() {
            return None;
        }
        for sck in r.headers().get_all(reqwest::header::SET_COOKIE) {
            if let Ok(s) = sck.to_str() {
                if let Some(pair) = s.split(';').next() {
                    cookies.push(pair.trim().to_string());
                }
            }
        }
        let v: Value = r.json().await.unwrap_or(Value::Null);
        for (k, path) in &st.save {
            match path.split('.').try_fold(&v, |cur, part| cur.get(part)) {
                Some(Value::String(s)) => {
                    vars.insert(k.clone(), s.clone());
                }
                Some(other) if !other.is_null() => {
                    vars.insert(k.clone(), other.to_string());
                }
                _ => return None,
            }
        }
    }
    let has_token = vars.contains_key("token");
    if !has_token && cookies.is_empty() {
        return None;
    }
    let cookie_hdr = cookies.join("; ");
    let mut use_token_scheme = false;
    let mut scheme_note = String::new();
    let mut keep = vec![];
    let mut probe_reads_ok = 0usize;
    let var_re = Regex::new(r"\{\{([A-Za-z0-9_]+)\}\}").unwrap();
    for st in sc.steps.drain(..) {
        if st.once {
            keep.push(st);
            continue;
        }
        let mut path = st.path.clone();
        let mut missing = false;
        for cap in var_re.captures_iter(&st.path) {
            match vars.get(&cap[1]) {
                Some(v) => path = path.replace(&cap[0], v),
                None => missing = true,
            }
        }
        if missing {
            continue;
        }
        let send_probe = |tok_scheme: bool| {
            let mut req = client
                .get(format!("http://127.0.0.1:{}{path}", c.alb_port))
                .header("cf-connecting-ip", "10.250.0.1")
                .header("x-forwarded-for", "10.250.0.1");
            if !cookie_hdr.is_empty() {
                req = req.header("cookie", &cookie_hdr);
            }
            if has_token {
                for (hk, hv) in &sc.headers {
                    let mut val = hv.replace("{{token}}", &vars["token"]);
                    if tok_scheme && hk.eq_ignore_ascii_case("authorization") {
                        val = val.replacen("Bearer ", "Token ", 1);
                    }
                    req = req.header(hk.as_str(), val);
                }
            }
            req.send()
        };
        let Ok(mut r) = send_probe(use_token_scheme).await else {
            continue;
        };
        // Auto-switch Bearer -> Token (RealWorld Conduit convention) on first 401.
        if r.status().as_u16() == 401 && has_token && !use_token_scheme && probe_reads_ok == 0 {
            if let Ok(r2) = send_probe(true).await {
                if r2.status().is_success() {
                    use_token_scheme = true;
                    if let Some(auth) = sc.headers.get_mut("Authorization") {
                        *auth = "Token {{token}}".into();
                    }
                    scheme_note = " (Authorization: Token)".into();
                    r = r2;
                }
            }
        }
        if r.status().as_u16() >= 400 {
            continue;
        }
        probe_reads_ok += 1;
        let v: Value = r.json().await.unwrap_or(Value::Null);
        for (k, p) in &st.save {
            if let Some(x) = p
                .split('.')
                .try_fold(&v, |cur, part| match part.parse::<usize>() {
                    Ok(i) => cur.get(i),
                    _ => cur.get(part),
                })
            {
                if !x.is_null() {
                    vars.insert(
                        k.clone(),
                        x.as_str()
                            .map(String::from)
                            .unwrap_or_else(|| x.to_string()),
                    );
                }
            }
        }
        keep.push(st);
    }
    if !has_token && probe_reads_ok == 0 {
        return None;
    }
    sc.steps = keep;
    Some((sc, scheme_note))
}

#[cfg(test)]
pub fn hs256_for_tests(secret: &str, claims_json: &str) -> String {
    let head = b64(br#"{"alg":"HS256","typ":"JWT"}"#, true);
    let body = b64(claims_json.as_bytes(), true);
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(format!("{head}.{body}").as_bytes());
    format!("{head}.{body}.{}", b64(&mac.finalize().into_bytes(), true))
}

#[cfg(test)]
pub type ParsedOp = (String, String, Option<String>, Option<String>, bool);

#[cfg(test)]
pub fn parse_ops_for_tests(doc: &Value) -> Vec<ParsedOp> {
    ops(doc)
        .into_iter()
        .map(|o| (o.method, o.path, o.req_wrapper, o.token_path, o.is_form))
        .collect()
}

#[cfg(test)]
pub fn fill_json_for_tests(v: &Value, vars: &BTreeMap<String, String>) -> Value {
    fill_json(v, vars)
}
