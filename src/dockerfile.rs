//! Generated Dockerfiles and runtime start-command detection for each supported backend language.

use crate::project::{Lang, Service};
use anyhow::{bail, Result};
use std::path::Path;

/// How a Python web app is served: the framework's own server on `$PORT`, found by
/// looking for `x = FastAPI(` / `Starlette(` / `Quart(` / `Flask(` or a Django `manage.py`.
pub fn python_start(dir: &Path) -> (String, String) {
    if dir.join("manage.py").exists() {
        return (
            "python manage.py runserver 0.0.0.0:$PORT".into(),
            String::new(),
        );
    }
    let re = regex::Regex::new(
        r"(?m)^\s*([A-Za-z_][A-Za-z0-9_]*)\s*=\s*(FastAPI|Starlette|Quart|Flask)\(",
    )
    .unwrap();
    for file in [
        "main.py",
        "app.py",
        "server.py",
        "asgi.py",
        "wsgi.py",
        "app/main.py",
        "src/main.py",
        "api/main.py",
        "app/__init__.py",
    ] {
        let Ok(text) = std::fs::read_to_string(dir.join(file)) else {
            continue;
        };
        if let Some(c) = re.captures(&text) {
            let module = file
                .trim_end_matches(".py")
                .trim_end_matches("/__init__")
                .replace('/', ".");
            let var = &c[1];
            return if &c[2] == "Flask" {
                (
                    format!("python -m gunicorn -b 0.0.0.0:$PORT -w 2 {module}:{var}"),
                    "RUN pip install --no-cache-dir gunicorn".into(),
                )
            } else {
                (
                    format!("python -m uvicorn {module}:{var} --host 0.0.0.0 --port $PORT"),
                    "RUN pip install --no-cache-dir uvicorn".into(),
                )
            };
        }
    }
    let default = if dir.join("main.py").exists() {
        "python main.py"
    } else if dir.join("app.py").exists() {
        "python app.py"
    } else {
        "python -m app"
    };
    (default.into(), String::new())
}

fn rust_binary_name(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("Cargo.toml")).ok()?;
    let bin_re = regex::Regex::new(r#"(?s)\[\[bin\]\][^\[]*?name\s*=\s*"([^"]+)""#).unwrap();
    if let Some(c) = bin_re.captures(&text) {
        return Some(c[1].to_string());
    }
    let pkg_re = regex::Regex::new(r#"(?s)\[package\][^\[]*?name\s*=\s*"([^"]+)""#).unwrap();
    pkg_re.captures(&text).map(|c| c[1].to_string())
}

fn rust_image_tag(dir: &Path) -> String {
    let ver_re = regex::Regex::new(r#"(1\.\d+(?:\.\d+)?)"#).unwrap();
    for rel in ["rust-toolchain.toml", "rust-toolchain"] {
        if let Ok(text) = std::fs::read_to_string(dir.join(rel)) {
            if let Some(c) = ver_re.captures(&text) {
                return format!("{}-slim", &c[1]);
            }
        }
    }
    if let Ok(cargo) = std::fs::read_to_string(dir.join("Cargo.toml")) {
        if let Some(c) = regex::Regex::new(r#"(?m)^\s*rust-version\s*=\s*"(1\.\d+(?:\.\d+)?)""#)
            .unwrap()
            .captures(&cargo)
        {
            return format!("{}-slim", &c[1]);
        }
    }
    "1-slim".into()
}

fn node_image_and_native_deps(dir: &Path) -> (String, bool) {
    let text = std::fs::read_to_string(dir.join("package.json")).unwrap_or_default();
    let pkg: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    let major = pkg["engines"]["node"]
        .as_str()
        .and_then(|s| regex::Regex::new(r"(\d{2})").unwrap().captures(s))
        .and_then(|c| c[1].parse::<u32>().ok());
    let tag = match major {
        Some(m) if (16..=24).contains(&m) => format!("{m}-slim"),
        _ => "22-slim".into(),
    };
    let low = text.to_lowercase();
    let needs_gyp = [
        "\"argon2\"",
        "\"bcrypt\"",
        "\"sharp\"",
        "\"sqlite3\"",
        "\"better-sqlite3\"",
        "\"canvas\"",
        "\"re2\"",
        "\"node-sass\"",
    ]
    .iter()
    .any(|d| low.contains(d));
    (tag, needs_gyp)
}

fn go_version(dir: &Path) -> String {
    let text = std::fs::read_to_string(dir.join("go.mod")).unwrap_or_default();
    regex::Regex::new(r"(?m)^go\s+(1\.\d+)")
        .unwrap()
        .captures(&text)
        .map(|c| c[1].to_string())
        .unwrap_or_else(|| "1.23".into())
}

pub fn node_default_start(dir: &Path) -> (String, String) {
    let pkg: serde_json::Value = std::fs::read_to_string(dir.join("package.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let start = pkg["scripts"]["start"].as_str().unwrap_or("");
    let start_prod = pkg["scripts"]["start:prod"].as_str().unwrap_or("");
    let build = pkg["scripts"]["build"].as_str().unwrap_or("");
    let prisma_schema = walkdir::WalkDir::new(dir)
        .max_depth(4)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| {
            !e.path()
                .components()
                .any(|c| c.as_os_str() == "node_modules")
        })
        .find(|e| e.file_name() == "schema.prisma")
        .and_then(|e| {
            e.path()
                .strip_prefix(dir)
                .ok()
                .map(|p| p.display().to_string().replace('\\', "/"))
        });
    let prisma_step = prisma_schema
        .map(|rel| format!("RUN npx prisma generate --schema {rel} || true"))
        .unwrap_or_default();
    // pm2 daemonizes and exits, which ends a container: run it in the foreground instead
    let foreground = |script: &str| -> String {
        // `cross-env A=b cmd` is a Windows helper (often a devDependency); sh does `A=b cmd`
        let script = regex::Regex::new(r"(^|&&\s*|;\s*)cross-env\s+")
            .unwrap()
            .replace_all(script, "$1")
            .to_string();
        script
            .replace("pm2 start", "npx pm2-runtime start")
            .replace(" --no-daemon", "")
            .replace(" -d ", " ")
    };
    let cmd = if start.contains("pm2 start") || start_prod.contains("pm2 start") {
        foreground(if start_prod.contains("pm2 start") {
            start_prod
        } else {
            start
        })
    } else if !start_prod.is_empty()
        && !start_prod.contains("nodemon")
        && !start_prod.contains("watch")
    {
        // Avoid prestart:prod rebuild inside runtime if dist already built
        start_prod.to_string()
    } else if start.contains("nx serve") || build.contains("nx build") {
        "if [ -f dist/api/main.js ]; then exec node dist/api/main.js; elif [ -f dist/main.js ]; then exec node dist/main.js; else exec npm start; fi".into()
    } else if dir.join("dist/main.js").exists() {
        "node dist/main.js".into()
    } else if start.contains("nodemon") && dir.join("index.js").exists() {
        "node index.js".into()
    } else if !start.is_empty() {
        "npm start".into()
    } else if dir.join("server.js").exists() {
        "node server.js".into()
    } else {
        "node index.js".into()
    };
    (cmd, prisma_step)
}

pub fn generate(s: &Service) -> Result<String> {
    let has = |f: &str| s.path.join(f).exists();
    let cmd = |default: &str| s.command.clone().unwrap_or_else(|| default.to_string());
    let shell = |c: String| {
        format!(
            "CMD [\"sh\", \"-c\", {}]",
            serde_json::to_string(&c).unwrap()
        )
    };
    let lang = s
        .lang
        .as_ref()
        .filter(|l| **l != Lang::Docker)
        .cloned()
        .or_else(|| crate::project::detect_source_lang(&s.path));
    Ok(match lang {
        Some(Lang::Python) => {
            let install = if has("uv.lock") {
                "RUN pip install --no-cache-dir uv && uv export --frozen --no-dev --no-hashes -o /tmp/req.txt && pip install --no-cache-dir -r /tmp/req.txt"
            } else if has("poetry.lock") {
                "RUN pip install --no-cache-dir poetry && poetry config virtualenvs.create false && (poetry install --only main --no-root || poetry install --no-dev --no-root)"
            } else if has("Pipfile") {
                "RUN pip install --no-cache-dir pipenv && pipenv install --system --deploy || pipenv install --system"
            } else if has("requirements.txt") {
                "RUN pip install --no-cache-dir -r requirements.txt"
            } else {
                "RUN pip install --no-cache-dir ."
            };
            let (default, server) = python_start(&s.path);
            format!(
                "FROM python:3.12-slim\nWORKDIR /app\nENV PYTHONUNBUFFERED=1\nCOPY . .\n{install}\n{server}\n{}\n",
                shell(cmd(&default))
            )
        }
        Some(Lang::Node) => {
            let install = if has("pnpm-lock.yaml") {
                "RUN corepack enable && (pnpm install --frozen-lockfile || pnpm install)"
            } else if has("yarn.lock") && !has("package-lock.json") {
                "RUN corepack enable && (yarn install --frozen-lockfile || yarn install)"
            } else if has("bun.lockb") || has("bun.lock") {
                "RUN npm i -g bun && bun install"
            } else if has("package-lock.json") {
                "RUN npm ci || npm install --legacy-peer-deps"
            } else {
                "RUN npm install --legacy-peer-deps"
            };
            let (default_cmd, prisma_step) = node_default_start(&s.path);
            let (node_tag, needs_gyp) = node_image_and_native_deps(&s.path);
            let mut pkgs = vec![];
            if !prisma_step.is_empty() {
                pkgs.extend(["openssl", "ca-certificates"]);
            }
            if needs_gyp {
                pkgs.extend(["python3", "make", "g++"]);
            }
            let sys_deps = if pkgs.is_empty() {
                String::new()
            } else {
                format!(
                    "RUN apt-get update && apt-get install -y --no-install-recommends {} && rm -rf /var/lib/apt/lists/*\n",
                    pkgs.join(" ")
                )
            };
            format!(
                "FROM node:{node_tag}\nWORKDIR /app\n{sys_deps}COPY . .\n{install}\n{prisma_step}\nRUN npm run build --if-present\n{}\n",
                shell(cmd(&default_cmd))
            )
        }
        Some(Lang::Go) => {
            let gv = go_version(&s.path);
            let gomod = std::fs::read_to_string(s.path.join("go.mod")).unwrap_or_default();
            let needs_cgo = gomod.contains("go-sqlite3") || gomod.contains("driver/sqlite");
            let cgo_pkgs = if needs_cgo { " gcc musl-dev" } else { "" };
            let cgo_flag = if needs_cgo { "1" } else { "0" };
            let has_root_main = std::fs::read_dir(&s.path)
                .into_iter()
                .flatten()
                .filter_map(|e| e.ok())
                .any(|e| {
                    e.path().extension().is_some_and(|x| x == "go")
                        && !e.file_name().to_string_lossy().ends_with("_test.go")
                        && std::fs::read_to_string(e.path())
                            .map(|t| t.contains("package main"))
                            .unwrap_or(false)
                });
            let target = ["cmd/server", "cmd/api", "cmd/app", "."]
                .into_iter()
                .find(|p| {
                    (*p == "." && has_root_main) || (*p != "." && s.path.join(p).is_dir())
                })
                .map(String::from)
                .or_else(|| {
                    std::fs::read_dir(s.path.join("cmd"))
                        .into_iter()
                        .flatten()
                        .filter_map(|e| e.ok())
                        .find(|e| e.path().is_dir() && e.path().join("main.go").exists())
                        .map(|e| format!("cmd/{}", e.file_name().to_string_lossy()))
                })
                .unwrap_or_else(|| ".".into());
            let pkg_path = if target == "." {
                ".".into()
            } else {
                format!("./{target}")
            };
            format!(
                "FROM golang:{gv}-alpine AS b\nRUN apk add --no-cache git ca-certificates{cgo_pkgs}\nWORKDIR /src\nCOPY . .\nRUN CGO_ENABLED={cgo_flag} go build -o /app {pkg_path}\nFROM alpine:latest\nRUN apk add --no-cache ca-certificates\nCOPY --from=b /app /app\nCMD [\"/app\"]\n"
            )
        }
        Some(Lang::Rust) => {
            let rust_tag = rust_image_tag(s.context.as_deref().unwrap_or(&s.path));
            let offline = if has(".sqlx")
                || has("sqlx-data.json")
                || s.context
                    .as_ref()
                    .is_some_and(|c| c.join(".sqlx").exists() || c.join("sqlx-data.json").exists())
            {
                "ENV SQLX_OFFLINE=true\n"
            } else {
                ""
            };
            let bin_name = rust_binary_name(&s.path);
            let build_flag = match (&s.context, &bin_name) {
                (Some(_), Some(name)) => format!(" --bin {name}"),
                _ => String::new(),
            };
            let copy_bin = match bin_name {
                Some(name) => format!("cp target/release/{name} /app"),
                None => "find target/release -maxdepth 1 -type f -executable ! -name '*.so' ! -name '*.d' -exec cp {} /app \\; -quit".into(),
            };
            format!(
                "FROM rust:{rust_tag} AS b\nRUN apt-get update && apt-get install -y --no-install-recommends pkg-config libssl-dev ca-certificates curl && rm -rf /var/lib/apt/lists/*\nWORKDIR /src\nCOPY . .\n{offline}RUN cargo build --release{build_flag} && {copy_bin}\nFROM debian:bookworm-slim\nRUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libssl3 && rm -rf /var/lib/apt/lists/*\nCOPY --from=b /app /app\n{}\n",
                shell(cmd("/app"))
            )
        }
        Some(Lang::Java) => {
            if has("pom.xml") {
                "FROM maven:3.9-eclipse-temurin-21 AS b\nWORKDIR /src\nCOPY . .\nRUN mvn -B -DskipTests package\nFROM eclipse-temurin:21-jre\nWORKDIR /app\nCOPY --from=b /src/target/*.jar /app/app.jar\nCMD [\"sh\", \"-c\", \"java -Dserver.port=${PORT:-8080} -jar /app/app.jar\"]\n".into()
            } else {
                "FROM gradle:8-jdk21 AS b\nWORKDIR /src\nCOPY . .\nRUN gradle --no-daemon bootJar || gradle --no-daemon jar\nFROM eclipse-temurin:21-jre\nWORKDIR /app\nCOPY --from=b /src/build/libs/*.jar /app/app.jar\nCMD [\"sh\", \"-c\", \"java -Dserver.port=${PORT:-8080} -jar /app/app.jar\"]\n".into()
            }
        }
        Some(Lang::Ruby) => format!(
            "FROM ruby:3.3-slim\nRUN apt-get update && apt-get install -y --no-install-recommends build-essential libpq-dev ca-certificates && rm -rf /var/lib/apt/lists/*\nWORKDIR /app\nCOPY . .\nRUN bundle install\n{}\n",
            shell(cmd("bundle exec rails server -b 0.0.0.0 -p $PORT"))
        ),
        Some(Lang::Php) => format!(
            "FROM php:8.3-cli\nRUN apt-get update && apt-get install -y --no-install-recommends unzip git libpq-dev && docker-php-ext-install pdo pdo_pgsql pdo_mysql && rm -rf /var/lib/apt/lists/*\nCOPY --from=composer:2 /usr/bin/composer /usr/bin/composer\nWORKDIR /app\nCOPY . .\nRUN composer install --no-interaction --prefer-dist\n{}\n",
            shell(cmd("php artisan serve --host=0.0.0.0 --port=$PORT"))
        ),
        Some(Lang::DotNet) => format!(
            "FROM mcr.microsoft.com/dotnet/sdk:8.0 AS b\nWORKDIR /src\nCOPY . .\nRUN dotnet publish -c Release -o /out\nFROM mcr.microsoft.com/dotnet/aspnet:8.0\nWORKDIR /app\nCOPY --from=b /out .\n{}\n",
            shell(cmd("exec dotnet \"$(ls *.dll | grep -v -E \"(Microsoft|System)\\.\" | head -n1)\" --urls http://0.0.0.0:$PORT"))
        ),
        Some(Lang::Elixir) => format!(
            "FROM elixir:1.17-alpine\nWORKDIR /app\nCOPY . .\nRUN mix local.hex --force && mix local.rebar --force && mix deps.get && mix compile\n{}\n",
            shell(cmd("mix phx.server"))
        ),
        Some(Lang::Static) => {
            "FROM nginx:alpine\nCOPY . /usr/share/nginx/html\nRUN sed -i \"s/listen  *80;/listen ${PORT};/\" /etc/nginx/conf.d/default.conf\nCMD [\"sh\", \"-c\", \"sed -i \\\"s/listen .*;/listen ${PORT};/\\\" /etc/nginx/conf.d/default.conf && nginx -g 'daemon off;'\"]\n".to_string()
        }
        _ => bail!("{}: no Dockerfile and no recognised language; set `dockerfile` or `image` in prodview.toml", s.name),
    })
}
