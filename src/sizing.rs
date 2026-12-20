//! Sizing profiles: how big and how redundant each piece of the environment is.
//!   lean      small instances, single-AZ database, NAT instance + S3 gateway endpoint, ARM
//!   standard  burstable instances, Multi-AZ database, one NAT gateway, ARM
//!   ha        general-purpose instances, Multi-AZ everything, a NAT gateway per AZ, x86
//! Service cpu/memory left unset in prodview.toml take the profile's default.

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct Sizing {
    pub profile: String,
    pub db_class: &'static str,
    pub db_multi_az: bool,
    pub db_storage_gb: u32,
    pub db_backup_days: u32,
    pub cache_class: &'static str,
    pub cache_nodes: u32,
    /// "instance" (t4g.nano NAT instance) or "gateway"
    pub nat: &'static str,
    pub nat_count: u32,
    pub s3_endpoint: bool,
    pub arm: bool,
    pub task_cpu: u32,
    pub task_memory: u32,
}

pub const PROFILES: [&str; 3] = ["lean", "standard", "ha"];

pub fn sizing(profile: &str) -> Sizing {
    match profile {
        "lean" => Sizing {
            profile: "lean".into(),
            db_class: "db.t4g.small",
            db_multi_az: false,
            db_storage_gb: 20,
            db_backup_days: 7,
            cache_class: "cache.t4g.micro",
            cache_nodes: 1,
            nat: "instance",
            nat_count: 1,
            s3_endpoint: true,
            arm: true,
            task_cpu: 256,
            task_memory: 512,
        },
        "ha" => Sizing {
            profile: "ha".into(),
            db_class: "db.m5.large",
            db_multi_az: true,
            db_storage_gb: 20,
            db_backup_days: 14,
            cache_class: "cache.m6g.large",
            cache_nodes: 2,
            nat: "gateway",
            nat_count: 2,
            s3_endpoint: true,
            arm: false,
            task_cpu: 1024,
            task_memory: 2048,
        },
        _ => Sizing {
            profile: "standard".into(),
            db_class: "db.t4g.medium",
            db_multi_az: true,
            db_storage_gb: 20,
            db_backup_days: 7,
            cache_class: "cache.t4g.small",
            cache_nodes: 2,
            nat: "gateway",
            nat_count: 1,
            s3_endpoint: true,
            arm: true,
            task_cpu: 512,
            task_memory: 1024,
        },
    }
}

/// Approximate on-demand hourly price in us-east-1.
pub fn db_hour(class: &str) -> f64 {
    match class {
        "db.t4g.micro" => 0.016,
        "db.t4g.small" => 0.032,
        "db.t4g.medium" => 0.065,
        "db.m5.large" => 0.171,
        "db.m6g.large" => 0.152,
        _ => 0.171,
    }
}

pub fn cache_hour(class: &str) -> f64 {
    match class {
        "cache.t4g.micro" => 0.016,
        "cache.t4g.small" => 0.032,
        "cache.m6g.large" => 0.149,
        _ => 0.149,
    }
}

/// Region price factors relative to us-east-1, by category. Approximate.
pub struct RegionFactors {
    pub compute: f64,
    pub db: f64,
    pub cache: f64,
    pub nat: f64,
    pub alb: f64,
    pub other: f64,
}

pub const PRICING_AS_OF: &str = "2026-Q4 (approximate on-demand list prices, not live AWS billing)";

pub fn region_factors(region: &str) -> RegionFactors {
    match region {
        "ap-south-1" | "ap-south-2" => RegionFactors {
            compute: 1.05,
            db: 1.12,
            cache: 1.12,
            nat: 1.24,
            alb: 1.06,
            other: 1.05,
        },
        "eu-west-1" | "eu-west-2" | "eu-central-1" | "eu-central-2" => RegionFactors {
            compute: 1.11,
            db: 1.10,
            cache: 1.10,
            nat: 1.07,
            alb: 1.12,
            other: 1.05,
        },
        "ap-southeast-1" => RegionFactors {
            compute: 1.24,
            db: 1.20,
            cache: 1.20,
            nat: 1.31,
            alb: 1.12,
            other: 1.10,
        },
        "ap-southeast-2" => RegionFactors {
            compute: 1.20,
            db: 1.18,
            cache: 1.18,
            nat: 1.25,
            alb: 1.12,
            other: 1.10,
        },
        "ap-northeast-1" => RegionFactors {
            compute: 1.22,
            db: 1.25,
            cache: 1.22,
            nat: 1.38,
            alb: 1.08,
            other: 1.10,
        },
        "us-west-1" => RegionFactors {
            compute: 1.10,
            db: 1.10,
            cache: 1.08,
            nat: 1.07,
            alb: 1.08,
            other: 1.05,
        },
        "ca-central-1" => RegionFactors {
            compute: 1.08,
            db: 1.08,
            cache: 1.07,
            nat: 1.07,
            alb: 1.07,
            other: 1.05,
        },
        "sa-east-1" => RegionFactors {
            compute: 1.48,
            db: 1.50,
            cache: 1.45,
            nat: 1.56,
            alb: 1.28,
            other: 1.25,
        },
        _ => RegionFactors {
            compute: 1.0,
            db: 1.0,
            cache: 1.0,
            nat: 1.0,
            alb: 1.0,
            other: 1.0,
        },
    }
}

/// Hop-budget model separating measured local app latency from typical intra-region AWS network hops.
/// Reported alongside raw laptop latency for calibration context; not a live AWS benchmark.
pub fn calibrate_latency(
    laptop_p95_ms: f64,
    profile: &str,
    has_db: bool,
    has_cache: bool,
) -> serde_json::Value {
    let alb_ms = 2.0; // client/edge -> ALB -> target intra-AZ
    let db_rtt_ms = if has_db {
        if sizing(profile).db_multi_az {
            1.8
        } else {
            1.0
        }
    } else {
        0.0
    };
    let cache_rtt_ms = if has_cache { 0.6 } else { 0.0 };
    let overhead = alb_ms + db_rtt_ms + cache_rtt_ms;
    let mid = ((laptop_p95_ms + overhead) * 10.0).round() / 10.0;
    let low = ((laptop_p95_ms + overhead * 0.6) * 10.0).round() / 10.0;
    let high = ((laptop_p95_ms * 1.4 + overhead * 2.5) * 10.0).round() / 10.0;
    serde_json::json!({
        "laptop_p95_ms": (laptop_p95_ms * 10.0).round() / 10.0,
        "estimated_aws_intra_region_p95_ms": {"low": low, "mid": mid, "high": high},
        "modeled_hops_ms": {"alb": alb_ms, "db_rtt": db_rtt_ms, "cache_rtt": cache_rtt_ms},
        "note": "Hop-budget model only (adds ALB + intra-region DB/cache RTT to measured local p95); not a live AWS measurement or internet edge latency."
    })
}
