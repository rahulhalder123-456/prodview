//! Turns a project into the AWS resource graph a production environment would have:
//! VPC over two AZs (public / compute / storage subnets), internet + NAT gateways,
//! an application load balancer, a container registry, an ECS Fargate (or EKS)
//! cluster with one service per app service, and managed resources per declaration.

use crate::hub::{Edge, Node};
use crate::project::Project;
use serde_json::{json, Value};

pub const AZS: [&str; 2] = ["a", "b"];

fn node(id: &str, kind: &str, label: &str, tier: &str, detail: Value) -> Node {
    Node {
        id: id.into(),
        kind: kind.into(),
        label: label.into(),
        tier: tier.into(),
        status: "planned".into(),
        aws_id: None,
        detail,
    }
}

fn edge(from: &str, to: &str, kind: &str) -> Edge {
    Edge {
        from: from.into(),
        to: to.into(),
        kind: kind.into(),
    }
}

/// Which services use a resource (empty list = all).
fn users<'a>(p: &'a Project, list: &'a [String]) -> Vec<&'a str> {
    if list.is_empty() {
        p.services.iter().map(|s| s.name.as_str()).collect()
    } else {
        list.iter().map(|s| s.as_str()).collect()
    }
}

pub fn build(p: &Project) -> (Vec<Node>, Vec<Edge>) {
    let r = &p.region;
    let z = crate::sizing::sizing(&p.profile);
    let nat_label = if z.nat == "gateway" {
        "NAT Gateway"
    } else {
        "NAT instance (t4g.nano)"
    };
    let mut n = vec![
        node(
            "internet",
            "internet",
            "Internet / clients",
            "internet",
            json!({}),
        ),
        node(
            "vpc",
            "vpc",
            "VPC 10.0.0.0/16",
            "network",
            json!({"cidr": "10.0.0.0/16", "azs": AZS.map(|a| format!("{r}{a}"))}),
        ),
        node("igw", "igw", "Internet Gateway", "public", json!({})),
        node(
            "nat",
            "nat",
            nat_label,
            "public",
            json!({"az": format!("{r}a"), "type": z.nat}),
        ),
        node(
            "alb",
            "alb",
            "Application Load Balancer",
            "public",
            json!({"scheme": "internet-facing"}),
        ),
        node(
            "sg-alb",
            "sg",
            "SG: load balancer",
            "network",
            json!({"ingress": "443/80 from 0.0.0.0/0"}),
        ),
        node(
            "sg-compute",
            "sg",
            "SG: compute",
            "network",
            json!({"ingress": "service ports from ALB only"}),
        ),
        node(
            "iam-exec",
            "iam",
            "Task execution role",
            "managed",
            json!({}),
        ),
        node(
            "cluster",
            "cluster",
            if p.compute == "eks" {
                "EKS cluster"
            } else {
                "ECS cluster (Fargate)"
            },
            "compute",
            json!({"compute": p.compute}),
        ),
    ];
    for (ti, tier) in ["public", "compute", "storage"].iter().enumerate() {
        for (ai, az) in AZS.iter().enumerate() {
            n.push(node(
                &format!("subnet-{tier}-{az}"),
                "subnet",
                &format!("{tier} subnet {r}{az}"),
                "network",
                json!({"cidr": format!("10.0.{}.0/21", ti * 16 + ai * 8), "az": format!("{r}{az}"), "tier": tier}),
            ));
        }
    }
    if z.nat == "gateway" && z.nat_count > 1 {
        n.push(node(
            "nat-b",
            "nat",
            nat_label,
            "public",
            json!({"az": format!("{r}b"), "type": z.nat}),
        ));
    }
    if z.s3_endpoint {
        n.push(node(
            "s3-endpoint",
            "endpoint",
            "S3 gateway endpoint",
            "network",
            json!({"service": format!("com.amazonaws.{r}.s3")}),
        ));
    }
    let mut e = vec![
        edge("internet", "alb", "traffic"),
        edge("igw", "alb", "egress"),
        edge("nat", "igw", "egress"),
    ];

    for s in &p.services {
        let id = format!("svc:{}", s.name);
        n.push(node(
            &id,
            "service",
            &s.name,
            "compute",
            json!({
                "lang": s.lang, "port": s.port, "routes": s.routes, "health": s.health,
                "replicas": s.replicas, "cpu": s.cpu, "memory": s.memory, "path": s.path,
            }),
        ));
        n.push(node(
            &format!("ecr:{}", s.name),
            "ecr",
            &format!("ECR {}", s.name),
            "managed",
            json!({}),
        ));
        n.push(node(
            &format!("logs:{}", s.name),
            "logs",
            &format!("Logs {}", s.name),
            "managed",
            json!({}),
        ));
        e.push(edge("alb", &id, "traffic"));
        e.push(edge(&id, "nat", "egress"));
    }
    for d in &p.databases {
        let is_mongo = d.engine.contains("mongo");
        let id = if is_mongo {
            format!("mongo:{}", d.name)
        } else {
            format!("rds:{}", d.name)
        };
        let kind = if is_mongo { "mongo" } else { "rds" };
        let label = if is_mongo {
            format!("MongoDB {} (mongo)", d.name)
        } else {
            format!("RDS {} ({})", d.name, d.engine)
        };
        n.push(node(&id, kind, &label, "storage", json!({"engine": d.engine, "class": z.db_class, "multi_az": z.db_multi_az, "backup_days": z.db_backup_days})));
        for u in users(p, &d.services) {
            e.push(edge(&format!("svc:{u}"), &id, "uses"));
        }
    }
    let managed: [(&str, &str, &str, &Vec<crate::project::Named>); 6] = [
        ("cache", "ElastiCache", "storage", &p.caches),
        ("bucket", "S3", "managed", &p.buckets),
        ("queue", "SQS", "managed", &p.queues),
        ("topic", "SNS", "managed", &p.topics),
        ("secret", "Secret", "managed", &p.secrets),
        ("cron", "Cron", "managed", &p.crons),
    ];
    for (kind, label, tier, list) in managed {
        for item in list {
            let id = format!("{kind}:{}", item.name);
            let detail = if kind == "cache" {
                json!({"class": z.cache_class, "nodes": z.cache_nodes})
            } else {
                json!({})
            };
            n.push(node(
                &id,
                kind,
                &format!("{label} {}", item.name),
                tier,
                detail,
            ));
            for u in users(p, &item.services) {
                if kind == "cron" {
                    e.push(edge(&id, &format!("svc:{u}"), "traffic"));
                } else {
                    e.push(edge(&format!("svc:{u}"), &id, "uses"));
                }
            }
        }
    }
    // external systems the app talks to: drawn, but isolated in the simulation
    for (key, kind) in &p.analysis.external {
        let id = format!("ext:{key}");
        n.push(Node { id: id.clone(), kind: "external".into(), label: key.clone(), tier: "external".into(),
            status: if p.services.iter().all(|s| s.env.get(key).is_some_and(|v| v.is_empty())) { "isolated" } else { "exposed" }.into(),
            aws_id: None, detail: json!({"type": kind, "note": "isolated = blanked inside the simulation; exposed = the simulation can reach the real system"}) });
        for s in &p.services {
            e.push(edge(&format!("svc:{}", s.name), &id, "egress"));
        }
    }
    (n, e)
}

/// Port of a service replica inside the simulated VPC (one network namespace).
/// All services share one namespace, so each replica needs its own port: a service
/// keeps its declared port for replica 0 unless an earlier service or a reserved
/// infrastructure port (emulator, DB, cache, mailbox) already took the range, in
/// which case it moves to a free slot starting at 18000.
pub fn service_port(p: &Project, svc_index: usize, replica: u32) -> u16 {
    service_port_avoiding(p, svc_index, replica, 9297, crate::runtime::MAIL_UI_PORT)
}

pub fn service_port_avoiding(
    p: &Project,
    svc_index: usize,
    replica: u32,
    aws_port: u16,
    mail_port: u16,
) -> u16 {
    let mut taken: Vec<(u16, u16)> = vec![
        (aws_port, 1),
        (mail_port, 1),
        (crate::runtime::SMTP_PORT, 1),
    ];
    for (i, d) in p.databases.iter().enumerate() {
        taken.push((db_port_for(&d.engine, i), 1));
    }
    for i in 0..p.caches.len() {
        taken.push((cache_port(i), 1));
    }
    let overlaps = |taken: &[(u16, u16)], b: u16, span: u16| {
        taken.iter().any(|(t, n)| b < t + n && *t < b + span)
    };
    let mut base = 0;
    for (i, s) in p.services.iter().enumerate().take(svc_index + 1) {
        let span = s.replicas.max(1) as u16;
        let mut fallback = 18000 + (i as u16) * 10;
        while overlaps(&taken, fallback, span) {
            fallback = fallback.saturating_add(span.max(10));
        }
        let want = s.port.unwrap_or(fallback);
        base = if overlaps(&taken, want, span) {
            fallback
        } else {
            want
        };
        taken.push((base, span));
    }
    base + replica as u16
}

#[allow(dead_code)]
pub fn db_port(i: usize) -> u16 {
    15432 + i as u16
}

/// Datastores listen inside the isolated network only, so the first one of each kind
/// can use its standard port: apps that hard-code `localhost:5432` (or 3306, 27017,
/// 6379) reach the simulated one. Further ones get offset ports.
pub fn db_port_for(engine: &str, i: usize) -> u16 {
    if engine.contains("mongo") {
        if i == 0 {
            27017
        } else {
            17017 + i as u16
        }
    } else if engine.contains("mysql") {
        if i == 0 {
            3306
        } else {
            13306 + i as u16
        }
    } else if i == 0 {
        5432
    } else {
        15432 + i as u16
    }
}

pub fn cache_port(i: usize) -> u16 {
    if i == 0 {
        6379
    } else {
        16379 + i as u16
    }
}
