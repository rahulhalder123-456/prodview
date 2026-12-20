//! Monthly cost estimate of the planned environment on real AWS, for the project's
//! profile and region, plus the same project priced under every profile.
//! Prices are approximate us-east-1 on-demand list prices scaled by per-category
//! region factors (sizing.rs); they are not fetched live and are labelled estimates.

use crate::project::Project;
use crate::sizing::{cache_hour, db_hour, region_factors, sizing, PROFILES};
use serde_json::{json, Value};

const HOURS: f64 = 730.0;

#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub struct Prices {
    pub nat_gw_hour: f64,
    pub nat_gb: f64,
    pub nat_instance_hour: f64,
    pub alb_hour: f64,
    pub alb_lcu_hour: f64,
    pub ipv4_hour: f64,
    pub fargate_vcpu_hour: f64,
    pub fargate_gb_hour: f64,
    pub arm_discount: f64,
    pub eks_cluster_hour: f64,
    pub rds_gp3_gb_month: f64,
    pub secret_month: f64,
    pub s3_gb_month: f64,
    pub sqs_per_million: f64,
    pub sns_per_million: f64,
    pub logs_ingest_gb: f64,
    pub ecr_gb_month: f64,
}

impl Default for Prices {
    fn default() -> Self {
        Self {
            nat_gw_hour: PRICES.nat_gw_hour,
            nat_gb: PRICES.nat_gb,
            nat_instance_hour: PRICES.nat_instance_hour,
            alb_hour: PRICES.alb_hour,
            alb_lcu_hour: PRICES.alb_lcu_hour,
            ipv4_hour: PRICES.ipv4_hour,
            fargate_vcpu_hour: PRICES.fargate_vcpu_hour,
            fargate_gb_hour: PRICES.fargate_gb_hour,
            arm_discount: PRICES.arm_discount,
            eks_cluster_hour: PRICES.eks_cluster_hour,
            rds_gp3_gb_month: PRICES.rds_gp3_gb_month,
            secret_month: PRICES.secret_month,
            s3_gb_month: PRICES.s3_gb_month,
            sqs_per_million: PRICES.sqs_per_million,
            sns_per_million: PRICES.sns_per_million,
            logs_ingest_gb: PRICES.logs_ingest_gb,
            ecr_gb_month: PRICES.ecr_gb_month,
        }
    }
}

/// Loads partial or full JSON pricing overrides (e.g. negotiated EDP or live AWS Pricing export).
pub fn load_prices(path: &std::path::Path) -> anyhow::Result<Prices> {
    let text = std::fs::read_to_string(path)?;
    Ok(serde_json::from_str(&text)?)
}

pub const PRICES: Prices = Prices {
    nat_gw_hour: 0.045,
    nat_gb: 0.045,
    nat_instance_hour: 0.0042, // t4g.nano
    alb_hour: 0.0225,
    alb_lcu_hour: 0.008,
    ipv4_hour: 0.005,
    fargate_vcpu_hour: 0.04048,
    fargate_gb_hour: 0.004445,
    arm_discount: 0.20,
    eks_cluster_hour: 0.10,
    rds_gp3_gb_month: 0.115,
    secret_month: 0.40,
    s3_gb_month: 0.023,
    sqs_per_million: 0.40,
    sns_per_million: 0.50,
    logs_ingest_gb: 0.50,
    ecr_gb_month: 0.10,
};

fn line(item: &str, detail: String, monthly: f64) -> Value {
    json!({"item": item, "detail": detail, "monthly": (monthly * 100.0).round() / 100.0})
}

fn price(p: &Project, profile: &str, rps: f64, avg_bytes: f64, pr: &Prices) -> (f64, Vec<Value>) {
    let z = sizing(profile);
    let f = region_factors(&p.region);
    let mut lines = vec![];
    let ips = 2 + if z.nat == "gateway" { z.nat_count } else { 1 };
    if z.nat == "gateway" {
        lines.push(line(
            "NAT Gateway",
            format!("{} gateway(s), always on", z.nat_count),
            z.nat_count as f64 * pr.nat_gw_hour * HOURS * f.nat,
        ));
    } else {
        lines.push(line(
            "NAT instance",
            "1 × t4g.nano (replaces a NAT gateway)".into(),
            pr.nat_instance_hour * HOURS * f.compute,
        ));
    }
    if z.s3_endpoint {
        lines.push(line(
            "S3 gateway endpoint",
            "S3 traffic skips the NAT (free)".into(),
            0.0,
        ));
    }
    lines.push(line(
        "Application Load Balancer",
        "1 balancer + 1 LCU baseline".into(),
        (pr.alb_hour + pr.alb_lcu_hour) * HOURS * f.alb,
    ));
    lines.push(line(
        "Public IPv4 addresses",
        format!("{ips} (balancer ×2, NAT)"),
        ips as f64 * pr.ipv4_hour * HOURS,
    ));
    if p.compute == "eks" {
        lines.push(line(
            "EKS control plane",
            "1 cluster".into(),
            pr.eks_cluster_hour * HOURS * f.compute,
        ));
    }
    let arm = if z.arm { 1.0 - pr.arm_discount } else { 1.0 };
    for s in &p.services {
        // Services without an explicit cpu/memory override scale to each profile's task size.
        let cpu = if s.cpu_explicit { s.cpu } else { z.task_cpu };
        let mem = if s.memory_explicit {
            s.memory
        } else {
            z.task_memory
        };
        let (vcpu, gb, n) = (
            cpu as f64 / 1024.0,
            mem as f64 / 1024.0,
            s.replicas.max(1) as f64,
        );
        lines.push(line(
            "Fargate",
            format!(
                "{} × {n} task(s), {vcpu} vCPU / {gb} GB{}",
                s.name,
                if z.arm { ", ARM" } else { "" }
            ),
            n * (vcpu * pr.fargate_vcpu_hour + gb * pr.fargate_gb_hour) * HOURS * arm * f.compute,
        ));
        lines.push(line(
            "CloudWatch Logs",
            format!("{}: ~1 GB/month", s.name),
            pr.logs_ingest_gb * f.other,
        ));
        lines.push(line(
            "ECR storage",
            format!("{}: ~0.5 GB image", s.name),
            0.5 * pr.ecr_gb_month,
        ));
    }
    for d in &p.databases {
        let copies = if z.db_multi_az { 2.0 } else { 1.0 };
        let label = if d.engine.contains("mongo") {
            "DocumentDB (est.)"
        } else {
            "RDS"
        };
        let mult = if d.engine.contains("mongo") {
            1.15
        } else {
            1.0
        };
        lines.push(line(
            label,
            format!(
                "{} {}: {}{}, {} GB, {}-day backups",
                d.name,
                d.engine,
                z.db_class,
                if z.db_multi_az {
                    " Multi-AZ"
                } else {
                    " single-AZ"
                },
                z.db_storage_gb,
                z.db_backup_days
            ),
            (copies * db_hour(z.db_class) * mult * HOURS
                + copies * z.db_storage_gb as f64 * pr.rds_gp3_gb_month)
                * f.db,
        ));
    }
    for c in &p.caches {
        lines.push(line(
            "ElastiCache",
            format!("{}: {} × {}", c.name, z.cache_nodes, z.cache_class),
            z.cache_nodes as f64 * cache_hour(z.cache_class) * HOURS * f.cache,
        ));
    }
    for s in &p.secrets {
        lines.push(line("Secrets Manager", s.name.clone(), pr.secret_month));
    }
    for b in &p.buckets {
        lines.push(line(
            "S3",
            format!("{}: ~10 GB stored", b.name),
            10.0 * pr.s3_gb_month * f.other,
        ));
    }
    let monthly_requests = rps * 3600.0 * HOURS;
    let kb = if avg_bytes > 0.0 {
        avg_bytes / 1024.0
    } else {
        10.0
    };
    if rps > 0.0 {
        let extra_lcu = (rps / 25.0 - 1.0).max(0.0);
        lines.push(line(
            "ALB traffic",
            format!("{rps:.1} req/s → {extra_lcu:.1} extra LCU"),
            extra_lcu * pr.alb_lcu_hour * HOURS * f.alb,
        ));
        let gb = monthly_requests * kb / 1_000_000.0;
        let nat_gb = if z.nat == "gateway" {
            gb * pr.nat_gb * f.nat
        } else {
            0.0
        };
        lines.push(line(
            "Egress data",
            format!("~{gb:.0} GB at ~{kb:.1} KB/request"),
            nat_gb + gb * 0.09 * 0.1,
        ));
        for q in &p.queues {
            lines.push(line(
                "SQS",
                format!("{}: one message per request", q.name),
                monthly_requests / 1e6 * pr.sqs_per_million,
            ));
        }
        for t in &p.topics {
            lines.push(line(
                "SNS",
                format!("{}: one publish per request", t.name),
                monthly_requests / 1e6 * pr.sns_per_million,
            ));
        }
    }
    let total: f64 = lines
        .iter()
        .map(|l| l["monthly"].as_f64().unwrap_or(0.0))
        .sum();
    ((total * 100.0).round() / 100.0, lines)
}

/// `rps`: requests per second currently observed (sustained over a month).
pub fn estimate(p: &Project, rps: f64) -> Value {
    estimate_with_bytes(p, rps, 0.0)
}

/// Same as `estimate`, using observed average response bytes when available.
pub fn estimate_with_bytes(p: &Project, rps: f64, avg_bytes: f64) -> Value {
    estimate_with_prices(p, rps, avg_bytes, &PRICES, crate::sizing::PRICING_AS_OF)
}

/// Estimates cost using explicit pricing rates (for `--pricing-file` overrides and tests).
pub fn estimate_with_prices(
    p: &Project,
    rps: f64,
    avg_bytes: f64,
    pr: &Prices,
    as_of: &str,
) -> Value {
    let (total, lines) = price(p, &p.profile, rps, avg_bytes, pr);
    let profiles: Vec<Value> = PROFILES
        .iter()
        .map(|name| {
            json!({"profile": name, "total": price(p, name, rps, avg_bytes, pr).0, "active": *name == p.profile})
        })
        .collect();
    let low = (total * 0.85 * 100.0).round() / 100.0;
    let high = (total * 1.35 * 100.0).round() / 100.0;
    json!({
        "total": total,
        "range_usd": {"low": low, "mid": total, "high": high},
        "profile": p.profile,
        "profiles": profiles,
        "currency": "USD",
        "as_of": as_of,
        "bytes_source": if avg_bytes > 0.0 { format!("observed ({:.1} KB/req)", avg_bytes / 1024.0) } else { "assumed 10 KB/req".into() },
        "region": format!("{} (approximate list prices, not live)", p.region),
        "rps": rps,
        "lines": lines,
        "note": "Laptop estimate only. Fixed costs (NAT, balancer, databases) are billed even with zero traffic; range reflects ±traffic/payload uncertainty.",
    })
}
