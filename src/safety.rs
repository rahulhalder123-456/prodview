//! Safety guard: the simulation must never touch a real system.
//!
//! Before any container starts, every service's final environment (and the env baked
//! into its image) is checked:
//!   * connection strings to databases, caches, brokers and SMTP servers must point only
//!     at the simulation (every host of a multi-host URL, `?host=`, `?hostaddr=`, JDBC `;serverName=`
//!     included); otherwise refused;
//!   * live credentials (AWS keys, Stripe/Razorpay live keys, SendGrid, Slack, GitHub,
//!     GitLab, Twilio, OpenAI, Anthropic, Google AI, npm, PyPI, HuggingFace) are blanked,
//!     unless the value is exactly the one the simulation set;
//!   * `AWS_ENDPOINT_URL*` must be local; other non-local http(s)/ws(s)/grpc(s) endpoints
//!     (including embedded URLs inside compound values) are reported.
//!
//! `--allow-external` overrides the refusal for people who really mean it.

use regex::Regex;
use std::collections::BTreeMap;
use std::sync::OnceLock;

#[derive(Debug, Default, PartialEq)]
pub struct Verdict {
    /// keys whose values point a datastore or mail server at a real host: the run is refused
    pub refused: Vec<(String, String)>,
    /// keys blanked because they hold live credentials
    pub blanked: Vec<String>,
    /// keys pointing at non-local http(s)/ws(s)/grpc(s) endpoints (warned; blocked by egress isolation)
    pub warned: Vec<(String, String)>,
}

const LOCAL: &[&str] = &[
    "127.0.0.1",
    "localhost",
    "0.0.0.0",
    "::1",
    "host.docker.internal",
];
/// Reserved names that can never be a real server (RFC 2606 / 6761).
const RESERVED_TLDS: &[&str] = &["test", "localhost", "invalid", "example"];
const RESERVED_DOMAINS: &[&str] = &["example.com", "example.org", "example.net"];

/// Strips an optional `:port` while preserving bracketed (`[::1]:5432`) and bare (`::1`) IPv6.
fn strip_port(hp: &str) -> String {
    let s = hp.trim();
    if let Some(rest) = s.strip_prefix('[') {
        return rest.split(']').next().unwrap_or("").to_string();
    }
    // Multiple colons means a bare IPv6 literal without brackets.
    if s.bytes().filter(|&b| b == b':').count() > 1 {
        return s.to_string();
    }
    s.split(':').next().unwrap_or("").to_string()
}

/// Extracts URL-like substrings from compound values such as `partner=https://api.foo.com/cb`.
/// Preserves commas inside multi-host datastore URLs (`mongodb://a:27017,b:27017/app`).
pub fn embedded_urls(v: &str) -> Vec<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re =
        RE.get_or_init(|| Regex::new(r"(?i)\b(?:jdbc:)?[a-z][a-z0-9+.-]*://[^\s;'\x22]+").unwrap());
    re.find_iter(v).map(|m| m.as_str().to_string()).collect()
}

/// Strips matching surrounding single or double quotes.
fn unquote(v: &str) -> &str {
    let s = v.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

/// Every host named in a URL: all hosts of a multi-host authority, plus `?host=`,
/// `?hostaddr=`, `?hosts=`, `?server=`, and JDBC `;serverName=` / `;host=` parameters.
pub fn hosts_of(v: &str) -> Vec<String> {
    let v = unquote(v).to_lowercase();
    let v = v.strip_prefix("jdbc:").unwrap_or(&v).to_string();
    let Some(rest) = v.split("://").nth(1) else {
        return vec![];
    };
    let (auth_and_path, query) = match rest.split_once('?') {
        Some((a, q)) => (a, q),
        None => (rest, ""),
    };
    let (auth_and_path, semi_params) = match auth_and_path.split_once(';') {
        Some((a, s)) => (a, s),
        None => (auth_and_path, ""),
    };
    let auth = auth_and_path.split('/').next().unwrap_or("");
    let hostlist = auth.rsplit('@').next().unwrap_or("");
    let mut out: Vec<String> = hostlist.split(',').map(strip_port).collect();
    for kv in query.split('&').chain(semi_params.split(';')) {
        let kv = kv.trim();
        for key in [
            "host=",
            "hostaddr=",
            "hosts=",
            "hostname=",
            "server=",
            "servername=",
        ] {
            if let Some(h) = kv.strip_prefix(key) {
                for part in h.split(',') {
                    out.push(strip_port(part));
                }
            }
        }
    }
    out
}

/// Exact local names or reserved TLDs/domains, matched on whole labels.
pub fn is_local_host(h: &str) -> bool {
    let h = h.trim().trim_end_matches('.').to_lowercase();
    if h.is_empty() || LOCAL.contains(&h.as_str()) {
        return true;
    }
    if h.contains('%') || h.contains(' ') {
        return false;
    }
    if let Ok(ip) = h.parse::<std::net::Ipv4Addr>() {
        return ip.is_loopback() || ip.is_unspecified();
    }
    if let Ok(ip) = h.parse::<std::net::Ipv6Addr>() {
        return ip.is_loopback() || ip.is_unspecified();
    }
    let tld = h.rsplit('.').next().unwrap_or("");
    RESERVED_TLDS.contains(&tld)
        || RESERVED_DOMAINS
            .iter()
            .any(|d| h == *d || h.ends_with(&format!(".{d}")))
}

/// Live-credential shapes that would let a simulation spend money or send things.
pub fn is_live_secret(v: &str) -> bool {
    let v = unquote(v);
    if v.is_empty() || v.contains(char::is_whitespace) {
        return false;
    }
    let prefixes = [
        "sk_live_",
        "rk_live_",
        "pk_live_",
        "rzp_live_",
        "AKIA",
        "ASIA",
        "SG.",
        "xoxb-",
        "xoxp-",
        "xoxa-",
        "xoxr-",
        "ghp_",
        "gho_",
        "ghs_",
        "ghu_",
        "github_pat_",
        "glpat-",
        "sk-proj-",
        "sk-ant-",
        "sk-svcacct-",
        "npm_",
        "pypi-",
        "hf_",
    ];
    if prefixes
        .iter()
        .any(|p| v.starts_with(p) && v.len() > p.len() + 8)
    {
        return true;
    }
    let long_prefixes = [
        "sk-or-v1-",
        "gsk_",
        "xai-",
        "whsec_",
        "dop_v1_",
        "pcsk_",
        "re_",
    ];
    if long_prefixes
        .iter()
        .any(|p| v.starts_with(p) && v.len() >= p.len() + 16)
    {
        return true;
    }
    if v.starts_with("AIza")
        && v.len() >= 35
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return true;
    }
    // Legacy OpenAI-style sk-<48> keys (skip obvious placeholders / test prefixes).
    if v.starts_with("sk-") && v.len() >= 40 {
        let low = v.to_lowercase();
        if ![
            "sk-test",
            "sk-dev",
            "sk-local",
            "sk-fake",
            "sk-mock",
            "sk-example",
            "sk-dummy",
        ]
        .iter()
        .any(|p| low.starts_with(p))
        {
            return true;
        }
    }
    // Twilio Account SID.
    v.starts_with("AC") && v.len() == 34 && v[2..].chars().all(|c| c.is_ascii_hexdigit())
}

const DATASTORE_SCHEMES: &[&str] = &[
    "postgres",
    "postgresql",
    "pg",
    "psql",
    "mysql",
    "mysql2",
    "mariadb",
    "mongodb",
    "redis",
    "rediss",
    "valkey",
    "amqp",
    "amqps",
    "kafka",
    "nats",
    "sqlserver",
    "mssql",
    "oracle",
    "cassandra",
    "couchbase",
    "neo4j",
    "bolt",
    "clickhouse",
    "cockroachdb",
    "memcached",
    "elasticsearch",
    "opensearch",
    "solr",
    "influxdb",
    "influxdbs",
    "timescaledb",
    "db2",
    "redshift",
    "snowflake",
    "smtp",
    "smtps",
];
const SPLIT_PREFIXES: &[&str] = &[
    "DB",
    "DATABASE",
    "PG",
    "POSTGRES",
    "POSTGRESQL",
    "MYSQL",
    "MARIADB",
    "MSSQL",
    "SQLSERVER",
    "MONGO",
    "MONGODB",
    "REDIS",
    "VALKEY",
    "CACHE",
    "AMQP",
    "RABBIT",
    "RABBITMQ",
    "KAFKA",
    "BROKER",
    "ELASTIC",
    "ELASTICSEARCH",
    "OPENSEARCH",
    "ES",
    "SOLR",
    "NEO4J",
    "CASSANDRA",
    "COUCHBASE",
    "INFLUX",
    "INFLUXDB",
    "TIMESCALEDB",
    "MEMCACHE",
    "MEMCACHED",
    "CLICKHOUSE",
    "SMTP",
    "EMAIL",
    "MAIL",
    "MAILER",
];
const SPLIT_SUFFIXES: &[&str] = &[
    "_HOST",
    "_HOSTNAME",
    "_SERVER",
    "_ADDR",
    "_ADDRESS",
    "_ENDPOINT",
    "_BROKERS",
    "_NODES",
    "_BOOTSTRAP_SERVERS",
];
const MAIL_PREFIXES: &[&str] = &["SMTP_", "EMAIL_", "MAIL_", "MAILER_"];
const MAIL_HOST_SUFFIXES: &[&str] = &["_HOST", "_HOSTNAME", "_SERVER", "_ADDR", "_ADDRESS"];
const WARN_SCHEMES: &[&str] = &["http", "https", "ws", "wss", "grpc", "grpcs"];

/// True for values shaped like an email address (`local@domain.tld`), never a server host.
pub fn is_email_address(v: &str) -> bool {
    let s = v.trim();
    if s.is_empty() || s.contains("://") || s.chars().any(char::is_whitespace) {
        return false;
    }
    let Some((local, domain)) = s.split_once('@') else {
        return false;
    };
    if local.is_empty() || domain.contains('@') || !domain.contains('.') {
        return false;
    }
    let ok_domain = domain
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
    let tld = domain.rsplit('.').next().unwrap_or("");
    ok_domain
        && !domain.starts_with(['.', '-'])
        && !domain.ends_with(['.', '-'])
        && tld.len() >= 2
        && tld.chars().all(|c| c.is_ascii_alphabetic())
}

/// True for non-host values commonly placed in `*_HOST`/`*_ADDRESS` vars (booleans, numbers, Unix sockets).
pub fn is_non_host_value(v: &str) -> bool {
    let s = v.trim().to_lowercase();
    s.is_empty()
        || matches!(
            s.as_str(),
            "true" | "false" | "yes" | "no" | "on" | "off" | "none" | "null"
        )
        || s.starts_with('/')
        || s.starts_with("./")
        || s.chars().all(|c| c.is_ascii_digit())
}

pub fn is_mail_prefix_key(key: &str) -> bool {
    let ku = key.to_uppercase();
    MAIL_PREFIXES.iter().any(|p| ku.starts_with(p))
}

/// True for mail sender/identity fields (`SMTP_EMAIL_ADDRESS`, `MAIL_FROM_ADDRESS`, `EMAIL_FROM`, etc.).
pub fn is_mail_sender_key(key: &str) -> bool {
    let ku = key.to_uppercase();
    is_mail_prefix_key(&ku)
        && ([
            "_EMAIL_ADDRESS",
            "_FROM_ADDRESS",
            "_SENDER_ADDRESS",
            "_REPLY_TO_ADDRESS",
            "_FROM",
            "_SENDER",
            "_REPLY_TO",
            "_RECIPIENT",
            "_USER",
            "_USERNAME",
        ]
        .iter()
        .any(|s| ku.ends_with(s))
            || ku.contains("_FROM_")
            || ku.contains("_REPLY_TO_"))
}

/// True for split mail-server host keys (`SMTP_HOST`, `SMTP_HOSTNAME`, `MAIL_SERVER`, `SMTP_ADDRESS`, ...),
/// excluding sender/email-address keys (`SMTP_EMAIL_ADDRESS`, `MAIL_FROM_ADDRESS`, ...).
pub fn is_mail_host_key(key: &str) -> bool {
    let ku = key.to_uppercase();
    is_mail_prefix_key(&ku)
        && !is_mail_sender_key(&ku)
        && MAIL_HOST_SUFFIXES.iter().any(|s| ku.ends_with(s))
}

/// Strips the trailing mail-host suffix (`_HOSTNAME`, `_HOST`, `_SERVER`, `_ADDRESS`, `_ADDR`)
/// leaving the prefix with trailing underscore (e.g. `SMTP_HOSTNAME` -> `SMTP_`).
pub fn mail_key_prefix(key: &str) -> Option<String> {
    let ku = key.to_uppercase();
    if !is_mail_host_key(&ku) {
        return None;
    }
    for sfx in ["HOSTNAME", "ADDRESS", "SERVER", "HOST", "ADDR"] {
        if let Some(p) = ku.strip_suffix(sfx) {
            return Some(p.to_string());
        }
    }
    None
}

/// True for split datastore/broker/mail host env keys, matched on whole prefix tokens.
pub fn is_split_host_key(key: &str) -> bool {
    let ku = key.to_uppercase();
    if matches!(ku.as_str(), "PGHOST" | "PGHOSTADDR") {
        return true;
    }
    if is_mail_sender_key(&ku) {
        return false;
    }
    SPLIT_PREFIXES
        .iter()
        .any(|p| ku.starts_with(&format!("{p}_")))
        && SPLIT_SUFFIXES.iter().any(|s| ku.ends_with(s))
}

/// Checks one service's environment. `keep` lists (key, value) pairs the simulation
/// itself set; a key is kept only while it still holds exactly that value.
pub fn check(env: &mut BTreeMap<String, String>, keep: &[(&str, &str)]) -> Verdict {
    let mut v = Verdict::default();
    let is_kept = |k: &str, val: &str| keep.iter().any(|(kk, kv)| *kk == k && *kv == val);
    let mut blank_aws_secret = false;
    for (k, val) in env.iter_mut() {
        if val.is_empty() || is_kept(k.as_str(), val.as_str()) {
            continue;
        }
        if is_live_secret(val) {
            if k.eq_ignore_ascii_case("AWS_ACCESS_KEY_ID") {
                blank_aws_secret = true;
            }
            v.blanked.push(k.clone());
            val.clear();
            continue;
        }
        let ku = k.to_uppercase();
        let lower = val.to_lowercase();
        let urls = embedded_urls(&lower);
        let mut refused_here = false;
        let mut warned_here = false;
        let mut handled_url = false;
        for u in &urls {
            let stripped = u.strip_prefix("jdbc:").unwrap_or(u.as_str());
            let scheme = stripped
                .split("://")
                .next()
                .unwrap_or("")
                .split('+')
                .next()
                .unwrap_or("");
            if ku.starts_with("AWS_ENDPOINT_URL") {
                handled_url = true;
                if let Some(h) = hosts_of(u).into_iter().find(|h| !is_local_host(h)) {
                    v.refused.push((k.clone(), h));
                    refused_here = true;
                    break;
                }
            } else if DATASTORE_SCHEMES.contains(&scheme) {
                handled_url = true;
                if let Some(h) = hosts_of(u).into_iter().find(|h| !is_local_host(h)) {
                    v.refused.push((k.clone(), h));
                    refused_here = true;
                    break;
                }
            } else if WARN_SCHEMES.contains(&scheme) && !warned_here {
                handled_url = true;
                // Trim trailing comma-separated list entries (`partner=https://a.com,other=http://...`)
                let first_url = u.split(',').next().unwrap_or(u.as_str());
                if let Some(h) = hosts_of(first_url).into_iter().find(|h| !is_local_host(h)) {
                    v.warned.push((k.clone(), h));
                    warned_here = true;
                }
            }
        }
        if refused_here || handled_url {
            continue;
        }
        // split settings: DB_HOST, POSTGRES_SERVER, MONGO_ADDR, KAFKA_BROKERS=prod:9092, SMTP_HOST=smtp.gmail.com …
        if is_non_host_value(&lower) || is_email_address(&lower) {
            continue;
        }
        if is_split_host_key(&ku) {
            let hosts: Vec<String> = lower.split(',').map(strip_port).collect();
            if let Some(h) = hosts.into_iter().find(|h| !is_local_host(h)) {
                v.refused.push((k.clone(), h));
            }
        }
    }
    if blank_aws_secret {
        for companion in ["AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN"] {
            if let Some(val) = env.get_mut(companion) {
                if !val.is_empty() && !is_kept(companion, val.as_str()) {
                    v.blanked.push(companion.to_string());
                    val.clear();
                }
            }
        }
        v.blanked.sort();
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn refuses_a_real_database() {
        let mut e = env(&[(
            "DATABASE_URL",
            "postgresql+psycopg://u:p@prod-db.internal:5432/app",
        )]);
        assert_eq!(
            check(&mut e, &[]).refused,
            vec![("DATABASE_URL".to_string(), "prod-db.internal".to_string())]
        );
    }

    #[test]
    fn allows_the_simulated_database() {
        let mut e = env(&[
            (
                "DATABASE_URL",
                "postgresql://prodview:prodview@127.0.0.1:15432/app",
            ),
            ("REDIS_URL", "redis://127.0.0.1:16379/0"),
        ]);
        assert!(check(&mut e, &[]).refused.is_empty());
    }

    #[test]
    fn refuses_split_db_host() {
        let mut e = env(&[("DB_HOST", "ritefood.cluster.rds.amazonaws.com")]);
        assert_eq!(check(&mut e, &[]).refused.len(), 1);
        let mut ok = env(&[("DB_HOST", "127.0.0.1"), ("PGHOST", "[::1]:5432")]);
        assert!(check(&mut ok, &[]).refused.is_empty());
    }

    #[test]
    fn blanks_live_keys_but_keeps_simulation_ones() {
        let mut e = env(&[
            ("STRIPE_SECRET_KEY", "sk_live_1234567890abcdefgh"),
            ("AWS_ACCESS_KEY_ID", "AKIAABCDEFGHIJKLMNOP"),
            ("EMU", "AKIAEMULATOR00000001"),
        ]);
        let v = check(&mut e, &[("EMU", "AKIAEMULATOR00000001")]);
        assert_eq!(
            v.blanked,
            vec![
                "AWS_ACCESS_KEY_ID".to_string(),
                "STRIPE_SECRET_KEY".to_string()
            ]
        );
        assert_eq!(e["STRIPE_SECRET_KEY"], "");
        assert_eq!(e["EMU"], "AKIAEMULATOR00000001");
    }

    #[test]
    fn blanks_aws_secret_when_access_key_is_blanked() {
        let mut e = env(&[
            ("AWS_ACCESS_KEY_ID", "AKIAREALREALREALREAL"),
            ("AWS_SECRET_ACCESS_KEY", "supersecretvalue123456789"),
            ("AWS_SESSION_TOKEN", "tok123"),
        ]);
        let v = check(&mut e, &[]);
        assert_eq!(
            v.blanked,
            vec![
                "AWS_ACCESS_KEY_ID",
                "AWS_SECRET_ACCESS_KEY",
                "AWS_SESSION_TOKEN"
            ]
        );
        assert!(e.values().all(String::is_empty));
    }

    #[test]
    fn blanks_modern_ai_and_registry_tokens() {
        for tok in [
            "sk-proj-1234567890abcdefghijklmnopqrstuvwxyz",
            "sk-ant-api03-1234567890abcdefghijklmnopqrstuvwxyz",
            "AIzaSyD1234567890abcdefghijklmnopqrstuv",
            "npm_1234567890abcdef",
            "pypi-1234567890abcdef",
            "hf_1234567890abcdef",
        ] {
            assert!(is_live_secret(tok), "{tok} should be blanked");
        }
        assert!(!is_live_secret(
            "sk-test-1234567890abcdefghijklmnopqrstuvwxyz"
        ));
    }

    #[test]
    fn keep_list_does_not_protect_a_replaced_value() {
        // review bug 2: [service.env] replaces the emulator key with a real one
        let mut e = env(&[("AWS_ACCESS_KEY_ID", "AKIAREALREALREALREAL")]);
        let v = check(&mut e, &[("AWS_ACCESS_KEY_ID", "AKIAEMULATOR00000001")]);
        assert_eq!(v.blanked, vec!["AWS_ACCESS_KEY_ID".to_string()]);
    }

    #[test]
    fn test_keys_are_not_live() {
        assert!(!is_live_secret("sk_test_1234567890abcdef"));
        assert!(!is_live_secret("rzp_test_abcdef123456"));
        assert!(is_live_secret("rzp_live_abcdef123456"));
    }

    #[test]
    fn warns_on_external_http_including_embedded_and_ws() {
        let mut e = env(&[
            ("PARTNER_API", "https://api.partner.com/v1"),
            ("LOCAL_API", "http://127.0.0.1:9000"),
            ("CHAT_CALLBACK_URLS", "partner=https://cb.partner.org/hook"),
            ("WS_URL", "wss://realtime.partner.com/ws"),
            ("TRICKY", "https://api.stripe.com/?cb=http://localhost"),
        ]);
        let v = check(&mut e, &[]);
        assert_eq!(v.warned.len(), 4);
        assert!(v
            .warned
            .iter()
            .any(|(k, h)| k == "CHAT_CALLBACK_URLS" && h == "cb.partner.org"));
        assert!(v
            .warned
            .iter()
            .any(|(k, h)| k == "TRICKY" && h == "api.stripe.com"));
        assert!(v
            .warned
            .iter()
            .any(|(k, h)| k == "WS_URL" && h == "realtime.partner.com"));
    }

    #[test]
    fn every_host_of_a_multi_host_url_is_checked() {
        // review bug 4
        let mut e = env(&[(
            "MONGO_URL",
            "mongodb://localhost:27017,prod-db.rds:27017/app",
        )]);
        assert_eq!(
            check(&mut e, &[]).refused,
            vec![("MONGO_URL".to_string(), "prod-db.rds".to_string())]
        );
        let mut q = env(&[("DATABASE_URL", "postgres://u:p@/db?host=prod.rds")]);
        assert_eq!(check(&mut q, &[]).refused.len(), 1);
        let mut qa = env(&[("DATABASE_URL", "postgres://u:p@/db?hostaddr=10.20.30.40")]);
        assert_eq!(check(&mut qa, &[]).refused.len(), 1);
    }

    #[test]
    fn local_means_whole_labels() {
        // review bug 5
        assert!(!is_local_host("db.notexample.com"));
        assert!(!is_local_host("prod.mytest"));
        assert!(!is_local_host("127.0.0.1.attacker.com"));
        assert!(!is_local_host("127.0.0.1%40evil.com"));
        assert!(is_local_host("api.example.com"));
        assert!(is_local_host("api.example.org"));
        assert!(is_local_host("doctor1.prodview.test"));
        assert!(is_local_host("127.0.0.2"));
        assert!(is_local_host("::1"));
    }

    #[test]
    fn jdbc_other_schemes_smtp_and_split_keys_are_covered() {
        // review bug 6 + smtp + jdbc semicolon params
        let mut e = env(&[
            (
                "SPRING_DATASOURCE_URL",
                "jdbc:postgresql://prod.rds:5432/app",
            ),
            (
                "MSSQL_URL",
                "jdbc:sqlserver://prod.corp:1433;databaseName=app",
            ),
            ("ELASTIC_URL", "elasticsearch://es.prod.internal:9200"),
            ("SMTP_URL", "smtps://user:pass@smtp.gmail.com:465"),
            ("SMTP_HOST", "smtp.gmail.com"),
            ("DB_SERVER", "prod.corp"),
            ("POSTGRES_HOSTNAME", "prod.corp"),
            ("MONGO_ADDR", "prod.corp:27017"),
        ]);
        assert_eq!(check(&mut e, &[]).refused.len(), 8);
    }

    #[test]
    fn aws_endpoint_must_stay_local() {
        // review bug 8
        let mut e = env(&[
            ("AWS_ENDPOINT_URL", "https://s3.ap-south-1.amazonaws.com"),
            ("AWS_ENDPOINT_URL_S3", "https://127.0.0.1:9297"),
        ]);
        assert_eq!(
            check(&mut e, &[]).refused,
            vec![(
                "AWS_ENDPOINT_URL".to_string(),
                "s3.ap-south-1.amazonaws.com".to_string()
            )]
        );
    }

    #[test]
    fn skips_email_addresses_non_host_values_and_false_prefix_matches() {
        let mut e = env(&[
            ("SMTP_EMAIL_ADDRESS", "alerts@mailer.ritefood.in"),
            ("MAIL_FROM_ADDRESS", "noreply@company.co.uk"),
            ("EMAIL_FROM", "ops@example.invalid"),
            ("ESCROW_ADDRESS", "prod.escrow.io"),
            ("DB_HOST", "/var/run/postgresql"),
            ("EMAIL_HOST", "false"),
        ]);
        assert!(check(&mut e, &[]).refused.is_empty(), "{:?}", e);

        // Actual SMTP host:port and ES_ host are still refused when not rewritten.
        let mut bad = env(&[
            ("SMTP_ADDRESS", "smtp.gmail.com:587"),
            ("SMTP_HOSTNAME", "smtp.sendgrid.net"),
            ("ES_HOST", "es.prod.internal"),
            ("PGHOSTADDR", "10.20.30.40"),
            ("MSSQL_HOST", "sql.corp.internal"),
            ("COUCHBASE_HOST", "cb.prod.internal"),
        ]);
        assert_eq!(check(&mut bad, &[]).refused.len(), 6);

        // Quoted live secret and newer provider prefixes are blanked.
        let mut sec = env(&[
            ("OPENROUTER_KEY", "\"sk-or-v1-1234567890abcdef123456\""),
            ("GROQ_API_KEY", "gsk_1234567890abcdef123456"),
            ("XAI_API_KEY", "xai-1234567890abcdef123456"),
            ("STRIPE_WEBHOOK_SECRET", "whsec_1234567890abcdef123456"),
            ("DO_TOKEN", "dop_v1_1234567890abcdef123456"),
            ("PINECONE_API_KEY", "pcsk_1234567890abcdef123456"),
            ("RESEND_API_KEY", "re_1234567890abcdef123456"),
        ]);
        let v = check(&mut sec, &[]);
        assert_eq!(v.blanked.len(), 7, "{:?}", v.blanked);
        assert!(sec.values().all(String::is_empty));
        assert!(!is_local_host("::ffff:169.254.169.254"));
        assert!(!is_local_host("127.0.0.1.nip.io"));
        assert!(!is_local_host("0x7f000001"));
    }
}
