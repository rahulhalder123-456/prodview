//! The project model and its three loaders:
//! 1. `prodview.toml` (prodview's own format),
//! 2. Encore manifests (`encore.app.json` + `encore.service.json`), with a source scan
//!    for the resources the services declare,
//! 3. auto-detection from Dockerfile / package.json / pyproject / Cargo.toml / go.mod.
//!
//! A `prodview.toml` beside Encore manifests overrides what they say per service.

use anyhow::{bail, Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    Python,
    Node,
    Rust,
    Go,
    Java,
    Ruby,
    Php,
    DotNet,
    Elixir,
    Static,
    Docker,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Service {
    pub name: String,
    /// Directory holding the service (build context), absolute after loading.
    #[serde(default = "dot")]
    pub path: PathBuf,
    pub lang: Option<Lang>,
    /// Dockerfile relative to `path`; generated per language when absent.
    pub dockerfile: Option<String>,
    /// Docker build context when it is not the service folder (workspace members whose
    /// Dockerfile COPYs files from the workspace root, e.g. a root uv.lock).
    #[serde(default)]
    pub context: Option<PathBuf>,
    /// A prebuilt image to run instead of building.
    pub image: Option<String>,
    /// Port the process listens on inside the simulated VPC (also passed as PORT).
    pub port: Option<u16>,
    #[serde(default = "health_default")]
    pub health: String,
    /// Path prefixes the load balancer routes to this service.
    #[serde(default)]
    pub routes: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// .env-style file (relative to `path`) loaded into the container.
    pub env_file: Option<String>,
    /// Start command override (`sh -c`).
    pub command: Option<String>,
    #[serde(default = "replicas_default")]
    pub replicas: u32,
    #[serde(default = "cpu_default")]
    pub cpu: u32,
    #[serde(default = "mem_default")]
    pub memory: u32,
    /// Ignore any repo Dockerfile and build from prodview's generated Dockerfile instead.
    #[serde(default)]
    pub generated_dockerfile: bool,
    /// Set for services read from Encore manifests: their start command targets
    /// Encore's own image layout, so it is dropped when a Dockerfile is used.
    #[serde(skip)]
    pub from_manifest: bool,
    /// Whether `replicas`/`cpu`/`memory` were explicitly set (so checks/previews respect intent).
    #[serde(skip)]
    pub replicas_explicit: bool,
    #[serde(skip)]
    pub cpu_explicit: bool,
    #[serde(skip)]
    pub memory_explicit: bool,
    /// Detected warning if the repo's Dockerfile references missing build artifacts.
    #[serde(skip)]
    pub dockerfile_warning: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Database {
    pub name: String,
    #[serde(default = "pg")]
    pub engine: String,
    /// Env var to inject the connection URL into (every service by default).
    pub env: Option<String>,
    /// e.g. "postgresql+psycopg://{user}:{password}@{host}:{port}/{db}"
    pub url_template: Option<String>,
    /// Services that use it; empty = all.
    #[serde(default)]
    pub services: Vec<String>,
    /// SQL file (relative to the project) run once the database accepts connections.
    pub seed: Option<String>,
    /// Test-data SQL files run after `seed` (fake rows for scenarios).
    #[serde(default)]
    pub fixtures: Vec<String>,
    /// Optional migration command override run inside the first service container.
    pub migrate: Option<String>,
    /// (user, password) the app hard-codes; the local database accepts it.
    #[serde(default, skip)]
    pub app_login: Option<(String, String)>,
}

/// A user journey the traffic simulator replays: steps run in order, values saved
/// from one response feed the next ({{name}} placeholders).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Scenario {
    pub name: String,
    #[serde(default = "weight_default")]
    pub weight: f64,
    /// Pause between steps, like a person reading the page.
    #[serde(default)]
    pub think_ms: u64,
    /// Per-iteration variables, e.g. email = "doctor{{rand:1:40}}@prodview.test".
    #[serde(default)]
    pub vars: BTreeMap<String, String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default, rename = "step")]
    pub steps: Vec<Step>,
    /// Named value lists for {{pick:NAME}} (stable per virtual user).
    #[serde(default)]
    pub lists: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Step {
    pub name: Option<String>,
    #[serde(default = "get_method")]
    pub method: String,
    pub path: String,
    /// JSON body; strings inside are templated.
    pub json: Option<serde_json::Value>,
    /// Form-encoded body (`application/x-www-form-urlencoded`); values are templated.
    #[serde(default)]
    pub form: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// var = "dotted.path" into the JSON response.
    #[serde(default)]
    pub save: BTreeMap<String, String>,
    /// Expected status; default: anything below 400.
    pub expect: Option<u16>,
    /// Run only while the user has no session (login). A later 401 ends the session.
    #[serde(default)]
    pub once: bool,
    /// method = "MAIL": read the newest email to {{ident}} from the simulated mailbox
    /// and save the first capture of this regex.
    pub mailbox: Option<String>,
}

/// Fake rows generated for every empty table once the schema exists.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FakeData {
    #[serde(default = "true_")]
    pub enabled: bool,
    #[serde(default = "rows_default")]
    pub rows: u32,
}
impl Default for FakeData {
    fn default() -> Self {
        Self {
            enabled: true,
            rows: rows_default(),
        }
    }
}
fn true_() -> bool {
    true
}
fn rows_default() -> u32 {
    200
}

fn weight_default() -> f64 {
    1.0
}
fn get_method() -> String {
    "GET".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Named {
    pub name: String,
    pub env: Option<String>,
    #[serde(default)]
    pub services: Vec<String>,
    /// Secrets only: the value (or "${VAR}" read from the host env).
    pub value: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadGen {
    #[serde(default = "rps_default")]
    pub rps: f64,
    #[serde(default)]
    pub paths: Vec<String>,
    /// Concurrent virtual users when scenarios are defined.
    #[serde(default = "users_default")]
    pub users: u32,
}

fn users_default() -> u32 {
    10
}

impl Default for LoadGen {
    fn default() -> Self {
        Self {
            rps: rps_default(),
            paths: vec![],
            users: users_default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    pub name: String,
    #[serde(default = "region_default")]
    pub region: String,
    #[serde(default, rename = "service")]
    pub services: Vec<Service>,
    #[serde(default, rename = "database")]
    pub databases: Vec<Database>,
    #[serde(default, rename = "cache")]
    pub caches: Vec<Named>,
    #[serde(default, rename = "bucket")]
    pub buckets: Vec<Named>,
    #[serde(default, rename = "queue")]
    pub queues: Vec<Named>,
    #[serde(default, rename = "topic")]
    pub topics: Vec<Named>,
    #[serde(default, rename = "secret")]
    pub secrets: Vec<Named>,
    #[serde(default, rename = "cron")]
    pub crons: Vec<Named>,
    #[serde(default)]
    pub loadgen: LoadGen,
    #[serde(default, rename = "scenario")]
    pub scenarios: Vec<Scenario>,
    #[serde(default)]
    pub fakedata: FakeData,
    /// Run a simulated mailbox (Mailpit) and point the app's SMTP settings at it.
    #[serde(default)]
    pub mail: bool,
    /// "fargate" (default) or "eks": only changes the plan and the cost estimate.
    #[serde(default = "compute_default")]
    pub compute: String,
    /// Sizing profile: "lean", "standard" (default) or "ha". See sizing.rs.
    #[serde(default = "profile_default")]
    pub profile: String,
    /// Country code the data must stay in (e.g. "IN"); checked by the review.
    pub data_residency: Option<String>,
    #[serde(skip)]
    pub analysis: crate::analyze::Analysis,
    #[serde(skip)]
    pub root: PathBuf,
    #[serde(skip)]
    pub source: String,
}

fn dot() -> PathBuf {
    PathBuf::from(".")
}
fn health_default() -> String {
    "/health".into()
}
/// 0 = unset (defaults to 1 replica, marked non-explicit).
fn replicas_default() -> u32 {
    0
}
/// 0 = take the profile's task size.
fn cpu_default() -> u32 {
    0
}
fn mem_default() -> u32 {
    0
}
fn profile_default() -> String {
    "standard".into()
}
fn pg() -> String {
    "postgres".into()
}
fn rps_default() -> f64 {
    5.0
}
fn region_default() -> String {
    "us-east-1".into()
}
fn compute_default() -> String {
    "fargate".into()
}

const SKIP_DIRS: &[&str] = &[
    "node_modules",
    ".git",
    ".venv",
    "venv",
    "target",
    "dist",
    "build",
    "__pycache__",
    ".encore",
    "encore_gen",
    ".next",
    "vendor",
    "e2e",
    "tests",
    "test",
    "__tests__",
    "coverage",
    "docs",
    "examples",
    ".nx",
    ".turbo",
];

fn walk(root: &Path, depth: usize) -> impl Iterator<Item = walkdir::DirEntry> {
    WalkDir::new(root)
        .max_depth(depth)
        .into_iter()
        .filter_entry(|e| {
            !(e.file_type().is_dir()
                && SKIP_DIRS.contains(&e.file_name().to_string_lossy().as_ref()))
        })
        .filter_map(|e| e.ok())
}

pub fn load(root: &Path) -> Result<Project> {
    let root = root
        .canonicalize()
        .with_context(|| format!("no such project folder: {}", root.display()))?;
    let own = root.join("prodview.toml");
    let encore = root.join("encore.app.json").exists() || root.join("encore.app").exists();

    let mut project = if encore {
        load_encore(&root)?
    } else {
        Project {
            source: "auto-detect".into(),
            ..empty(&root)
        }
    };
    if own.exists() {
        let text = std::fs::read_to_string(&own)?;
        let mine: Project =
            toml::from_str(&text).with_context(|| format!("parsing {}", own.display()))?;
        project = if project.services.is_empty() {
            Project {
                source: "prodview.toml".into(),
                ..mine
            }
        } else {
            merge(project, mine)
        };
    }
    if project.services.is_empty() {
        project.services = autodetect(&root)?;
    }
    // journeys learned from access logs (prodview learn-flows)
    let flows = root.join("prodview.flows.toml");
    if flows.exists() {
        #[derive(Deserialize)]
        struct Flows {
            #[serde(default, rename = "scenario")]
            scenarios: Vec<Scenario>,
        }
        let f: Flows = toml::from_str(&std::fs::read_to_string(&flows)?)
            .with_context(|| format!("parsing {}", flows.display()))?;
        project.scenarios.extend(f.scenarios);
    }
    if project.services.is_empty() {
        bail!(
            "unsupported: no backend found in {}. prodview looked for package.json, pyproject.toml, requirements.txt, Pipfile, Cargo.toml, go.mod, pom.xml, build.gradle, Gemfile, composer.json, mix.exs, *.csproj, a Dockerfile or index.html (up to 3 folders deep). Describe the app in a prodview.toml to run it anyway.",
            root.display()
        );
    }
    project.root = root.clone();
    for s in &mut project.services {
        if s.path.is_relative() {
            s.path = root.join(&s.path);
        }
        s.path = s.path.canonicalize().unwrap_or(s.path.clone());
        if s.lang.is_none() {
            s.lang = detect_lang(&s.path);
        }
        if s.context.is_none()
            && s.path != root
            && s.lang == Some(Lang::Rust)
            && root.join("Cargo.toml").exists()
        {
            s.context = Some(root.clone());
        }
        if s.dockerfile.is_none() && !s.generated_dockerfile && s.path.join("Dockerfile").exists() {
            let rel_from_root = s
                .path
                .strip_prefix(&root)
                .ok()
                .map(|r| r.join("Dockerfile").to_string_lossy().replace('\\', "/"));
            let root_builds = s.path != root
                && rel_from_root
                    .as_deref()
                    .is_some_and(|rel| broken_dockerfile_reason(&root, rel).is_none());
            if let Some(reason) = broken_dockerfile_reason(&s.path, "Dockerfile") {
                if root_builds {
                    // workspace member: its Dockerfile is meant to be built from the root
                    s.dockerfile = Some("Dockerfile".into());
                    s.context = Some(root.clone());
                } else if detect_source_lang(&s.path).is_some() {
                    s.dockerfile_warning = Some(format!(
                        "Dockerfile skipped ({reason}); using generated image"
                    ));
                    s.generated_dockerfile = true;
                } else {
                    s.dockerfile_warning = Some(format!("Dockerfile may fail ({reason})"));
                    s.dockerfile = Some("Dockerfile".into());
                }
            } else {
                s.dockerfile = Some("Dockerfile".into());
            }
        }
        if s.from_manifest && s.dockerfile.is_some() {
            s.command = None;
        }
        if s.port.is_none() {
            s.port = s
                .dockerfile
                .as_ref()
                .and_then(|d| exposed_port(&s.path.join(d)))
                .or_else(|| detect_port(&s.path));
        }
    }
    let dirs: Vec<PathBuf> = project.services.iter().map(|s| s.path.clone()).collect();
    project.analysis = crate::analyze::analyze(&project.root, &dirs);
    if !project.source.contains("prodview.toml") {
        let a = project.analysis.clone();
        crate::analyze::apply(&mut project, &a);
    }
    if !crate::sizing::PROFILES.contains(&project.profile.as_str()) {
        bail!(
            "profile must be one of {:?}, got {:?}",
            crate::sizing::PROFILES,
            project.profile
        );
    }
    let size = crate::sizing::sizing(&project.profile);
    for s in &mut project.services {
        if s.replicas == 0 {
            s.replicas = 1;
        } else {
            s.replicas_explicit = true;
        }
        if s.cpu == 0 {
            s.cpu = size.task_cpu;
        } else {
            s.cpu_explicit = true;
        }
        if s.memory == 0 {
            s.memory = size.task_memory;
        } else {
            s.memory_explicit = true;
        }
    }
    if project.services.len() == 1 && project.services[0].routes.is_empty() {
        project.services[0].routes.push("/".into());
    }
    if project.loadgen.paths.is_empty() {
        project.loadgen.paths = project.services.iter().map(|s| s.health.clone()).collect();
    }
    Ok(project)
}

fn empty(root: &Path) -> Project {
    Project {
        name: root
            .file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .unwrap_or_else(|| "app".into()),
        region: region_default(),
        services: vec![],
        databases: vec![],
        caches: vec![],
        buckets: vec![],
        queues: vec![],
        topics: vec![],
        secrets: vec![],
        crons: vec![],
        loadgen: LoadGen::default(),
        scenarios: vec![],
        fakedata: FakeData::default(),
        mail: false,
        compute: compute_default(),
        profile: profile_default(),
        data_residency: None,
        analysis: Default::default(),
        root: root.to_path_buf(),
        source: String::new(),
    }
}

/// prodview.toml wins: its services replace same-named ones, its resources are added.
fn merge(mut base: Project, mine: Project) -> Project {
    for s in mine.services {
        if let Some(existing) = base.services.iter_mut().find(|e| e.name == s.name) {
            *existing = s;
        } else {
            base.services.push(s);
        }
    }
    fn add(into: &mut Vec<Named>, from: Vec<Named>) {
        for n in from {
            into.retain(|e| e.name != n.name);
            into.push(n);
        }
    }
    for d in mine.databases {
        base.databases.retain(|e| e.name != d.name);
        base.databases.push(d);
    }
    add(&mut base.caches, mine.caches);
    add(&mut base.buckets, mine.buckets);
    add(&mut base.queues, mine.queues);
    add(&mut base.topics, mine.topics);
    add(&mut base.secrets, mine.secrets);
    add(&mut base.crons, mine.crons);
    if !mine.name.is_empty() {
        base.name = mine.name;
    }
    base.region = mine.region;
    base.compute = mine.compute;
    base.profile = mine.profile;
    base.data_residency = mine.data_residency;
    base.loadgen = mine.loadgen;
    base.scenarios = mine.scenarios;
    base.fakedata = mine.fakedata;
    base.mail = mine.mail;
    base.source = format!("{} + prodview.toml", base.source);
    base
}

// ---------- Encore manifests ----------

fn load_encore(root: &Path) -> Result<Project> {
    let mut p = Project {
        source: "encore manifests".into(),
        ..empty(root)
    };
    for e in walk(root, 6).filter(|e| e.file_name() == "encore.service.json") {
        let text = std::fs::read_to_string(e.path())?;
        let v: serde_json::Value = serde_json::from_str(&text)
            .with_context(|| format!("parsing {}", e.path().display()))?;
        let dir = e.path().parent().unwrap().to_path_buf();
        let name = v["name"].as_str().unwrap_or("service").to_string();
        let lang = match v["lang"].as_str() {
            Some("python") => Some(Lang::Python),
            Some("typescript") => Some(Lang::Node),
            Some("go") => Some(Lang::Go),
            Some("rust") => Some(Lang::Rust),
            _ => None,
        };
        let mut routes = vec![];
        if let Some(exposes) = v["api"]["expose"].as_array() {
            for x in exposes {
                if let Some(path) = x["path"].as_str().or(x["src"].as_str()) {
                    let prefix = path.split('{').next().unwrap_or("/").trim_end_matches('/');
                    routes.push(if prefix.is_empty() {
                        "/".to_string()
                    } else {
                        prefix.to_string()
                    });
                }
            }
        }
        routes.sort();
        routes.dedup();
        let start = v["start"].as_array().map(|a| {
            a.iter()
                .filter_map(|x| x.as_str())
                .map(shell_quote)
                .collect::<Vec<_>>()
                .join(" ")
        });
        scan_resources(&dir, &name, &mut p);
        p.services.push(Service {
            name,
            path: dir,
            lang,
            dockerfile: None,
            context: None,
            image: None,
            port: None,
            health: health_default(),
            routes,
            env: BTreeMap::new(),
            env_file: None,
            command: start,
            replicas: replicas_default(),
            cpu: cpu_default(),
            memory: mem_default(),
            generated_dockerfile: false,
            from_manifest: true,
            replicas_explicit: false,
            cpu_explicit: false,
            memory_explicit: false,
            dockerfile_warning: None,
        });
    }
    Ok(p)
}

fn shell_quote(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_./:=".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// Finds resources declared through Encore-style SDK calls in a service's source.
fn scan_resources(dir: &Path, service: &str, p: &mut Project) {
    let pats: &[(&str, &str)] = &[
        (
            "db",
            r#"(?:postgres\.Database|SQLDatabase|sqldb\.NewDatabase|storage/postgres"[^\n]*\n[^\n]*Database)\(\s*["']([a-z0-9_-]+)["']"#,
        ),
        (
            "db",
            r#"new Database\(\s*["']([a-z0-9_-]+)["']\s*,\s*\{\s*migrations"#,
        ),
        ("cache", r#"redis\.Database\(\s*["']([a-z0-9_-]+)["']"#),
        (
            "bucket",
            r#"(?:objects\.Bucket|new Bucket|objects\.NewBucket)\(\s*["']([a-z0-9_-]+)["']"#,
        ),
        (
            "topic",
            r#"(?:pubsub\.(?:Ordered)?Topic(?:\[[^\]]*\])?|new (?:Ordered)?Topic(?:<[^>]*>)?|pubsub\.NewTopic(?:\[[^\]]*\])?)\(\s*["']([a-z0-9_-]+)["']"#,
        ),
        (
            "secret",
            r#"(?:Secret\[str\]|secret)\(\s*["']([A-Za-z0-9_]+)["']"#,
        ),
        (
            "cron",
            r#"(?:cron\.Job|new CronJob|cron\.NewJob)\(\s*["']([a-z0-9_-]+)["']"#,
        ),
    ];
    let res: Vec<(&str, Regex)> = pats
        .iter()
        .map(|(k, r)| (*k, Regex::new(r).unwrap()))
        .collect();
    for e in walk(dir, 8).filter(|e| e.file_type().is_file()) {
        let ext = e.path().extension().and_then(|x| x.to_str()).unwrap_or("");
        if !matches!(ext, "py" | "ts" | "js" | "go" | "rs") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(e.path()) else {
            continue;
        };
        for (kind, re) in &res {
            for c in re.captures_iter(&text) {
                let name = c[1].to_string();
                let named = Named {
                    name: name.clone(),
                    env: None,
                    services: vec![service.into()],
                    value: None,
                };
                match *kind {
                    "db" if !p.databases.iter().any(|d| d.name == name) => {
                        p.databases.push(Database {
                            name,
                            engine: pg(),
                            env: None,
                            url_template: None,
                            services: vec![service.into()],
                            seed: None,
                            fixtures: vec![],
                            migrate: None,
                            app_login: None,
                        })
                    }
                    "cache" => push_unique(&mut p.caches, named),
                    "bucket" => push_unique(&mut p.buckets, named),
                    "topic" => push_unique(&mut p.topics, named),
                    "secret" => push_unique(&mut p.secrets, named),
                    "cron" => push_unique(&mut p.crons, named),
                    _ => {}
                }
            }
        }
    }
}

fn push_unique(v: &mut Vec<Named>, n: Named) {
    if !v.iter().any(|e| e.name == n.name) {
        v.push(n);
    }
}

// ---------- auto-detection ----------

/// True when a service folder is only a static page: no backend manifest, no Dockerfile.
pub fn is_static_only(dir: &Path) -> bool {
    dir.join("index.html").exists()
        && ![
            "Dockerfile",
            "package.json",
            "pyproject.toml",
            "requirements.txt",
            "Pipfile",
            "Cargo.toml",
            "go.mod",
            "pom.xml",
            "build.gradle",
            "build.gradle.kts",
            "Gemfile",
            "composer.json",
            "mix.exs",
        ]
        .iter()
        .any(|f| dir.join(f).exists())
}

fn autodetect(root: &Path) -> Result<Vec<Service>> {
    let mut found: Vec<PathBuf> = vec![];
    for e in walk(root, 3).filter(|e| e.file_type().is_file()) {
        let f = e.file_name().to_string_lossy();
        if matches!(
            f.as_ref(),
            "Dockerfile"
                | "package.json"
                | "pyproject.toml"
                | "requirements.txt"
                | "Pipfile"
                | "Cargo.toml"
                | "go.mod"
                | "pom.xml"
                | "build.gradle"
                | "build.gradle.kts"
                | "Gemfile"
                | "composer.json"
                | "mix.exs"
        ) || f.ends_with(".csproj")
        {
            let dir = e.path().parent().unwrap().to_path_buf();
            // a nested match inside an already-found service belongs to it
            if !found.iter().any(|d| dir.starts_with(d)) {
                found.retain(|d| !d.starts_with(&dir));
                found.push(dir);
            }
        }
    }
    if found.is_empty() && root.join("index.html").exists() {
        found.push(root.to_path_buf());
    }
    // a root that only declares a workspace (uv/Poetry members, npm/yarn/pnpm workspaces,
    // Cargo [workspace]) is not the app: its members are. Deployable members (with a
    // Dockerfile) win; otherwise every member is a candidate.
    if found.iter().any(|d| d == root) && !root.join("Dockerfile").exists() {
        let members = workspace_members(root);
        if !members.is_empty() {
            let deployable: Vec<PathBuf> = members
                .iter()
                .filter(|m| m.join("Dockerfile").exists())
                .cloned()
                .collect();
            let cargo_bins: Vec<PathBuf> = members
                .iter()
                .filter(|m| is_cargo_binary_crate(m))
                .cloned()
                .collect();
            found.retain(|d| d != root);
            let chosen = if !deployable.is_empty() {
                deployable
            } else if root.join("Cargo.toml").exists() && !cargo_bins.is_empty() {
                cargo_bins
            } else {
                members
            };
            for m in chosen {
                if !found.contains(&m) {
                    found.push(m);
                }
            }
        }
    }
    let multi = found.len() > 1;
    Ok(found
        .into_iter()
        .map(|dir| {
            let name = dir
                .file_name()
                .map(|n| {
                    n.to_string_lossy()
                        .to_lowercase()
                        .replace([' ', '_', '.'], "-")
                })
                .unwrap_or("app".into());
            let routes = if multi && dir != root {
                vec![format!("/{name}")]
            } else {
                vec!["/".into()]
            };
            Service {
                name,
                path: dir,
                lang: None,
                dockerfile: None,
                context: None,
                image: None,
                port: None,
                health: health_default(),
                routes,
                env: BTreeMap::new(),
                env_file: None,
                command: None,
                replicas: replicas_default(),
                cpu: cpu_default(),
                memory: mem_default(),
                generated_dockerfile: false,
                from_manifest: false,
                replicas_explicit: false,
                cpu_explicit: false,
                memory_explicit: false,
                dockerfile_warning: None,
            }
        })
        .collect())
}

pub fn detect_source_lang(dir: &Path) -> Option<Lang> {
    let has = |f: &str| dir.join(f).exists();
    let has_ext = |ext: &str| {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .any(|e| e.path().extension().is_some_and(|x| x == ext))
    };
    if has("pyproject.toml") || has("requirements.txt") || has("Pipfile") {
        Some(Lang::Python)
    } else if has("package.json") {
        Some(Lang::Node)
    } else if has("Cargo.toml") {
        Some(Lang::Rust)
    } else if has("go.mod") {
        Some(Lang::Go)
    } else if has("pom.xml") || has("build.gradle") || has("build.gradle.kts") {
        Some(Lang::Java)
    } else if has("Gemfile") {
        Some(Lang::Ruby)
    } else if has("composer.json") {
        Some(Lang::Php)
    } else if has_ext("csproj") || has_ext("sln") {
        Some(Lang::DotNet)
    } else if has("mix.exs") {
        Some(Lang::Elixir)
    } else if has("index.html") {
        Some(Lang::Static)
    } else {
        None
    }
}

pub fn detect_lang(dir: &Path) -> Option<Lang> {
    if dir.join("Dockerfile").exists() {
        Some(Lang::Docker)
    } else {
        detect_source_lang(dir)
    }
}

/// Checks whether a Dockerfile has a `COPY <src> <dst>` whose local source path does
/// not exist in `dir` (for example, Nx/Maven Dockerfiles expecting prebuilt `dist/`).
pub fn broken_dockerfile_reason(dir: &Path, dockerfile: &str) -> Option<String> {
    let text = std::fs::read_to_string(dir.join(dockerfile)).ok()?;
    let ignore: Vec<String> = std::fs::read_to_string(dir.join(".dockerignore"))
        .unwrap_or_default()
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    let _ = ignore;
    for raw in text.lines() {
        let line = raw.trim();
        let rest = if line.len() >= 5 && line[..5].eq_ignore_ascii_case("COPY ") {
            &line[5..]
        } else {
            continue;
        };
        let parts: Vec<&str> = rest.split_whitespace().collect();
        if parts.iter().any(|p| p.starts_with("--from=")) {
            continue;
        }
        let non_flags: Vec<&str> = parts.into_iter().filter(|p| !p.starts_with("--")).collect();
        if non_flags.len() < 2 || non_flags[0].starts_with('[') {
            continue;
        }
        for src in &non_flags[..non_flags.len() - 1] {
            let s = src.trim_matches('"').trim_matches('\'');
            if s == "."
                || s == "./"
                || s.contains('$')
                || s.starts_with("http://")
                || s.starts_with("https://")
            {
                continue;
            }
            // For globs like `foo/*.jar`, check only the static parent directory.
            let check = s.split(['*', '?', '[']).next().unwrap_or(s);
            let check = check.trim_end_matches('/');
            if check.is_empty() {
                continue;
            }
            let p = dir.join(check);
            if !p.exists() {
                return Some(format!("COPY {s} is missing from the project folder"));
            }
        }
    }
    None
}

/// Reads `EXPOSE` from a Dockerfile, case-insensitively and resolving `ENV`/`ARG` values.
pub fn exposed_port(dockerfile: &Path) -> Option<u16> {
    let text = std::fs::read_to_string(dockerfile).ok()?;
    let env_re =
        Regex::new(r"(?i)^(?:ENV|ARG)\s+([A-Za-z_][A-Za-z0-9_]*)\s*[=\s]\s*(\S+)").unwrap();
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
    for line in text.lines() {
        let t = line.trim();
        if let Some(c) = env_re.captures(t) {
            vars.insert(
                c[1].to_string(),
                c[2].trim_matches('"').trim_matches('\'').to_string(),
            );
        }
    }
    let exp_re = Regex::new(r"(?i)^EXPOSE\s+(.+)$").unwrap();
    for line in text.lines() {
        let Some(c) = exp_re.captures(line.trim()) else {
            continue;
        };
        for tok in c[1].split_whitespace() {
            let raw = tok.split('/').next().unwrap_or("");
            let resolved =
                if let Some(var) = raw.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
                    vars.get(var).map(String::as_str).unwrap_or(raw)
                } else if let Some(var) = raw.strip_prefix('$') {
                    vars.get(var).map(String::as_str).unwrap_or(raw)
                } else {
                    raw
                };
            if let Ok(port) = resolved.parse::<u16>() {
                return Some(port);
            }
        }
    }
    None
}

/// Best-effort port detection from `.env` files and common backend entrypoints when a
/// framework hardcodes its listen port instead of honoring `PORT`.
pub fn detect_port(dir: &Path) -> Option<u16> {
    for envf in [".env", ".env.local", ".env.development"] {
        let env = crate::runtime::read_env_file(&dir.join(envf));
        for k in ["PORT", "APP_PORT", "SERVER_PORT", "HTTP_PORT"] {
            if let Some(p) = env
                .get(k)
                .and_then(|v| v.parse::<u16>().ok())
                .filter(|p| *p >= 80)
            {
                return Some(p);
            }
        }
    }
    let props = dir.join("src/main/resources/application.properties");
    if let Ok(t) = std::fs::read_to_string(props) {
        if let Some(c) = Regex::new(r"(?m)^\s*server\.port\s*=\s*(\d{2,5})")
            .unwrap()
            .captures(&t)
        {
            if let Ok(p) = c[1].parse::<u16>() {
                return Some(p);
            }
        }
    }
    let pats = [
        // Node/TS: app.listen(3000) or process.env.PORT || 3000
        Regex::new(r"\.listen\(\s*(\d{2,5})\b").unwrap(),
        Regex::new(r"PORT\s*(?:\|\||\?\?)\s*(\d{2,5})\b").unwrap(),
        // Rust axum/actix/warp: "0.0.0.0:8080" / ([0, 0, 0, 0], 8080)
        Regex::new(r"(?:0\.0\.0\.0|127\.0\.0\.1):(\d{2,5})").unwrap(),
        Regex::new(r"\(\s*\[\s*0\s*,\s*0\s*,\s*0\s*,\s*0\s*\]\s*,\s*(\d{2,5})\s*\)").unwrap(),
        // Go: ListenAndServe(":8080", ...) / .Run(":8080")
        Regex::new(r#"(?:ListenAndServe|Run|Start)\(\s*":(\d{2,5})""#).unwrap(),
    ];
    for rel in [
        "src/main.ts",
        "src/main.js",
        "src/index.ts",
        "src/index.js",
        "src/server.ts",
        "src/server.js",
        "src/app.ts",
        "src/app.js",
        "main.ts",
        "index.js",
        "server.js",
        "app.js",
        "src/main.rs",
        "src/http/mod.rs",
        "src/server.rs",
        "main.go",
        "cmd/server/main.go",
        "cmd/api/main.go",
    ] {
        let Ok(text) = std::fs::read_to_string(dir.join(rel)) else {
            continue;
        };
        let head = if text.len() > 65_536 {
            &text[..text.floor_char_boundary(65_536)]
        } else {
            &text
        };
        for re in &pats {
            if let Some(c) = re.captures(head) {
                if let Ok(p) = c[1].parse::<u16>() {
                    if p >= 80 && p != 5432 && p != 3306 && p != 6379 && p != 27017 {
                        return Some(p);
                    }
                }
            }
        }
    }
    None
}

/// True when a Cargo workspace member builds a runnable binary (not a pure library crate).
fn is_cargo_binary_crate(dir: &Path) -> bool {
    if !dir.join("Cargo.toml").exists() {
        return false;
    }
    if dir.join("src/main.rs").exists() || dir.join("src/bin").is_dir() {
        return true;
    }
    std::fs::read_to_string(dir.join("Cargo.toml"))
        .map(|t| t.contains("[[bin]]"))
        .unwrap_or(false)
}

/// Member folders a workspace root declares (globs like `apps/*` expanded one level).
pub fn workspace_members(root: &Path) -> Vec<PathBuf> {
    let read = |f: &str| std::fs::read_to_string(root.join(f)).unwrap_or_default();
    let mut patterns: Vec<String> = vec![];
    let list = |text: &str, key_re: &str| -> Vec<String> {
        Regex::new(key_re)
            .unwrap()
            .captures(text)
            .map(|c| {
                Regex::new(r#"["']([^"']+)["']"#)
                    .unwrap()
                    .captures_iter(&c[1])
                    .map(|m| m[1].to_string())
                    .collect()
            })
            .unwrap_or_default()
    };
    // pyproject (uv / Poetry / PDM) and Cargo: members = [ ... ]
    for f in ["pyproject.toml", "Cargo.toml"] {
        let t = read(f);
        if t.contains("workspace") {
            patterns.extend(list(&t, r"(?s)members\s*=\s*\[(.*?)\]"));
        }
    }
    // package.json: "workspaces": [..] or {"packages": [..]}
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&read("package.json")) {
        let w = &v["workspaces"];
        let arr = if w.is_array() {
            w.clone()
        } else {
            w["packages"].clone()
        };
        patterns.extend(
            arr.as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str().map(String::from)),
        );
    }
    // pnpm-workspace.yaml: packages: - 'apps/*'
    let pnpm = read("pnpm-workspace.yaml");
    patterns.extend(
        Regex::new(r#"(?m)^\s*-\s*["']?([^"'\n]+?)["']?\s*$"#)
            .unwrap()
            .captures_iter(&pnpm)
            .map(|c| c[1].to_string()),
    );
    let mut out = vec![];
    for pat in patterns {
        let pat = pat.trim_end_matches('/');
        if pat.starts_with('!') {
            continue;
        }
        if let Some(base) = pat.strip_suffix("/*").or_else(|| pat.strip_suffix("/**")) {
            for e in std::fs::read_dir(root.join(base))
                .into_iter()
                .flatten()
                .filter_map(|e| e.ok())
            {
                if e.path().is_dir() {
                    out.push(e.path());
                }
            }
        } else if root.join(pat).is_dir() {
            out.push(root.join(pat));
        }
    }
    out.sort();
    out.dedup();
    out
}
