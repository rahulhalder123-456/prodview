# prodview (public beta)

Production rehearsal for the backend you already have: see how it behaves under real
traffic, failures and growth, on your own machine, before your users do.

> **Beta.** Verified on the projects listed under *Compatibility*. Every number is a
> **laptop simulation**: latency and cost figures show relative behaviour and
> bottlenecks, not what your real AWS bill or real cloud latency will be.

## Quick start

```
cd your-backend
prodview doctor      # verify Docker, cached images, and ports
prodview analyze     # what it found; starts nothing
prodview             # run it; dashboard at http://127.0.0.1:7700, Ctrl+C removes everything
prodview check       # CI: run every journey for 60 s, print a score, exit 1 on high findings or failing journeys
```

If your terminal says `prodview` is not recognized right after installing, the
terminal predates the PATH change: restart VS Code or the terminal.

## What it runs on your machine, and what it never touches

Before starting, prodview prints exactly what it will do. It builds your Dockerfile (or
a generated image), runs containers for your services, a local Postgres/MySQL/MongoDB/Redis
with fake data, the AWS Emulator and a local mailbox, all listening on `127.0.0.1` only.

- **Network egress isolation (on by default)**: all simulation containers share an internal
  Docker network (`pv-<project>-net`) with no route or DNS to the internet or host LAN; a
  tiny loopback-only ingress proxy (`socat`) exposes only the dashboard target, emulator,
  and mailbox UI on `127.0.0.1`. Pass `--allow-egress` only if you intentionally need
  outbound internet inside the simulation.
- **Safety guard (`src/safety.rs`)**: checks every service's final environment AND the
  image's baked `ENV` before anything starts:
  - a database, cache, broker or SMTP address that is not local (including multi-host URLs,
    `?host=`/`?hostaddr=`, JDBC `;serverName=`, split `*_HOST`/`*_HOSTNAME`/`*_SERVER`/`*_ADDR`)
    → **refused** (override with `--allow-external` only if you really mean it);
  - live credentials (AWS `AKIA`/`ASIA` + companion `AWS_SECRET_ACCESS_KEY`/`AWS_SESSION_TOKEN`,
    Stripe/Razorpay live keys, SendGrid, Slack, GitHub, GitLab, Twilio, OpenAI `sk-proj-`,
    Anthropic `sk-ant-`, Google `AIza`, npm, PyPI, HuggingFace) → **blanked**;
  - `AWS_ENDPOINT_URL*` (including baked image `ENV`) → forced back to the local emulator;
  - other non-local `http(s)`/`ws(s)`/`grpc(s)` endpoints (including embedded URLs inside
    compound values) → warned, routed to the local mock (`src/mock.rs`) for HTTP/WS URLs and
    well-known SDK hosts, and blocked from reaching the internet by egress isolation.
- **Host privacy**: container environments are passed via a temporary `0600` `--env-file`
  (deleted right after `docker run`), never on CLI arguments. The dashboard rejects
  non-loopback `Host` headers and cross-origin mutating requests.

See [docs/safety.md](docs/safety.md), [docs/ci.md](docs/ci.md), [docs/architecture.md](docs/architecture.md), and [docs/pricing.md](docs/pricing.md) for details.

Email goes to the local mailbox (http://127.0.0.1:18025). `prodview learn` reads only
aggregates from a database you point it at, never rows, identities or free text.

## Compatibility (verified)

| Project | Stack | Detected | Ran | Login inferred | Journeys |
|---|---|---|---|---|---|
| OneHealth | FastAPI, Postgres, Redis, alembic | yes | yes | OTP via response field | 100% |
| RiteFood | LoopBack/Node, Postgres, `npm run migrate` + SQL | yes | yes | OTP via email | 100% |
| agrotick backend | FastAPI, SQL migrations | yes | yes (app's own missing `boto3` found) | — | — |
| RealWorld FastAPI | FastAPI, Postgres, alembic | yes | no: the repo's own Dockerfile no longer builds (pins Poetry 1.1); prodview reports it. Also exposed a 32-char AWS name limit, now fixed | — | — |
| RealWorld Express | Express, Prisma, Postgres | yes | **yes** (auto-skipped broken Nx Dockerfile, Prisma OpenSSL, 8 tables migrated, 1,480 fake rows, 20 routes via source scan, egress isolated; `check` exit 0, score 82/100) | no OpenAPI/secret | **100%** (p95 8.6 ms laptop) |
| nodejs-express-sequelize-mysql | Express, Sequelize, MySQL | yes | **yes** (hard-coded MySQL login accepted locally, 1 table, 200 fake rows, 7 routes via source scan) | none | **100%** (788/788 ok, p95 2.2 ms laptop) |
| express-rest-boilerplate | Express, Mongoose, MongoDB | yes | **yes** (Dockerfile fallback, 3 mongoose collections, 600 fake docs, 15 routes via source scan) | signup + login (`POST /v1/auth/register` → `/login`) | **100%** (122/122 public, 232/232 signed-in, p95 4.7 ms laptop) |
| Go Gin RealWorld (`conduit-api`) | Go 1.21, Gin, SQLite (CGO) | yes | **yes** (generated CGO Dockerfile, 22 routes via Go Gin group scan, egress isolated; `check` exit 0, score 84/100) | no SQL DB attached | **100%** (98/98 ok, 216 reqs, p95 2.1 ms laptop) |
| Spring Boot REST (`spring-boot-rest-api-postgresql`) | Java 17, Spring Boot 4.0.2, Postgres 16 | yes | **yes** (Dockerfile build, `SPRING_DATASOURCE_URL` auto-wired, 2 tables / 400 fake rows, `/v3/api-docs` 5 ops; `check --require-journeys` exit 0, score 76/100, caught p95 727 ms) | HTTP Basic Auth (`user` on `/api/books`) | **100%** (95/95 ok, 105 reqs, 2.1 KB/req observed) |
| Rust Axum (`rust-rest-api-server`) | Rust, Axum 0.7, SQLx 0.8, Postgres, Utoipa | yes | **yes** (generated Dockerfile with `curl`, `migrations/` applied, 200 fake rows, `/apidoc/openapi.json` 3 ops; `check` exit 0, score 82/100) | none | **100%** (197/197 ok, 211 reqs, p95 1.6 ms laptop) |
| RealWorld Rust (`realworld-rust-axum-sqlx`) | Rust workspace, axum 0.5 / sqlx 0.5, Postgres | yes | analyze only (binary-crate filter selects `conduit-bin`/`conduit-web`, skips 4 library crates; repo pins 2022 `sqlx 0.5`) | — | — |
| FastAPI-boilerplate | FastAPI, Postgres, Redis, alembic | yes | analyze verified (`CORS_ORIGINS` and `POSTGRES_ASYNC_PREFIX` no longer misclassified) | — | — |
| RealWorld NestJS | NestJS 7 (2020), TypeORM, MySQL | yes | partial (`mysql:8` boots isolated; repo's 2020 `argon2@0.26.2` hits npm 10 crash on Node 22) | — | — |
| RealWorld axum (legacy) | Rust axum / sqlx 0.5 (2021), Postgres | yes | partial (`HMAC_KEY` synthesized, port 8080 detected; repo's 2021 `sqlx-core` fails on Rust 1.94) | — | — |
| RealWorld Django | Django 1.10 (2017) | yes | not yet (targets EOL Python/Django 1.10) | — | — |

## Limits

- Fake data supports **Postgres** (with optional `learn` profiles), **MySQL** (schema-aware `fill_mysql`), and **MongoDB** (generated from Mongoose schemas, Prisma `provider = "mongodb"` models, Python Beanie/MongoEngine `Document` classes, and native `.collection().insertOne()` fallback in `src/mongoschema.rs`).
- Outside API mocking (`src/mock.rs`) answers 26 built-in SDK hosts plus env-referenced HTTP/WS hosts locally and supports `api_slow`/`api_down` chaos drills, with generic shapes rather than full vendor SDK semantics.
- Tested on **Windows** (`68/68` tests, clippy `1.94.1` clean) and **Linux (WSL + Docker)** (`68/68` tests in `0.50 s`, clippy `1.98.0` clean, release build, Postgres migrations, fake data, API discovery). **macOS** has not been run on a native host yet. GitHub Actions workflows (`.github/workflows/ci.yml`, `.github/workflows/release.yml`) are ready, pending account-level Actions reinstatement on GitHub.
- `scripts/package.ps1` packaged/SHA-256-verified/extracted/ran `prodview 0.1.0` locally, `install.ps1` SHA-256 tamper verification passed, and `install.sh` + `scripts/package.sh` passed `sh -n` in WSL; no tagged GitHub Release has been published yet.
- The emulator records ECS tasks but does not run them; prodview runs the containers. Real AWS behaviour such as IAM enforcement, autoscaling, latency between zones, and managed failover is not reproduced.
- The emulator issues new credentials and a new certificate on every start, so every `up` provisions a fresh environment; databases start empty unless seeded or migrated.
- Not simulated yet: WebSockets, queue consumers and cron workers, GraphQL/gRPC.
- Access logs carry no request bodies, so `learn-flows` replays reads only.
- The cost table uses approximate list prices (`2026-Q4`) kept in `src/sizing.rs` / `src/cost.rs`, not live AWS billing (override with `prodview cost --pricing-file prices.json`).
- `check` measures a laptop and emits a hop-budget `latency_calibration` model (`ALB + intra-region DB/cache RTT`); use `--baseline` / `.prodview/last-check.json` to compare before/after a change, not to size production.

## Install

- From source: `cargo install --path . --locked`
- Scripts: `./install.sh` (Linux/macOS) or `./install.ps1` (Windows); set `PRODVIEW_REPO=<owner/repo>` to download tagged release binaries from GitHub Releases.

`prodview up` reads your project, plans the AWS environment it would run in, creates
that environment in the local [AWS Emulator](https://github.com/aws/aws-emulator),
runs your services and their datastores in Docker inside it, and opens a dashboard
that shows the whole architecture and every request flowing through it in real
time, along with logs and an estimate of what the same setup would cost on AWS.
Nothing touches a real AWS account.

## Requirements

- Docker Desktop, running.
- Internet access the first time, to build the emulator image and pull `postgres`/`redis`.

## Zero config

Run `prodview` with no arguments in a backend folder. It works out the rest:

- **Architecture**: services from Dockerfiles and manifests, frameworks from
  dependencies, datastores from `docker-compose`, `.env*` files and drivers, external
  systems (partner APIs, other databases, SMTP) from env values.
- **Isolation**: every external system is blanked inside the simulation; email goes to
  a simulated mailbox (Mailpit, `http://127.0.0.1:18025`) instead of a real server.
- **Schema**: the project's own migrations (alembic, Django, Prisma, or `.sql` files in
  `migrations/`, `db/migrations/` …) when the database is empty.
- **Fake data**: every empty table, in foreign-key order, from the live catalog
  (types, lengths, enums, CHECK lists, unique keys) and column names.
- **API**: the OpenAPI document is read; public endpoints are probed (the document
  can be wrong) and become a journey.
- **Login**: inferred from the API, no config. The operation returning a token is the
  login; its inputs come from the database (users' emails), a code from an earlier
  response (dev mode) or from the email the app sent, or a known password set on the
  fake users. If none works but the signing secret is in `.env`, tokens are minted
  (claims taken from the source, confirmed against a "me" endpoint). Authenticated
  reads are replayed once with the real token and kept only if this kind of user may
  call them; `{id}` comes from the list one level up.

`prodview analyze` prints what was found without starting anything.

**No AI is involved anywhere.** Everything above, the root-cause analysis and the
learning below are deterministic rules, statistics and search: the same project
gives the same result.

## Root-cause analysis

Every 5 s prodview records latency, errors, traffic, each journey step, database time
per SQL statement (from `pg_stat_statements`), CPU of each container against its
limit, concurrent users and chaos events. When p95 or the error rate leaves its
baseline it explains the incident with numbers on the Review tab, e.g.

```
p95 latency 3279 ms (baseline 14 ms, 239.7×)
- concurrent users 10 → 80 (8.0×) but throughput only 1.1×: the service is saturated
- pv-onehealth-svc-onehealth-0 uses 103% of its 0.25 vCPU limit: CPU-bound
- step slowed: /appointments/ 14 → 2701 ms
- 57% of the extra database time is `SELECT appointments…` (correlation with p95 r = 0.90)
```

## Learning from real data (opt-in)

```
prodview learn [DIR] [--from DATABASE_URL]      # statistics of a dev database
prodview learn-flows [DIR] --log access.log     # user journeys from access logs
```

`learn` reads **aggregates only**: null rates, category frequencies (values shared by
at least 5 rows), numeric and date deciles, hour-of-day mix, children per parent, and
which category values occur together. Identity, contact and free-text columns and ids
are never read. The profile stays in `.prodview/profile.json`; fake data then follows
the real proportions and combinations.

`learn-flows` parses nginx/Apache, uvicorn/gunicorn or JSON-line logs, groups requests
into sessions (same client, < 30 min apart), turns ids into `{id}`, and counts which
page follows which (a Markov chain). The most likely journeys, with their real share
of sessions and median think time, go to `prodview.flows.toml`. At run time the
inferred login is put in front of them, and each `{id}` is taken from what that user
just saw (the list one level up, or a `patientId`-style field), as a person clicks.

## Commands

```
prodview plan [DIR]            # the AWS environment the project would get
prodview cost [DIR] [--rps N] [--pricing-file prices.json]  # monthly AWS estimate (fixed + traffic-driven)
prodview up   [DIR]            # build, provision, run, open the dashboard; Ctrl+C tears down
prodview down [DIR]            # remove the project's containers
prodview init [DIR]            # write a prodview.toml from what was detected
```

`up` options: `--port 7700` (dashboard), `--alb-port 7780` (load balancer),
`--aws-port 9297` (emulator), `--no-build` (reuse images), `--traffic` (start the
simulator immediately), `--no-open`.

Send your own requests to the load balancer at `http://127.0.0.1:7780`; they show up
on the dashboard next to simulated traffic.

## How a project is read

1. **`prodview.toml`** in the project root (see below). It always wins.
2. **Encore manifests** (`encore.app.json` + every `encore.service.json`): services,
   languages, start commands and gateway routes. Resources the code declares with
   Encore-style SDK calls (`postgres.Database("x")`, `Bucket("x")`, `Topic("x")`,
   `redis.Database("x")`, secrets, cron jobs) are found by scanning the source.
3. **Auto-detection**: every folder (up to 3 levels deep) with a `Dockerfile`,
   `package.json`, `pyproject.toml`/`requirements.txt`, `Cargo.toml` or `go.mod`
   becomes a service; a lone `index.html` becomes a static site. With several
   services each is routed at `/<name>`.

A service with a Dockerfile is built from it; otherwise an image is generated for its
language (Python, Node, Go, Rust, static). Each process gets `PORT` (and
`ENCORE_LISTEN_ADDR`) and must listen on it, or set `port` to what it listens on.

## What gets simulated

| Production piece | In the emulator | Actually running |
|---|---|---|
| VPC, 2 AZs, public/compute/storage subnets, IGW, NAT, security groups | created | one shared network namespace |
| Application Load Balancer, listener, target groups | created | prodview's own balancer on :7780 (round robin, per-request timing) |
| ECS cluster (Fargate), task definitions, services, IAM execution role | created | one Docker container per replica, with CPU/memory limits |
| ECR repository, CloudWatch log group per service | created | logs streamed to the dashboard |
| RDS (Postgres/MySQL) | instance recorded | `postgres:17` / `mysql:8` container |
| MongoDB / DocumentDB | modeled in cost/review | `mongo:7` container (Mongoose fake data) |
| ElastiCache Redis | replication group recorded | `redis:7` container |
| S3, SQS (+DLQ), SNS, Secrets Manager | created | served by the emulator |
| EKS (`compute = "eks"`) | drawn and priced only | containers still run on Docker |

A resource the emulator does not implement is shown as **emulated only** instead of
stopping the run.

Services receive `AWS_ENDPOINT_URL`, the emulator's CA (`AWS_CA_BUNDLE`,
`NODE_EXTRA_CA_CERTS`) and its credentials, which replace any real AWS keys from an
env file, so SDKs talk to the emulator unchanged. Datastore URLs are injected as
`DATABASE_URL` / `REDIS_URL`, resource names as `S3_BUCKET`, `QUEUE_URL`,
`TOPIC_ARN` (suffixed with the resource name when there are several).

## prodview.toml

```toml
name = "shop"
region = "us-east-1"
compute = "fargate"            # or "eks"

[[service]]
name = "api"
path = "backend"               # build context
port = 8000                    # what the process listens on
health = "/health"
routes = ["/api"]              # load balancer path prefixes
replicas = 2
cpu = 512                      # Fargate units (1024 = 1 vCPU)
memory = 1024                  # MiB
env_file = ".env"
command = "exec uvicorn app.main:app --host 0.0.0.0 --port $PORT"   # optional
# dockerfile = "Dockerfile.prod"   image = "nginx:alpine"

[service.env]
UPLOADS_BUCKET = "${S3_BUCKET}"  # reference wired values or host env vars

[[service]]
name = "web"
path = "frontend"
routes = ["/"]

[[database]]
name = "shop"
engine = "postgres"            # or "mysql"
env = "DATABASE_URL"
url_template = "postgresql+psycopg://{user}:{password}@{host}:{port}/{db}"
seed = "db/schema.sql"         # optional, run once the database is up
services = ["api"]             # default: every service

[[cache]]
name = "sessions"
env = "REDIS_URL"

[[bucket]]
name = "uploads"

[[queue]]
name = "emails"

[[topic]]
name = "orders"

[[secret]]
name = "STRIPE_KEY"
value = "${STRIPE_TEST_KEY}"   # read from the host env, never stored here

[loadgen]
rps = 10
paths = ["/api/health", "/"]
```

## Dashboard

- **Architecture**: every resource by tier with its live status and emulator id;
  click one for details. Requests animate from the internet through the balancer
  into the replica that served them (green 2xx/3xx, amber 4xx, red 5xx).
- **Traffic**: per-service req/s, p50/p95 latency, errors, and the latest requests;
  start or stop the traffic simulator.
- **Logs**: live logs of every service, database and cache.
- **Cost**: monthly AWS estimate, recalculated from live traffic.
- **Resources** and **Timeline**: the full inventory and the bring-up history.

## Profiles

`profile` in prodview.toml sets how big and how redundant the environment is. The
diagram, what gets provisioned and the cost estimate all follow it, and the Cost tab
prices the same app under every profile.

| | lean | standard (default) | ha |
|---|---|---|---|
| Database | db.t4g.small, single-AZ | db.t4g.medium, Multi-AZ | db.m5.large, Multi-AZ |
| Cache | 1 × cache.t4g.micro | 2 × cache.t4g.small | 2 × cache.m6g.large |
| Outbound | NAT instance (t4g.nano) | 1 NAT gateway | NAT gateway per AZ |
| S3 gateway endpoint | yes | yes | yes |
| Tasks (default size) | 0.25 vCPU / 0.5 GB, ARM | 0.5 vCPU / 1 GB, ARM | 1 vCPU / 2 GB, x86 |
| Backups | 7 days, point-in-time | 7 days | 14 days |

`cpu`/`memory` set on a service override the profile's task size.

## Review

`prodview review [DIR]` and the dashboard's **Review** tab check the design the way a
senior reviewer would and score it out of 100: data residency (`data_residency =
"IN"` etc.), single points of failure, single-AZ databases, oversized instances for
the observed traffic, NAT cost, x86 vs ARM, a missing WAF, secrets kept in env files,
anything the emulator refused to provision (it would fail on AWS too), and live
error rate and latency. Each finding carries the fix and, where it applies, the
monthly saving. It also lists when to scale up.

## User journeys

`[[scenario]]` blocks describe what real users do, step by step. Virtual users replay
them through the load balancer, each with its own client IP and its own identity,
carrying values from one response into the next request:

```toml
[[scenario]]
name = "Doctor logs in and checks the day"
weight = 3                       # how often, relative to other journeys
think_ms = 800                   # pause between steps
vars = { email = "doctor{{vu:1:40}}@prodview.test" }   # stable per user
headers = { Authorization = "Bearer {{token}}" }

  [[scenario.step]]
  name = "request OTP"
  once = true                    # login: only until the user has a session
  method = "POST"
  path = "/auth/send-otp"
  json = { email = "{{email}}" }
  save = { otp = "devCode" }     # dotted path into the JSON response

  [[scenario.step]]
  name = "today's appointments"
  path = "/appointments/today"
```

Templates: `{{var}}`, `{{vu}}`, `{{vu:A:B}}`, `{{rand:A:B}}`, `{{ip}}`, `{{uuid}}`.
A 401 ends the user's session, so they log in again, as with real token expiry.
The Traffic tab shows each journey's completion rate and per-step p50/p95 and errors.

`[[database]] fixtures = ["file.sql"]` loads fake test data after the schema.

## Traffic shapes

Steady, ramp, **Black Friday** (quiet, doors open, peak, long tail), **flash crowd**
(near zero, then everyone at once), **daily wave**, **thundering herd** (every user on
the same second) and **retry storm** (failed requests retried at once, 3×). Set the
peak users and the cycle length in the Traffic tab.

## Chaos drills

The Chaos tab breaks one piece while traffic runs, then recovers by itself: kill a
task (ECS replaces it), zone outage, database down, database slow, flush the cache,
cache down, outside API slow/down (`api_slow`/`api_down`), slow responses or an error
burst injected at the load balancer, and a rolling deploy. The load balancer health-checks every task like an ALB target group
(unhealthy after 2 failed checks, back after 2 passing ones), so you see the real
detection window, not a permanent 50% failure.

## Database tab

Live from Postgres's own statistics (`pg_stat_statements`, `pg_stat_user_tables`):
queries/s, transactions/s, rows read and written per second, buffer-cache hit rate,
connections, the top queries by total time, and per-table rows, full scans versus
index scans and size. Redis shows ops/s, hit rate, keys and memory. The Review tab
turns these into findings (slow queries, missing indexes, connection pressure,
failing journeys) and flags settings that would let the simulation reach real
external systems.

## Cost estimate

Prices are approximate on-demand list prices (`2026-Q4`, scaled by region in `src/sizing.rs` /
`src/cost.rs`); they are not fetched live. Response payload size uses observed traffic bytes
when available (falling back to ~10 KB per request) and includes a low/mid/high uncertainty
range. Treat it as an order of magnitude.

## Build

```
cargo build --release
```
