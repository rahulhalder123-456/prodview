#!/usr/bin/env python3
"""Fetch current public AWS On-Demand list prices (us-east-1) into a JSON file
compatible with `prodview cost --pricing-file prices.json`.

Uses the unauthenticated AWS Price List Bulk API (index JSON for AmazonECS / AmazonVPC /
AmazonEC2) — no AWS credentials required. Falls back cleanly with a non-zero exit if offline.
"""
import json
import sys
import urllib.request

ECS_URL = "https://pricing.us-east-1.amazonaws.com/offers/v1.0/aws/AmazonECS/current/us-east-1/index.json"


def fetch_json(url: str) -> dict:
    req = urllib.request.Request(url, headers={"User-Agent": "prodview-pricing-fetch/1.0"})
    with urllib.request.urlopen(req, timeout=30) as resp:
        return json.loads(resp.read().decode("utf-8"))


def find_fargate_rates(data: dict) -> dict:
    out = {}
    products = data.get("products", {})
    terms = data.get("terms", {}).get("OnDemand", {})
    for sku, prod in products.items():
        attrs = prod.get("attributes", {})
        usage = attrs.get("usagetype", "")
        if "Fargate-vCPU-Hours:perCPU" in usage and "ARM" not in usage and "Spot" not in usage:
            key = "fargate_vcpu_hour"
        elif "Fargate-GB-Hours" in usage and "ARM" not in usage and "Spot" not in usage:
            key = "fargate_gb_hour"
        else:
            continue
        for term in terms.get(sku, {}).values():
            for dim in term.get("priceDimensions", {}).values():
                usd = float(dim.get("pricePerUnit", {}).get("USD", 0) or 0)
                if usd > 0 and key not in out:
                    out[key] = usd
    return out


def main() -> int:
    out_path = sys.argv[1] if len(sys.argv) > 1 else "prices.json"
    data = fetch_json(ECS_URL)
    rates = find_fargate_rates(data)
    if not rates:
        print("error: could not parse Fargate rates from AWS Price List response", file=sys.stderr)
        return 1
    with open(out_path, "w", encoding="utf-8") as f:
        json.dump(rates, f, indent=2)
        f.write("\n")
    print(f"wrote {out_path}: {rates}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
