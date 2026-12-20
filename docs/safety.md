# Safety & Isolation Model

`prodview` runs untrusted or production-configured backend code locally. Its goal is to ensure a simulation never touches real databases, queues, mail servers, billing keys, or third-party APIs.

## Layers of defense

1. **Docker internal network (default)** — All simulation containers (`aws-emulator`, app replicas, Postgres/MySQL/MongoDB, Redis, Mailpit) share an isolated `--internal` Docker bridge (`pv-<project>-net`) with no default route and no DNS to the internet or host LAN. A minimal dual-homed loopback ingress proxy (`pv-<project>-ingress`, `socat` on Alpine) forwards only `127.0.0.1` ports for the dashboard's ALB target, AWS Emulator, and Mailpit UI into the internal network. Pass `--allow-egress` only if you intentionally want outbound internet access.
2. **Pre-flight safety guard (`src/safety.rs`)** — Before each service starts, both the resolved container environment and the image's baked `ENV` are checked:
   - Datastore/broker/SMTP URLs and split host variables (`DB_HOST`, `DB_HOSTNAME`, `DB_SERVER`, `PGHOST`, `MONGO_ADDR`, `KAFKA_BROKERS`, `SMTP_HOST`, `jdbc:postgresql://...`, `jdbc:sqlserver://...`, multi-host authorities, `?host=`, `?hostaddr=`) must resolve only to local/RFC 2606 names. Otherwise startup is refused (override with `--allow-external`).
   - Live credential shapes (`AKIA`/`ASIA` + companion `AWS_SECRET_ACCESS_KEY`/`AWS_SESSION_TOKEN`, `sk_live_`, `rk_live_`, `pk_live_`, `rzp_live_`, `SG.`, `xoxb-`/`xoxp-`/`xoxa-`/`xoxr-`, `ghp_`/`gho_`/`ghs_`/`ghu_`/`github_pat_`, `glpat-`, `sk-proj-`, `sk-ant-`, `sk-svcacct-`, `AIza...`, `npm_`, `pypi-`, `hf_`, Twilio `AC...`, legacy `sk-...`) are blanked unless they match the exact credential issued by the local AWS Emulator.
   - `AWS_ENDPOINT_URL` and any `AWS_ENDPOINT_URL_*` (including baked image `ENV`) are forced back to the local AWS Emulator.
   - Non-local `http(s)`, `ws(s)`, and `grpc(s)` URLs (including embedded URLs inside compound values) are warned and blocked by egress isolation.
3. **Host process privacy** — Container environments are passed via a temporary `0600` `--env-file` deleted immediately after `docker run`, never via `-e KEY=VAL` on the host command line.
4. **Dashboard loopback guard** — The local dashboard rejects non-loopback `Host` headers and cross-origin mutating requests (CSRF / DNS-rebinding defense).
5. **Email capture** — Detected SMTP hosts and `SMTP_URL`/`MAIL_URL` are rewritten to the local Mailpit container (`http://127.0.0.1:18025` by default).
6. **Privacy in `prodview learn`** — Reads aggregates only (`HAVING count(*) >= 5`). Identity, contact, credential, medical, ID, and free-text columns are skipped using substring + whole-token matching. DB URLs are passed via a temporary `0600` env file rather than CLI arguments.

## Known limitations

- With `--allow-egress`, containers regain outbound internet access; unknown HTTP endpoints are then only warned about, not blocked.
- Hardcoded secrets or non-standard token formats that do not match `is_live_secret` are not blanked automatically (though egress isolation still prevents external network calls).
