# CI Integration & Baseline Regression Checks

Use `prodview check` in CI to boot your backend in an isolated simulation, discover and execute journeys, score architecture/live findings, tear everything down, and return a non-zero exit code on failure.

## Basic usage

```sh
prodview doctor                              # verify Docker, cached images, and ports
prodview check . --seconds 60 --users 10     # human-readable summary
prodview check . --json > report.json        # machine-readable report
```

## Before/after comparison

Each `prodview check` saves `.prodview/last-check.json` and automatically compares the next run against it. In CI, pass an explicit baseline artifact:

```sh
prodview check . --json --baseline baseline.json
```

The JSON output includes:
- `pass` (`true` only if bring-up completed, discovery finished, at least one request/journey ran, `counts.high == 0`, and either journey success rate >= 98% or error rate < 2% when no journeys are defined; pass `--require-journeys` to fail when `coverage == "health-only"`; an auto-detected default single task is `medium` on `lean`/`standard` and `high` only when `replicas = 1` is explicit or `profile = "ha"`)
- `coverage` (`"journeys"` when API journeys executed, or `"health-only"` when only health/simple GET probes ran)
- `score`, `counts`, `findings`, `incidents`, `journeys`, `api`
- `p95_ms`, `latency_calibration` (hop-budget intra-region AWS p95 estimate alongside measured laptop p95), `journey_success`, `baseline_delta` (`score_delta`, `p95_delta_pct`, `journey_delta_pct`)
- `environment` (`os`, `arch`, `host_cpus`, `docker_version`, `egress_isolated`, `loopback_rtt_ms`)
- `cost` (`monthly_estimate_usd`, `range_usd`, `as_of`, `bytes_source`)

## Exit codes

- `0` — check passed
- `1` — check ran and failed (high finding, low journey success, timeout, or zero traffic)
- `2` — bring-up failed (Docker error, broken image build, or safety guard refusal)

## GitHub Actions snippet

```yaml
- name: prodview check
  run: prodview check . --seconds 45 --users 8 --json
```
