# Cost Estimation & Latency Calibration

## Monthly AWS cost

`prodview cost` uses approximate `2026-Q4` on-demand list prices scaled by per-category region factors (`src/sizing.rs`, `src/cost.rs`), reporting a `low`–`high` uncertainty range (`0.85×`–`1.35×`) and using observed average response bytes when live traffic exists.

To override any unit price with live or negotiated (EDP) rates:

```sh
python scripts/fetch_aws_prices.py prices.json          # optional: public AWS ECS Bulk Price List
prodview cost . --rps 25 --pricing-file prices.json
```

All fields in `prices.json` are optional (`#[serde(default)]`); omitted keys fall back to the built-in rates.

## Latency calibration

Because containers run on your local CPU/memory, `prodview check --json` reports both:
- `p95_ms` — measured laptop latency through the local load balancer;
- `latency_calibration` — a hop-budget estimate adding typical intra-region AWS network hops (ALB + single-AZ/Multi-AZ DB RTT + cache RTT).

Use `baseline_delta` (`.prodview/last-check.json` or `--baseline`) for before/after regressions, not to size production traffic directly.
