//! Regression tests for the rules learned on real projects (OneHealth, RiteFood,
//! agrotick) and on public RealWorld backends. Each test names the case it protects.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static FIXTURE_SEQ: AtomicU64 = AtomicU64::new(0);

fn fixture(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let seq = FIXTURE_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("prodview-test-{name}-{}-{seq}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (path, text) in files {
        let p = dir.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    dir
}

fn load(dir: &Path) -> crate::project::Project {
    crate::project::load(dir).expect("project loads")
}

#[test]
fn env_classifier_needs_a_real_url() {
    use crate::analyze::classify;
    // RiteFood: DB_USER=postgres is a user name, not a connection string
    assert_eq!(classify("DB_USER", "postgres"), None);
    assert_eq!(
        classify("DATABASE_URL", "postgresql+psycopg://u:p@h/db"),
        Some("postgres")
    );
    // OneHealth: a URL in the middle of a value still counts
    assert_eq!(
        classify("CHAT_CALLBACK_URLS", "tanaya=https://api.example.org/cb"),
        Some("http")
    );
    assert_eq!(classify("SMTP_HOST", "smtp.gmail.com"), Some("smtp"));
}

#[test]
fn zero_config_node_project_with_split_db_and_migrate_script() {
    // RiteFood shape: Dockerfile, split DB_* settings, LoopBack `npm run migrate`, SMTP, OpenAI
    let dir = fixture("node", &[
        ("Dockerfile", "FROM node:22\nENV PORT=3000\nEXPOSE ${PORT}\nCMD [\"node\", \".\"]\n"),
        ("package.json", r#"{"dependencies":{"pg":"8","express":"4"},"scripts":{"migrate":"node ./dist/migrate"}}"#),
        (".env", "DB_HOST=127.0.0.1\nDB_PORT=5432\nDB_USER=postgres\nDB_PSWD=secret\nDB_NAME=shop\nSMTP_HOST=smtp.gmail.com\nSMTP_USERNAME=a@b.c\nSMTP_PASSWORD=x\nOPENAI_BASE_URL=https://api.openai.com/v1\n"),
        ("migrations/001.sql", "ALTER TABLE x ADD COLUMN y int;"),
    ]);
    let p = load(&dir);
    assert_eq!(p.services.len(), 1);
    assert_eq!(
        p.analysis.migrate_cmd.as_deref(),
        Some("npm run migrate --ignore-scripts")
    );
    assert!(p
        .analysis
        .migrations
        .as_deref()
        .unwrap_or("")
        .contains("migrations/"));
    assert!(p.mail, "SMTP goes to the simulated mailbox");
    let s = &p.services[0];
    assert_eq!(
        s.env.get("SMTP_HOST").map(String::as_str),
        Some("127.0.0.1")
    );
    // external API: not blanked (apps that validate config keep working) but mocked
    assert!(!s.env.contains_key("OPENAI_BASE_URL"));
    let env = crate::provision::service_env(&p, 0, &crate::aws::Aws::for_tests(), &BTreeMap::new());
    assert!(
        env["OPENAI_BASE_URL"].contains("/__ext/api.openai.com/v1"),
        "mocked: {}",
        env["OPENAI_BASE_URL"]
    );
    assert!(
        p.databases.iter().any(|d| d.engine == "postgres"),
        "postgres found from the pg driver"
    );
}

#[test]
fn fastapi_entry_point_is_served_with_uvicorn() {
    // agrotick: main.py defines app = FastAPI() and hard-codes port 8000 under __main__
    let dir = fixture("fastapi", &[
        ("requirements.txt", "fastapi\nuvicorn\npsycopg2-binary\n"),
        ("main.py", "from fastapi import FastAPI\napp = FastAPI(title='x')\n\nif __name__ == '__main__':\n    import uvicorn\n    uvicorn.run('main:app', port=8000)\n"),
        ("db/migrations/001_users.sql", "CREATE TABLE users(id serial primary key, email text);"),
    ]);
    let p = load(&dir);
    assert_eq!(
        p.analysis.migrations.as_deref(),
        Some("sql files in db/migrations/")
    );
    assert!(p.analysis.frameworks.contains("FastAPI"));
    let (cmd, _) = crate::runtime::python_start_for_tests(&dir);
    assert_eq!(
        cmd,
        "python -m uvicorn main:app --host 0.0.0.0 --port $PORT"
    );
}

#[test]
fn split_db_settings_are_rewired_to_the_simulation() {
    let dir = fixture(
        "split",
        &[
            ("Dockerfile", "FROM node:22\nEXPOSE 3000\n"),
            ("package.json", r#"{"dependencies":{"pg":"8"}}"#),
            (
                ".env",
                "DB_HOST=127.0.0.1\nDB_PORT=5432\nDB_USER=postgres\nDB_PSWD=x\nDB_NAME=shop\n",
            ),
        ],
    );
    let p = load(&dir);
    let aws = crate::aws::Aws::for_tests();
    let env = crate::provision::service_env(&p, 0, &aws, &BTreeMap::new());
    assert_eq!(env["DB_HOST"], "127.0.0.1");
    assert_eq!(
        env["DB_PORT"],
        crate::plan::db_port_for("postgres", 0).to_string()
    );
    assert_eq!(env["DB_PSWD"], "prodview");
    assert_eq!(env["DB_NAME"], p.databases[0].name);
}

#[test]
fn log_paths_become_templates() {
    assert_eq!(
        crate::flows::template("/patients/123?x=1"),
        "/patients/{id}"
    );
    assert_eq!(
        crate::flows::template("/chat/conversations/9f1c2e7a-1b2c-4d5e-8f90-123456789abc/messages"),
        "/chat/conversations/{id}/messages"
    );
    assert_eq!(crate::flows::template("/doctors/me"), "/doctors/me");
}

#[test]
fn hs256_matches_a_known_vector() {
    // jwt.io example: secret "your-256-bit-secret", {"sub":"1234567890","name":"John Doe","iat":1516239022}
    let tok = crate::auth::hs256_for_tests(
        "your-256-bit-secret",
        r#"{"sub":"1234567890","name":"John Doe","iat":1516239022}"#,
    );
    assert_eq!(
        tok.rsplit('.').next().unwrap(),
        "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c"
    );
}

#[test]
fn learning_never_reads_identity_or_free_text() {
    use crate::learn::is_sensitive;
    for c in [
        "email",
        "phone_number",
        "full_name",
        "address_line1",
        "password_hash",
        "reason",
        "notes",
        "patient_id",
        "id",
        "content",
        "diagnosis",
    ] {
        assert!(is_sensitive(c), "{c} must never be read");
    }
    for c in [
        "status",
        "category",
        "specialty",
        "age",
        "created_at",
        "chat_rate",
    ] {
        assert!(!is_sensitive(c), "{c} is a safe aggregate");
    }
}

#[test]
fn replica_ports_never_collide() {
    let dir = fixture(
        "ports",
        &[
            ("a/Dockerfile", "FROM x\nEXPOSE 8000\n"),
            ("b/Dockerfile", "FROM x\nEXPOSE 8000\n"),
        ],
    );
    let mut p = load(&dir);
    for s in &mut p.services {
        s.replicas = 2;
    }
    let mut seen = std::collections::BTreeSet::new();
    for i in 0..p.services.len() {
        for r in 0..2 {
            assert!(
                seen.insert(crate::plan::service_port(&p, i, r)),
                "port reused"
            );
        }
    }
}

#[test]
fn whole_word_dependencies_and_prisma_anywhere() {
    // RealWorld FastAPI: pypika is not the RabbitMQ client pika
    let dir = fixture(
        "pypika",
        &[
            (
                "pyproject.toml",
                "[tool.poetry.dependencies]\npypika = \"^0.48\"\nasyncpg = \"*\"\n",
            ),
            ("main.py", "x = 1\n"),
        ],
    );
    let p = load(&dir);
    assert!(!p.analysis.drivers.contains("rabbitmq"));
    assert!(p.analysis.drivers.contains("postgres"));
    // RealWorld Express: Prisma schema under src/, postgres provider, no migrations folder
    let dir = fixture(
        "prisma",
        &[
            (
                "package.json",
                r#"{"dependencies":{"@prisma/client":"5","express":"4"}}"#,
            ),
            (
                "src/prisma/schema.prisma",
                "datasource db {\n  provider = \"postgresql\"\n  url = env(\"DATABASE_URL\")\n}\n",
            ),
        ],
    );
    let p = load(&dir);
    assert!(p.databases.iter().any(|d| d.engine == "postgres"));
    assert_eq!(
        p.analysis.migrate_cmd.as_deref(),
        Some("npx prisma db push --skip-generate --schema src/prisma/schema.prisma")
    );
    // RealWorld NestJS: TypeORM with the plain "mysql" package
    let dir = fixture(
        "typeorm",
        &[(
            "package.json",
            r#"{"dependencies":{"typeorm":"0.3","mysql":"2"}}"#,
        )],
    );
    assert!(load(&dir).analysis.drivers.contains("mysql"));
}

#[test]
fn aws_names_respect_the_32_character_limit() {
    // RealWorld FastAPI: "fastapi-realworld-example-app-alb" is 33 characters → ValidationError on AWS
    use crate::provision::aws_name;
    let n = aws_name("fastapi-realworld-example-app", "alb", 32);
    assert!(
        n.len() <= 32 && n.ends_with("-alb") && !n.contains("--"),
        "{n}"
    );
    let t = aws_name("a-very-long-project-name-here", "service_one", 32);
    assert!(
        t.len() <= 32 && !t.ends_with('-') && !t.starts_with('-') && !t.contains('_'),
        "{t}"
    );
    assert_eq!(aws_name("onehealth", "alb", 32), "onehealth-alb");
}

#[test]
fn learn_is_sensitive_avoids_false_positives_and_catches_pii() {
    use crate::learn::is_sensitive;
    for safe in [
        "subscription_tier",
        "platform",
        "company_type",
        "latest_status",
        "participant_count",
        "chat_rate",
        "status",
        "category",
        "age",
    ] {
        assert!(!is_sensitive(safe), "{safe} must stay learnable");
    }
    for pii in [
        "client_ip",
        "pan_number",
        "user_dob",
        "home_lat",
        "card_cvv",
        "api_key",
        "email",
        "phone_number",
        "password_hash",
        "patient_id",
        "id",
        "userIp",
    ] {
        assert!(is_sensitive(pii), "{pii} must never be read");
    }
}

#[test]
fn psycopg2_and_sqlx_mysql_are_detected() {
    let py = fixture(
        "psycopg2",
        &[
            ("requirements.txt", "fastapi\npsycopg2-binary==2.9.9\n"),
            ("main.py", "x=1\n"),
        ],
    );
    assert!(load(&py).analysis.drivers.contains("postgres"));
    let rs = fixture("sqlxmysql", &[("Cargo.toml", "[package]\nname=\"app\"\n[dependencies]\nsqlx = { version = \"0.7\", features = [\"mysql\"] }\n")]);
    let p = load(&rs);
    assert!(p.analysis.drivers.contains("mysql"));
    assert!(!p.analysis.drivers.contains("postgres"));
}

#[test]
fn multi_database_names_do_not_collide() {
    let dir = fixture(
        "multidb",
        &[(
            "package.json",
            r#"{"dependencies":{"pg":"8","mysql2":"3","mongoose":"8"}}"#,
        )],
    );
    let p = load(&dir);
    let names: std::collections::BTreeSet<_> =
        p.databases.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(
        names.len(),
        3,
        "expected 3 unique DB names, got {:?}",
        p.databases
    );
}

#[test]
fn framework_detection_uses_whole_words() {
    let dir = fixture(
        "fw",
        &[(
            "package.json",
            r#"{"dependencies":{"i18next":"23","echo-logger":"1"}}"#,
        )],
    );
    let p = load(&dir);
    assert!(!p.analysis.frameworks.contains("Next.js"));
    assert!(!p.analysis.frameworks.contains("Echo"));
}

#[test]
fn dockerfile_expose_resolves_env_and_is_case_insensitive() {
    let dir = fixture(
        "expose",
        &[
            (
                "Dockerfile",
                "FROM node:22\nENV PORT=3456\nexpose ${PORT}/tcp\n",
            ),
            ("package.json", r#"{"dependencies":{"express":"4"}}"#),
        ],
    );
    let p = load(&dir);
    assert_eq!(p.services[0].port, Some(3456));
}

#[test]
fn broken_dockerfile_falls_back_to_generated_image() {
    let dir = fixture(
        "broken_df",
        &[
            (
                "Dockerfile",
                "FROM node:lts-alpine\nCOPY dist/api api\nCMD [\"node\", \"api\"]\n",
            ),
            (
                "package.json",
                r#"{"dependencies":{"express":"4"},"scripts":{"start":"nx serve","build":"nx build"}}"#,
            ),
            (
                "src/main.ts",
                "const PORT = process.env.PORT || 3000;\napp.listen(PORT);\n",
            ),
        ],
    );
    let p = load(&dir);
    assert!(
        p.services[0].generated_dockerfile,
        "should fall back to generated Dockerfile"
    );
    assert!(p.services[0].dockerfile_warning.is_some());
    assert_eq!(p.services[0].port, Some(3000));
}

#[test]
fn source_port_detection_finds_listen_and_rust_bind() {
    let rs = fixture(
        "axumport",
        &[
            (
                "Cargo.toml",
                "[package]\nname=\"demo\"\n[dependencies]\naxum=\"0.7\"\n",
            ),
            (
                "src/http/mod.rs",
                "axum::Server::bind(&\"0.0.0.0:8080\".parse()?)",
            ),
        ],
    );
    assert_eq!(load(&rs).services[0].port, Some(8080));
}

#[test]
fn detects_java_ruby_php_dotnet_and_elixir_projects() {
    use crate::project::Lang;
    assert_eq!(
        load(&fixture("java", &[("pom.xml", "<project/>")])).services[0].lang,
        Some(Lang::Java)
    );
    assert_eq!(
        load(&fixture(
            "ruby",
            &[("Gemfile", "source 'https://rubygems.org'")]
        ))
        .services[0]
            .lang,
        Some(Lang::Ruby)
    );
    assert_eq!(
        load(&fixture("php", &[("composer.json", "{}")])).services[0].lang,
        Some(Lang::Php)
    );
    assert_eq!(
        load(&fixture("dotnet", &[("Api.csproj", "<Project/>")])).services[0].lang,
        Some(Lang::DotNet)
    );
    assert_eq!(
        load(&fixture("elixir", &[("mix.exs", "defmodule App do end")])).services[0].lang,
        Some(Lang::Elixir)
    );
}

#[test]
fn plan_ports_avoid_reserved_infra_ports() {
    let dir = fixture(
        "resports",
        &[
            ("s1/Dockerfile", "FROM x\nEXPOSE 18025\n"),
            ("s2/Dockerfile", "FROM x\nEXPOSE 15432\n"),
            ("s3/Dockerfile", "FROM x\n"),
        ],
    );
    let mut p = load(&dir);
    p.databases.push(crate::project::Database {
        name: "app".into(),
        engine: "postgres".into(),
        env: None,
        url_template: None,
        services: vec![],
        seed: None,
        fixtures: vec![],
        migrate: None,
        app_login: None,
    });
    for s in &mut p.services {
        s.replicas = 2;
    }
    let mut used = std::collections::BTreeSet::from([
        9297u16,
        18025,
        1025,
        crate::plan::db_port_for("postgres", 0),
    ]);
    for i in 0..p.services.len() {
        for r in 0..2 {
            let port = crate::plan::service_port(&p, i, r);
            assert!(
                used.insert(port),
                "port {port} collided with reserved or prior service port"
            );
        }
    }
}

#[test]
fn rds_and_aws_names_sanitize_doubled_hyphens_and_leading_digits() {
    let id = crate::provision::aws_db_id("123__my--app", "db");
    assert!(id.starts_with(|c: char| c.is_ascii_alphabetic()));
    assert!(
        !id.contains("--") && id.len() <= 63 && !id.ends_with('-'),
        "{id}"
    );
}

#[test]
fn split_db_hostname_and_server_are_rewired_without_db_host() {
    let dir = fixture("split_alt", &[
        ("package.json", r#"{"dependencies":{"pg":"8"}}"#),
        (".env", "DB_HOSTNAME=prod.internal\nDB_PORT=5432\nDB_PASSWORD=real\nREDIS_HOST=redis.prod.internal\n"),
        (".env.sample", "HMAC_KEY=replace-me\n"),
    ]);
    let p = load(&dir);
    let aws = crate::aws::Aws::for_tests();
    let env = crate::provision::service_env(&p, 0, &aws, &BTreeMap::new());
    assert_eq!(env["DB_HOSTNAME"], "127.0.0.1");
    assert_eq!(env["DB_PASSWORD"], "prodview");
    assert_eq!(
        env["DB_PORT"],
        crate::plan::db_port_for("postgres", 0).to_string()
    );
    assert_eq!(
        env.get("HMAC_KEY").map(|s| s.len()),
        Some(64),
        "deterministic sim HMAC_KEY synthesized"
    );
}

#[test]
fn natural_sql_migration_sort_orders_numbers_correctly() {
    let mut files = vec!["10_tags.sql", "2_users.sql", "1_setup.sql", "20_idx.sql"];
    files.sort_by(|a, b| crate::discover::natural_cmp(a, b));
    assert_eq!(
        files,
        vec!["1_setup.sql", "2_users.sql", "10_tags.sql", "20_idx.sql"]
    );
}

#[test]
fn source_route_scanner_extracts_multiple_frameworks() {
    let dir = fixture("routes_scan", &[
        ("src/routes.ts", "const api = Router(); router.use('/api', api); router.get('/articles', h); router.get('/articles/:slug', h); router.post('/users/login', h);"),
        ("src/articles.rs", "Router::new().route(\"/api/tags\", get(list).post(create))"),
        ("app/urls.py", "path('health/', h)\nurl(r'^profiles/(?P<username>[^/]+)/?$', p)\n"),
    ]);
    let routes = crate::discover::scan_source_routes(&dir);
    assert!(
        routes.contains(&("get".into(), "/api/articles".into())),
        "{routes:?}"
    );
    assert!(
        routes.contains(&("get".into(), "/api/articles/{slug}".into())),
        "{routes:?}"
    );
    assert!(
        routes.contains(&("post".into(), "/api/users/login".into())),
        "{routes:?}"
    );
    assert!(
        routes.contains(&("get".into(), "/api/tags".into())),
        "{routes:?}"
    );
    assert!(
        routes.contains(&("post".into(), "/api/tags".into())),
        "{routes:?}"
    );
    assert!(
        routes.contains(&("get".into(), "/profiles/{username}".into())),
        "{routes:?}"
    );
}

#[test]
fn auth_parses_realworld_nested_oauth2_form_and_swagger2() {
    let doc = serde_json::json!({
        "openapi": "3.0.0",
        "paths": {
            "/api/users/login": {
                "post": {
                    "requestBody": {"content": {"application/json": {"schema": {"type": "object", "properties": {
                        "user": {"type": "object", "properties": {"email": {"type": "string"}, "password": {"type": "string"}}}
                    }}}}},
                    "responses": {"200": {"content": {"application/json": {"schema": {"type": "object", "properties": {
                        "user": {"type": "object", "properties": {"token": {"type": "string"}}}
                    }}}}}}
                }
            },
            "/token": {
                "post": {
                    "requestBody": {"content": {"application/x-www-form-urlencoded": {"schema": {"type": "object", "properties": {
                        "username": {"type": "string"}, "password": {"type": "string"}
                    }}}}},
                    "responses": {"200": {"content": {"application/json": {"schema": {"type": "object", "properties": {
                        "access_token": {"type": "string"}
                    }}}}}}
                }
            },
            "/v2/login": {
                "post": {
                    "parameters": [{"in": "body", "schema": {"type": "object", "properties": {"email": {"type": "string"}, "password": {"type": "string"}}}}],
                    "responses": {"200": {"schema": {"type": "object", "properties": {"jwt": {"type": "string"}}}}}
                }
            }
        }
    });
    let ops = crate::auth::parse_ops_for_tests(&doc);
    assert!(
        ops.contains(&(
            "POST".into(),
            "/api/users/login".into(),
            Some("user".into()),
            Some("user.token".into()),
            false
        )),
        "{ops:?}"
    );
    assert!(
        ops.contains(&(
            "POST".into(),
            "/token".into(),
            None,
            Some("access_token".into()),
            true
        )),
        "{ops:?}"
    );
    assert!(
        ops.contains(&(
            "POST".into(),
            "/v2/login".into(),
            None,
            Some("jwt".into()),
            false
        )),
        "{ops:?}"
    );
}

#[test]
fn auth_fill_json_escapes_special_characters() {
    let body = serde_json::json!({"email": "{{ident}}", "nested": {"note": "hi {{ident}}"}});
    let vars = BTreeMap::from([("ident".into(), "a\"b\\c@prodview.test".into())]);
    let filled = crate::auth::fill_json_for_tests(&body, &vars);
    assert_eq!(filled["email"], "a\"b\\c@prodview.test");
    assert_eq!(filled["nested"]["note"], "hi a\"b\\c@prodview.test");
}

#[test]
fn mysql_fake_data_expr_handles_enum_email_and_filename() {
    let e_enum = crate::fakedata::mysql_expr_for_tests(
        "orders",
        "status",
        "enum",
        "enum('open','closed')",
        None,
    )
    .unwrap();
    assert!(
        e_enum.contains("'open'") && e_enum.contains("'closed'"),
        "{e_enum}"
    );
    let e_email = crate::fakedata::mysql_expr_for_tests(
        "categories",
        "email",
        "varchar",
        "varchar(255)",
        Some(255),
    )
    .unwrap();
    assert!(e_email.contains("category"), "{e_email}");
    let e_file = crate::fakedata::mysql_expr_for_tests(
        "uploads",
        "filename",
        "varchar",
        "varchar(255)",
        Some(255),
    )
    .unwrap();
    assert!(
        !e_file.contains("Aarav"),
        "filename should not generate a person name: {e_file}"
    );
}

#[test]
fn cost_emits_range_as_of_and_preserves_explicit_cpu() {
    let dir = fixture(
        "cost",
        &[("package.json", r#"{"dependencies":{"express":"4"}}"#)],
    );
    let mut p = load(&dir);
    p.services[0].cpu = 512;
    p.services[0].cpu_explicit = true;
    let c = crate::cost::estimate_with_bytes(&p, 20.0, 20_480.0);
    assert!(c["range_usd"]["low"].as_f64().unwrap() < c["total"].as_f64().unwrap());
    assert!(c["range_usd"]["high"].as_f64().unwrap() > c["total"].as_f64().unwrap());
    assert_eq!(c["bytes_source"].as_str(), Some("observed (20.0 KB/req)"));
    assert!(c["as_of"].as_str().is_some_and(|s| s.contains("2026")));
}

#[test]
fn review_reuses_safety_guard_for_isolation_findings() {
    let dir = fixture(
        "rev_iso",
        &[
            ("package.json", r#"{"dependencies":{"express":"4"}}"#),
            (".env", "DB_SERVER=prod.corp\n"),
        ],
    );
    let mut p = load(&dir);
    // Simulate an un-blanked explicit external URL override (analyze::apply blanks .env URLs automatically).
    p.services[0].env.insert(
        "PARTNER_URL".into(),
        "https://api.stripe.com/?cb=http://localhost".into(),
    );
    let hub = crate::hub::Hub::new();
    let r = crate::review::review(&p, &hub);
    let titles: Vec<_> = r["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["title"].as_str().unwrap_or(""))
        .collect();
    assert!(
        titles.iter().any(|t| t.contains("datastore/mail")),
        "{titles:?}"
    );
    assert!(
        titles.iter().any(|t| t.contains("external HTTP/WS/gRPC")),
        "{titles:?}"
    );
}

#[test]
fn aws_xml_one_handles_attributes_and_entities() {
    let xml = r#"<resp><vpcId id="1">vpc-123&amp;456</vpcId></resp>"#;
    assert_eq!(
        crate::aws::xml_one(xml, "vpcId").as_deref(),
        Some("vpc-123&456")
    );
}

#[test]
fn init_toml_produces_valid_toml_with_quotes_in_name() {
    let dir = fixture(
        "inittoml",
        &[("package.json", r#"{"dependencies":{"express":"4"}}"#)],
    );
    let mut p = load(&dir);
    p.name = "my \"quoted\" app".into();
    let text = crate::init_toml(&p);
    let parsed: toml::Value = toml::from_str(&text).expect("generated TOML parses cleanly");
    assert_eq!(parsed["name"].as_str(), Some("my \"quoted\" app"));
}

#[tokio::test]
async fn dashboard_loopback_guard_blocks_rebinding_and_cross_origin() {
    let dir = fixture(
        "dash",
        &[("package.json", r#"{"dependencies":{"express":"4"}}"#)],
    );
    let p = load(&dir);
    let app = crate::dashboard::App {
        hub: crate::hub::Hub::new(),
        loadgen: crate::traffic::LoadGen::default(),
        runner: crate::scenario::Runner::default(),
        scenarios: std::sync::Arc::new(std::sync::Mutex::new(vec![])),
        alb_port: 7780,
        mail_port: crate::runtime::MAIL_UI_PORT,
        project: p,
        faults: crate::chaos::Faults::default(),
    };
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, crate::dashboard::router(app))
            .await
            .unwrap()
    });
    let client = reqwest::Client::new();
    let ok = client
        .get(format!("http://{addr}/api/state"))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status().as_u16(), 200);
    let bad_host = client
        .get(format!("http://{addr}/api/state"))
        .header("Host", "evil.attacker.com")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_host.status().as_u16(), 403);
    let bad_origin = client
        .post(format!("http://{addr}/api/chaos"))
        .header("Origin", "https://evil.attacker.com")
        .json(&serde_json::json!({"action": "cache_flush"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_origin.status().as_u16(), 403);
}

#[test]
fn node_prisma_dockerfile_installs_openssl() {
    let dir = fixture(
        "prisma_ssl",
        &[
            (
                "package.json",
                r#"{"dependencies":{"@prisma/client":"4","express":"4"}}"#,
            ),
            (
                "src/prisma/schema.prisma",
                "datasource db {\n  provider = \"postgresql\"\n  url = env(\"DATABASE_URL\")\n}\n",
            ),
        ],
    );
    let p = load(&dir);
    let df = crate::runtime::generated_dockerfile_for_tests(&p.services[0]).unwrap();
    assert!(
        df.contains("openssl"),
        "Prisma on node:22-slim requires openssl:\n{df}"
    );
    assert!(df.contains("prisma generate"), "{df}");
}

#[test]
fn node_engines_native_deps_and_rust_version_are_honored() {
    let nd = fixture(
        "node_native",
        &[(
            "package.json",
            r#"{"engines":{"node":">=18 <21"},"dependencies":{"argon2":"0.31","express":"4"}}"#,
        )],
    );
    let ndf = crate::runtime::generated_dockerfile_for_tests(&load(&nd).services[0]).unwrap();
    assert!(ndf.contains("FROM node:18-slim"), "{ndf}");
    assert!(ndf.contains("python3 make g++"), "{ndf}");

    let rs = fixture(
        "rs_ver",
        &[(
            "Cargo.toml",
            "[package]\nname=\"api\"\nrust-version=\"1.75\"\n",
        )],
    );
    let rdf = crate::runtime::generated_dockerfile_for_tests(&load(&rs).services[0]).unwrap();
    assert!(rdf.contains("FROM rust:1.75-slim"), "{rdf}");
}

#[test]
fn workspace_root_is_not_the_app_its_deployable_member_is() {
    // benavlabs/FastAPI-boilerplate: root pyproject only declares a uv workspace;
    // the app (Dockerfile, alembic, asyncpg) lives in backend/
    let dir = fixture(
        "uvws",
        &[
            (
                "pyproject.toml",
                "[project]\nname = \"ws\"\n[tool.uv.workspace]\nmembers = [\"backend\", \"cli\"]\n",
            ),
            ("backend/Dockerfile", "FROM python:3.12\nEXPOSE 8000\n"),
            (
                "backend/pyproject.toml",
                "[project]\ndependencies = [\"fastapi\", \"asyncpg\", \"sqlalchemy\", \"redis\"]\n",
            ),
            ("backend/alembic.ini", "[alembic]\n"),
            ("cli/pyproject.toml", "[project]\nname = \"cli\"\n"),
        ],
    );
    let p = load(&dir);
    assert_eq!(p.services.len(), 1, "only the deployable member");
    assert!(p.services[0].path.ends_with("backend"));
    assert!(p.databases.iter().any(|d| d.engine == "postgres"));
    assert!(!p.caches.is_empty(), "redis found in the member");
    assert_eq!(p.analysis.migrations.as_deref(), Some("alembic"));
    // npm workspaces with globs
    let dir = fixture(
        "npmws",
        &[
            (
                "package.json",
                r#"{"private":true,"workspaces":["apps/*"]}"#,
            ),
            ("apps/api/Dockerfile", "FROM node:22\n"),
            (
                "apps/api/package.json",
                r#"{"dependencies":{"express":"4","pg":"8"}}"#,
            ),
            (
                "apps/web/package.json",
                r#"{"dependencies":{"react":"18"}}"#,
            ),
        ],
    );
    let p = load(&dir);
    assert_eq!(p.services.len(), 1);
    assert!(p.services[0].path.ends_with("api"));
}

#[test]
fn workspace_member_dockerfile_builds_from_the_root() {
    // FastAPI-boilerplate: backend/Dockerfile does `COPY uv.lock`, and uv.lock is at the root
    let dir = fixture(
        "wsctx",
        &[
            (
                "pyproject.toml",
                "[tool.uv.workspace]\nmembers = [\"backend\"]\n",
            ),
            ("uv.lock", "version = 1\n"),
            (
                "backend/Dockerfile",
                "FROM python:3.12\nCOPY uv.lock pyproject.toml ./\nCOPY backend ./backend\n",
            ),
            (
                "backend/pyproject.toml",
                "[project]\ndependencies = [\"fastapi\"]\n",
            ),
            (
                "backend/main.py",
                "from fastapi import FastAPI\napp = FastAPI()\n",
            ),
        ],
    );
    let p = load(&dir);
    let s = &p.services[0];
    assert_eq!(s.dockerfile.as_deref(), Some("Dockerfile"));
    assert_eq!(s.context.as_deref(), Some(p.root.as_path()));
}

#[test]
fn hard_coded_database_config_is_reported() {
    // bezkoder/nodejs-express-sequelize-mysql: app/config/db.config.js with HOST "localhost", PASSWORD "123456"
    let dir = fixture("hardcoded", &[
        ("package.json", r#"{"dependencies":{"express":"4","mysql2":"3","sequelize":"6"}}"#),
        ("app/config/db.config.js", "module.exports = { HOST: \"localhost\", USER: \"root\", PASSWORD: \"123456\", DB: \"testdb\" };\n"),
        ("server.js", "require('./app/models');\n"),
    ]);
    assert_eq!(
        load(&dir).analysis.hardcoded_db,
        vec!["app/config/db.config.js".to_string()]
    );
    // reading the environment is fine
    let dir = fixture("envconfig", &[
        ("package.json", r#"{"dependencies":{"pg":"8"}}"#),
        ("src/db.config.js", "module.exports = { host: process.env.DB_HOST || 'localhost', password: process.env.DB_PASS || 'x' };\n"),
    ]);
    assert!(load(&dir).analysis.hardcoded_db.is_empty());
    assert_eq!(crate::plan::db_port_for("mysql", 0), 3306);
    assert_eq!(crate::plan::db_port_for("postgres", 0), 5432);
}

#[test]
fn pm2_start_runs_in_the_foreground_in_a_container() {
    // danielfsousa/express-rest-boilerplate: "start": "cross-env NODE_ENV=production pm2 start ./src/index.js"
    let dir = fixture(
        "pm2",
        &[
            (
                "package.json",
                r#"{"scripts":{"start":"cross-env NODE_ENV=production pm2 start ./src/index.js"},"dependencies":{"express":"4","pm2":"5"}}"#,
            ),
            (
                "src/index.js",
                "require('express')().listen(process.env.PORT);\n",
            ),
        ],
    );
    let (cmd, _) = crate::runtime::node_default_start_for_tests(&dir);
    assert_eq!(
        cmd,
        "NODE_ENV=production npx pm2-runtime start ./src/index.js"
    );
}

#[test]
fn env_example_is_used_when_there_is_no_env_file() {
    let dir = fixture("envex", &[
        ("package.json", r#"{"dependencies":{"express":"4","mongoose":"8"}}"#),
        (".env.example", "MONGO_URI=mongodb://mongodb:27017/app\nJWT_SECRET=bA2xcjpf8y5aSUFsNB2qN5yymUBSs6es3qHoFpGkec75RCeBb8cpKauGefw5qy4\nSENTRY_DSN=https://abc@o1.ingest.sentry.io/1\n"),
    ]);
    let p = load(&dir);
    assert_eq!(p.services[0].env_file.as_deref(), Some(".env.example"));
    let aws = crate::aws::Aws::for_tests();
    let env = crate::provision::service_env(&p, 0, &aws, &BTreeMap::new());
    assert!(
        env["MONGO_URI"].contains("127.0.0.1") || env["MONGO_URI"].contains("localhost"),
        "rewired: {}",
        env["MONGO_URI"]
    );
    assert!(
        env["SENTRY_DSN"].contains("/__ext/o1.ingest.sentry.io"),
        "external mocked, credentials dropped: {}",
        env["SENTRY_DSN"]
    );
    assert!(
        !env["SENTRY_DSN"].contains("abc@"),
        "userinfo in a URL never reaches the mock"
    );
    assert!(!env["JWT_SECRET"].is_empty(), "plain settings kept");
}

#[test]
fn outside_apis_are_rewritten_to_the_mock_and_datastores_to_local() {
    let r = crate::mock::rewrite_http("https://api.openai.com/v1").unwrap();
    assert_eq!(
        r,
        format!(
            "http://127.0.0.1:{}/__ext/api.openai.com/v1",
            crate::mock::MOCK_PORT
        )
    );
    assert_eq!(
        crate::mock::rewrite_http("http://127.0.0.1:9000/x"),
        None,
        "local stays"
    );
    assert!(
        crate::mock::rewrite_http("tanaya=https://partner.example.org/cb,rf=https://rf.io/cb")
            .unwrap()
            .contains("/__ext/rf.io/cb")
    );
    // a datastore URL the simulation does not own points at the local one; never blanked
    let dir = fixture("mockenv", &[
        ("package.json", r#"{"dependencies":{"express":"4","mongoose":"8"}}"#),
        (".env.example", "MONGO_URI=mongodb://mongodb:27017/app\nMONGO_URI_TESTS=mongodb://mongodb:27017/test\nPAYMENT_API=https://api.partner.com/v2\n"),
    ]);
    let p = load(&dir);
    let env = crate::provision::service_env(&p, 0, &crate::aws::Aws::for_tests(), &BTreeMap::new());
    assert!(
        env["MONGO_URI_TESTS"].starts_with("mongodb://127.0.0.1:27017/test"),
        "{}",
        env["MONGO_URI_TESTS"]
    );
    assert!(
        env["PAYMENT_API"].contains("/__ext/api.partner.com/v2"),
        "{}",
        env["PAYMENT_API"]
    );
    let hosts = crate::mock::mock_hosts(&[BTreeMap::from([(
        "X".to_string(),
        "https://api.partner.com/v2".to_string(),
    )])]);
    assert!(
        hosts.contains(&"api.partner.com".to_string())
            && hosts.contains(&"api.stripe.com".to_string())
    );
}

#[test]
fn mongoose_schemas_become_fake_documents() {
    let dir = std::env::temp_dir().join(format!("pv-mongo-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("src/models")).unwrap();
    std::fs::write(
        dir.join("src/models/user.model.js"),
        r#"const mongoose = require('mongoose');
const userSchema = new mongoose.Schema({
  email: { type: String, match: /^\S+@\S+\.\S+$/, required: true, unique: true },
  name: { type: String, maxlength: 128 },
  role: { type: String, enum: ['user', 'admin'], default: 'user' },
  age: Number,
}, { timestamps: true });
module.exports = mongoose.model('User', userSchema);"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("src/models/token.model.js"),
        r#"const { Schema, model } = require('mongoose');
const tokenSchema = new Schema({ token: String, userId: { type: Schema.Types.ObjectId, ref: 'User' }, expires: Date });
module.exports = model('RefreshToken', tokenSchema);"#,
    )
    .unwrap();
    let models = crate::mongoschema::models(&dir);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(models.len(), 2, "{models:?}");
    let user = models.iter().find(|m| m.name == "User").unwrap();
    assert_eq!(user.collection, "users");
    assert!(user.fields.iter().any(|(k, v)| k == "role"
        && *v == crate::mongoschema::Kind::Enum(vec!["user".into(), "admin".into()])));
    let js = crate::mongoschema::script(&models, 10);
    // users are filled before the tokens that reference them
    assert!(js.find("\"users\"").unwrap() < js.find("\"refreshtokens\"").unwrap());
    assert!(js.contains("@prodview.test"));
}

#[test]
fn express_sub_router_mounts_and_route_chains_are_resolved() {
    let d = std::env::temp_dir().join(format!("pv-exp-{}", std::process::id()));
    std::fs::create_dir_all(d.join("src/config")).unwrap();
    std::fs::create_dir_all(d.join("src/routes/v1")).unwrap();
    std::fs::write(
        d.join("src/config/express.js"),
        "const routes = require('../routes/v1');\napp.use('/v1', routes);",
    )
    .unwrap();
    std::fs::write(d.join("src/routes/v1/index.js"), "const userRoutes = require('./user.route');\nrouter.get('/status', ok);\nrouter.use('/users', userRoutes);").unwrap();
    std::fs::write(d.join("src/routes/v1/user.route.js"), "router\n  .route('/')\n  /** list */\n  .get(c.list)\n  .post(c.create);\nrouter.route('/:userId').get(c.get).delete(c.remove);").unwrap();
    let r = crate::discover::scan_source_routes(&d);
    let _ = std::fs::remove_dir_all(&d);
    for want in [
        ("get", "/v1/users"),
        ("post", "/v1/users"),
        ("get", "/v1/users/{userId}"),
        ("delete", "/v1/users/{userId}"),
        ("get", "/v1/status"),
    ] {
        assert!(
            r.contains(&(want.0.to_string(), want.1.to_string())),
            "{want:?} missing in {r:?}"
        );
    }
}

#[test]
fn single_task_severity_depends_on_explicit_replicas_or_ha_profile() {
    let sev = |p: &crate::project::Project| {
        let hub = crate::hub::Hub::new();
        let r = crate::review::review(p, &hub);
        r["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| {
                f["title"]
                    .as_str()
                    .unwrap_or("")
                    .ends_with("runs a single task")
            })
            .and_then(|f| f["severity"].as_str().map(String::from))
    };

    let auto_dir = fixture("rep-auto", &[("Dockerfile", "FROM alpine\nEXPOSE 3000\n")]);
    let mut auto_p = load(&auto_dir);
    assert_eq!(auto_p.services[0].replicas, 1);
    assert!(!auto_p.services[0].replicas_explicit);
    assert_eq!(sev(&auto_p).as_deref(), Some("medium"));
    auto_p.profile = "lean".into();
    assert_eq!(sev(&auto_p).as_deref(), Some("medium"));
    auto_p.profile = "ha".into();
    assert_eq!(sev(&auto_p).as_deref(), Some("high"));

    let omit_dir = fixture(
        "rep-omit",
        &[
            ("Dockerfile", "FROM alpine\nEXPOSE 3000\n"),
            (
                "prodview.toml",
                "name = \"omit\"\n[[service]]\nname = \"api\"\npath = \".\"\n",
            ),
        ],
    );
    let omit_p = load(&omit_dir);
    assert_eq!(omit_p.services[0].replicas, 1);
    assert!(!omit_p.services[0].replicas_explicit);
    assert_eq!(sev(&omit_p).as_deref(), Some("medium"));

    let exp_dir = fixture(
        "rep-exp",
        &[
            ("Dockerfile", "FROM alpine\nEXPOSE 3000\n"),
            (
                "prodview.toml",
                "name = \"exp\"\n[[service]]\nname = \"api\"\npath = \".\"\nreplicas = 1\n",
            ),
        ],
    );
    let exp_p = load(&exp_dir);
    assert_eq!(exp_p.services[0].replicas, 1);
    assert!(exp_p.services[0].replicas_explicit);
    assert_eq!(sev(&exp_p).as_deref(), Some("high"));
}

#[test]
fn mail_sender_address_is_sanitized_and_alt_smtp_hosts_are_rewired() {
    let dir = fixture(
        "mail-variants",
        &[
            ("Dockerfile", "FROM node:22\nEXPOSE 3000\n"),
            ("package.json", r#"{"dependencies":{"express":"4"}}"#),
            (
                ".env",
                "SMTP_EMAIL_ADDRESS=alerts@mailer.ritefood.in\nSMTP_ADDRESS=smtp.gmail.com:587\nSMTP_HOSTNAME=smtp.sendgrid.net\nMAILER_HOST=smtp.mailgun.org\n",
            ),
        ],
    );
    let p = load(&dir);
    assert!(p.mail, "alt SMTP host keys enable local mailbox");
    let aws = crate::aws::Aws::for_tests();
    let mut env = crate::provision::service_env(&p, 0, &aws, &BTreeMap::new());
    assert_eq!(env["SMTP_EMAIL_ADDRESS"], "alerts@prodview.test");
    assert_eq!(
        env["SMTP_ADDRESS"],
        format!("127.0.0.1:{}", crate::runtime::SMTP_PORT)
    );
    assert_eq!(env["SMTP_HOSTNAME"], "127.0.0.1");
    assert_eq!(env["MAILER_HOST"], "127.0.0.1");
    assert_eq!(env["SMTP_PORT"], crate::runtime::SMTP_PORT.to_string());
    assert_eq!(env["MAILER_PORT"], crate::runtime::SMTP_PORT.to_string());
    let verdict = crate::safety::check(
        &mut env,
        &[
            ("AWS_ACCESS_KEY_ID", aws.access_key.as_str()),
            ("AWS_SECRET_ACCESS_KEY", aws.secret_key.as_str()),
        ],
    );
    assert!(verdict.refused.is_empty(), "{:?}", verdict.refused);
}

#[test]
fn rolling_window_clears_recovered_chaos_errors_in_review() {
    let dir = fixture("rec-win", &[("Dockerfile", "FROM alpine\nEXPOSE 3000\n")]);
    let p = load(&dir);
    let hub = crate::hub::Hub::new();
    let now = crate::hub::now_ms();
    // 50 failures from 90s ago (outside the 60s rolling window)
    for i in 0..50 {
        hub.request(crate::hub::Request {
            ts: now - 90_000 + i * 100,
            method: "GET".into(),
            path: "/".into(),
            service: p.services[0].name.clone(),
            replica: 0,
            status: 502,
            ms: 3.0,
            bytes: 0,
            simulated: true,
            scenario: None,
        });
    }
    // 30 clean 200 OKs in the last 10s
    for i in 0..30 {
        hub.request(crate::hub::Request {
            ts: now - 10_000 + i * 200,
            method: "GET".into(),
            path: "/".into(),
            service: p.services[0].name.clone(),
            replica: 0,
            status: 200,
            ms: 4.0,
            bytes: 128,
            simulated: true,
            scenario: None,
        });
    }
    let r = crate::review::review(&p, &hub);
    let findings = r["findings"].as_array().unwrap();
    assert!(
        !findings
            .iter()
            .any(|f| f["area"] == "live" && f["severity"] == "high"),
        "recovered service should not keep a high live error finding: {findings:?}"
    );
    let pass = findings
        .iter()
        .find(|f| f["area"] == "live" && f["severity"] == "pass")
        .expect("should report live pass after recovery");
    assert!(
        pass["detail"].as_str().unwrap_or("").contains("50 earlier"),
        "{pass}"
    );
}

#[test]
fn active_chaos_msgs_keeps_ongoing_drill_beyond_ten_seconds() {
    let now = 1_000_000i64;
    let events = vec![
        serde_json::json!({"ts": now - 35_000, "until": now + 85_000, "msg": "killed svc; replacement starts in 120s"}),
        serde_json::json!({"ts": now - 35_000, "until": now - 5_000, "msg": "expired drill"}),
        serde_json::json!({"ts": now - 4_000, "msg": "recent instant event"}),
    ];
    let got = crate::rca::active_chaos_msgs(&events, now);
    assert_eq!(
        got,
        vec![
            "killed svc; replacement starts in 120s".to_string(),
            "recent instant event".to_string()
        ]
    );
}

#[tokio::test]
async fn loadgen_refuses_to_start_while_services_are_building() {
    let dir = fixture("lg-guard", &[("Dockerfile", "FROM alpine\nEXPOSE 3000\n")]);
    let p = load(&dir);
    let hub = crate::hub::Hub::new();
    let (nodes, edges) = crate::plan::build(&p);
    hub.set_graph(nodes, edges);
    let svc_id = format!("svc:{}", p.services[0].name);
    hub.update(&svc_id, "building", None, serde_json::Value::Null);
    hub.set_mock_hosts(vec!["api.openai.com".into()]);
    assert_eq!(
        hub.snapshot()["mock_hosts"],
        serde_json::json!(["api.openai.com"])
    );

    let app = crate::dashboard::App {
        hub: hub.clone(),
        loadgen: crate::traffic::LoadGen::default(),
        runner: crate::scenario::Runner::default(),
        scenarios: std::sync::Arc::new(std::sync::Mutex::new(vec![])),
        alb_port: 7780,
        mail_port: crate::runtime::MAIL_UI_PORT,
        project: p,
        faults: crate::chaos::Faults::default(),
    };
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, crate::dashboard::router(app))
            .await
            .unwrap()
    });
    let client = reqwest::Client::new();
    let res: serde_json::Value = client
        .post(format!("http://{addr}/api/loadgen"))
        .json(&serde_json::json!({"running": true, "mode": "paths", "rps": 5}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(res["ok"], false, "{res}");
    assert!(
        res["error"]
            .as_str()
            .unwrap_or("")
            .contains("still starting"),
        "{res}"
    );
    // Once the service transitions to running, the guard allows starting (then we stop it).
    hub.update(&svc_id, "running", None, serde_json::Value::Null);
    let res_ok: serde_json::Value = client
        .post(format!("http://{addr}/api/loadgen"))
        .json(&serde_json::json!({"running": true, "mode": "paths", "rps": 1, "paths": ["/"]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(res_ok["ok"], true, "{res_ok}");
    let _ = client
        .post(format!("http://{addr}/api/loadgen"))
        .json(&serde_json::json!({"running": false}))
        .send()
        .await;
}

#[test]
fn non_mongoose_mongo_schemas_prisma_and_beanie_are_parsed() {
    let dir = fixture(
        "mongo-alt",
        &[
            (
                "prisma/schema.prisma",
                "datasource db {\n  provider = \"mongodb\"\n  url = env(\"DATABASE_URL\")\n}\nenum Role {\n  USER\n  ADMIN\n}\nmodel Account {\n  id String @id @map(\"_id\")\n  email String\n  role Role\n  credits Int\n}\n",
            ),
            (
                "app/models.py",
                "from beanie import Document\n\nclass Product(Document):\n    name: str\n    price: float\n    active: bool\n",
            ),
        ],
    );
    let models = crate::mongoschema::models(&dir);
    let acct = models
        .iter()
        .find(|m| m.name == "Account")
        .expect("Prisma mongo model");
    assert_eq!(acct.collection, "accounts");
    assert!(acct.fields.iter().any(|(k, v)| k == "role"
        && *v == crate::mongoschema::Kind::Enum(vec!["USER".into(), "ADMIN".into()])));
    let prod = models
        .iter()
        .find(|m| m.name == "Product")
        .expect("Beanie Document model");
    assert_eq!(prod.collection, "products");
    assert!(prod
        .fields
        .iter()
        .any(|(k, v)| k == "price" && *v == crate::mongoschema::Kind::Num));
    let js = crate::mongoschema::script(&models, 5);
    assert!(js.contains("\"accounts\"") && js.contains("\"products\""));
}

#[test]
fn review_flags_debug_cors_dev_env_and_low_redis_hit_rate() {
    let dir = fixture(
        "rev-hygiene",
        &[
            ("Dockerfile", "FROM node:22\nEXPOSE 3000\n"),
            (".env", "DEBUG=true\nCORS_ORIGIN=*\nNODE_ENV=development\n"),
        ],
    );
    let p = load(&dir);
    let hub = crate::hub::Hub::new();
    hub.set_db(serde_json::json!({
        "redis": {"cache": {"ops": 50.0, "hit_rate": 42.0}}
    }));
    let r = crate::review::review(&p, &hub);
    let titles: Vec<&str> = r["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["title"].as_str())
        .collect();
    assert!(
        titles.iter().any(|t| t.contains("enables debug mode")),
        "{titles:?}"
    );
    assert!(
        titles
            .iter()
            .any(|t| t.contains("allows any browser origin")),
        "{titles:?}"
    );
    assert!(
        titles.iter().any(|t| t.contains("NODE_ENV=development")),
        "{titles:?}"
    );
    assert!(
        titles.iter().any(|t| t.contains("cache hit rate 42.0%")),
        "{titles:?}"
    );
}

#[test]
fn cost_custom_pricing_override_and_latency_calibration() {
    let dir = fixture(
        "cost-cal",
        &[
            ("Dockerfile", "FROM alpine\nEXPOSE 3000\n"),
            (
                "prodview.toml",
                "name = \"cal\"\nprofile = \"standard\"\n[[service]]\nname = \"api\"\npath = \".\"\n[[database]]\nname = \"db\"\nengine = \"postgres\"\n[[cache]]\nname = \"c\"\n",
            ),
            (
                "prices.json",
                r#"{"nat_gw_hour": 0.0, "fargate_vcpu_hour": 0.01}"#,
            ),
        ],
    );
    let p = load(&dir);
    let base = crate::cost::estimate_with_bytes(&p, 10.0, 2048.0);
    let custom_prices = crate::cost::load_prices(&dir.join("prices.json")).unwrap();
    let custom = crate::cost::estimate_with_prices(&p, 10.0, 2048.0, &custom_prices, "custom");
    assert!(
        custom["total"].as_f64().unwrap() < base["total"].as_f64().unwrap(),
        "custom override should lower total: {} vs {}",
        custom["total"],
        base["total"]
    );
    let cal = crate::sizing::calibrate_latency(10.0, "standard", true, true);
    assert!(
        cal["estimated_aws_intra_region_p95_ms"]["mid"]
            .as_f64()
            .unwrap()
            > 10.0
    );
    assert_eq!(cal["modeled_hops_ms"]["alb"].as_f64(), Some(2.0));
    assert_eq!(cal["modeled_hops_ms"]["db_rtt"].as_f64(), Some(1.8));
    assert_eq!(cal["modeled_hops_ms"]["cache_rtt"].as_f64(), Some(0.6));
}

#[test]
fn go_dockerfile_detects_custom_cmd_subdir() {
    let dir = fixture(
        "go-cmd",
        &[
            ("go.mod", "module example.com/app\n\ngo 1.24\n"),
            ("cmd/conduit/main.go", "package main\nfunc main() {}\n"),
        ],
    );
    let p = load(&dir);
    let df = crate::runtime::generated_dockerfile_for_tests(&p.services[0]).unwrap();
    assert!(df.contains("FROM golang:1.24-alpine"), "{df}");
    assert!(df.contains("./cmd/conduit"), "{df}");
}

#[test]
fn real_repo_bugs_cargo_bins_cgo_sqlite_spring_jdbc_and_scheme_prefixes() {
    // 1. Bare scheme prefixes & CORS allowlists are not external datastores or mock APIs.
    assert_eq!(
        crate::analyze::classify("POSTGRES_ASYNC_PREFIX", "postgresql+asyncpg://"),
        None
    );
    assert_eq!(
        crate::analyze::classify("CORS_ORIGINS", "http://localhost:3000,https://app.foo.com"),
        None
    );
    assert_eq!(
        crate::analyze::classify("DATABASE_URL", "postgresql+asyncpg://u:p@db.prod:5432/app"),
        Some("postgres")
    );

    // 2. Go SQLite enables CGO + gcc musl-dev.
    let go_dir = fixture(
        "go-sqlite",
        &[
            (
                "go.mod",
                "module example.com/gin\n\ngo 1.21\nrequire gorm.io/driver/sqlite v1.5.7\n",
            ),
            ("hello.go", "package main\nfunc main() {}\n"),
        ],
    );
    let go_p = load(&go_dir);
    let go_df = crate::runtime::generated_dockerfile_for_tests(&go_p.services[0]).unwrap();
    assert!(
        go_df.contains("CGO_ENABLED=1") && go_df.contains("gcc musl-dev"),
        "{go_df}"
    );

    // 3. Cargo workspace selects runnable binary crates, not pure libraries.
    let rs_dir = fixture(
        "rs-ws",
        &[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"crates/api-bin\", \"crates/core-lib\"]\n",
            ),
            (
                "crates/api-bin/Cargo.toml",
                "[package]\nname = \"api-bin\"\nversion = \"0.1.0\"\n",
            ),
            ("crates/api-bin/src/main.rs", "fn main() {}\n"),
            (
                "crates/core-lib/Cargo.toml",
                "[package]\nname = \"core-lib\"\nversion = \"0.1.0\"\n",
            ),
            ("crates/core-lib/src/lib.rs", "pub fn x() {}\n"),
        ],
    );
    let rs_p = load(&rs_dir);
    assert_eq!(rs_p.services.len(), 1);
    assert_eq!(rs_p.services[0].name, "api-bin");
    assert!(rs_p.services[0].context.is_some());
    let rs_df = crate::runtime::generated_dockerfile_for_tests(&rs_p.services[0]).unwrap();
    assert!(
        rs_df.contains("cargo build --release --bin api-bin"),
        "{rs_df}"
    );
    assert!(rs_df.contains("curl"), "{rs_df}");

    // 4. Spring Boot gets SPRING_DATASOURCE_URL wired to local DB port.
    let sb_dir = fixture(
        "sb-jdbc",
        &[
            ("pom.xml", "<project><dependencies><dependency><artifactId>spring-boot-starter-web</artifactId></dependency></dependencies></project>"),
            ("docker-compose.yml", "services:\n  postgres:\n    image: postgres:16-alpine\n"),
        ],
    );
    let sb_p = load(&sb_dir);
    let env =
        crate::provision::service_env(&sb_p, 0, &crate::aws::Aws::for_tests(), &BTreeMap::new());
    assert_eq!(
        env.get("SPRING_DATASOURCE_URL").map(String::as_str),
        Some(
            format!(
                "jdbc:postgresql://127.0.0.1:{}/app",
                crate::plan::db_port_for("postgres", 0)
            )
            .as_str()
        )
    );
}

#[test]
fn source_route_scanner_handles_go_gin_groups_and_spring_boot() {
    let dir = fixture(
        "go-java-routes",
        &[
            (
                "main.go",
                "package main\nfunc main() {\n  v1 := r.Group(\"/api\")\n  articles.ArticlesAnon(v1.Group(\"/articles\"))\n  articles.TagsAnon(v1.Group(\"/tags\"))\n}\n",
            ),
            (
                "articles/routers.go",
                "package articles\nfunc ArticlesAnon(router *gin.RouterGroup) {\n  router.GET(\"\", list)\n  router.GET(\"/:slug\", get)\n}\nfunc TagsAnon(router *gin.RouterGroup) {\n  router.GET(\"\", tags)\n}\n",
            ),
            (
                "src/main/java/BookController.java",
                "@RestController\n@RequestMapping(\"/api/books\")\nclass BookController {\n  @GetMapping\n  List<Book> all() {}\n  @GetMapping(\"/{id}\")\n  Book one() {}\n  @PostMapping\n  Book create() {}\n}\n",
            ),
        ],
    );
    let r = crate::discover::scan_source_routes(&dir);
    for want in [
        ("get", "/api/articles"),
        ("get", "/api/articles/{slug}"),
        ("get", "/api/tags"),
        ("get", "/api/books"),
        ("get", "/api/books/{id}"),
        ("post", "/api/books"),
    ] {
        assert!(
            r.contains(&(want.0.to_string(), want.1.to_string())),
            "{want:?} missing in {r:?}"
        );
    }
}

#[test]
fn basic_auth_candidates_reads_env_and_spring_yaml_defaults() {
    let dir = fixture(
        "basic-auth",
        &[(
            "src/main/resources/application.yml",
            "spring:\n  application:\n    name: book-api\n  security:\n    user:\n      name: ${SECURITY_USER:user}\n      password: ${SECURITY_PASSWORD:secretpw}\n",
        )],
    );
    let empty_env = BTreeMap::new();
    let got = crate::auth::basic_auth_candidates(&dir, &empty_env);
    assert_eq!(got, vec![("user".to_string(), "secretpw".to_string())]);

    let env = BTreeMap::from([
        ("SECURITY_USER".to_string(), "admin".to_string()),
        ("SECURITY_PASSWORD".to_string(), "admin123".to_string()),
    ]);
    let got2 = crate::auth::basic_auth_candidates(&dir, &env);
    assert_eq!(got2[0], ("admin".to_string(), "admin123".to_string()));
}

#[test]
fn native_mongo_collection_insert_fallback_infers_fields() {
    let dir = fixture(
        "mongo-native",
        &[(
            "src/orders.js",
            "await db.collection('orders').insertOne({ email: 'a@b.com', amount: 42, paid: true });\n",
        )],
    );
    let models = crate::mongoschema::models(&dir);
    let o = models
        .iter()
        .find(|m| m.collection == "orders")
        .expect("orders inferred");
    assert!(o
        .fields
        .iter()
        .any(|(k, v)| k == "email" && *v == crate::mongoschema::Kind::Str));
    assert!(o
        .fields
        .iter()
        .any(|(k, v)| k == "amount" && *v == crate::mongoschema::Kind::Num));
    assert!(o
        .fields
        .iter()
        .any(|(k, v)| k == "paid" && *v == crate::mongoschema::Kind::Bool));
}
