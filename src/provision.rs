//! Creates the planned graph in the AWS Emulator, in dependency order, updating each
//! node live. A call the emulator does not implement marks that node `emulated-only`
//! (it stays in the picture and the cost estimate) instead of stopping the run.
//! Also computes the environment each service receives (endpoints, credentials,
//! connection URLs of the datastores, bucket / queue / topic names, secrets).

use crate::aws::{err_code, p, xml_one, Aws};
use crate::hub::Hub;
use crate::plan::{self, AZS};
use crate::project::Project;
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::BTreeMap;

struct Ctx<'a> {
    aws: &'a Aws,
    hub: &'a Hub,
    tag: String,
}

impl Ctx<'_> {
    fn creating(&self, id: &str) {
        self.hub.update(id, "creating", None, Value::Null);
    }
    fn ok(&self, id: &str, aws_id: impl Into<String>) -> String {
        let a = aws_id.into();
        self.hub.update(id, "ready", Some(a.clone()), Value::Null);
        a
    }
    fn fail(&self, id: &str, e: &anyhow::Error) {
        let code = err_code(e);
        let unsupported = code.contains("NotImplemented")
            || code.contains("UnknownOperation")
            || code.contains("InvalidAction")
            || code.contains("UnsupportedOperation")
            || code.contains("UnrecognizedClient")
            || code == "404"
            || code.contains("UnknownService");
        let status = if unsupported {
            "emulated-only"
        } else {
            "failed"
        };
        self.hub
            .update(id, status, None, json!({"error": e.to_string()}));
        self.hub.phase(format!("{id}: {status} ({code})"));
    }
    fn tags(&self, prefix: &str, name: &str) -> Vec<(String, String)> {
        vec![
            p(format!("{prefix}.1.Key"), "prodview"),
            p(format!("{prefix}.1.Value"), self.tag.clone()),
            p(format!("{prefix}.2.Key"), "Name"),
            p(format!("{prefix}.2.Value"), name),
        ]
    }
}

const EC2: (&str, &str) = ("ec2", "2016-11-15");
const ELB: (&str, &str) = ("elasticloadbalancing", "2015-12-01");
const IAM: (&str, &str) = ("iam", "2010-05-08");
const RDS: (&str, &str) = ("rds", "2014-10-31");
const ELC: (&str, &str) = ("elasticache", "2015-02-02");
const SNS: (&str, &str) = ("sns", "2010-03-31");

async fn ec2(c: &Ctx<'_>, action: &str, params: Vec<(String, String)>) -> Result<String> {
    c.aws.query(EC2.0, EC2.1, action, &params).await
}

/// Provisions everything; returns ids later steps need (subnets, SGs, target groups…).
pub async fn provision(
    aws: &Aws,
    hub: &Hub,
    project: &Project,
) -> Result<BTreeMap<String, String>> {
    let c = Ctx {
        aws,
        hub,
        tag: project.name.clone(),
    };
    let mut ids: BTreeMap<String, String> = BTreeMap::new();
    let r = project.region.clone();
    let n = &project.name;

    // --- network ---
    c.creating("vpc");
    let mut tagspec = vec![p("TagSpecification.1.ResourceType", "vpc")];
    tagspec.extend(c.tags("TagSpecification.1.Tag", &format!("{n}-vpc")));
    let mut params = vec![p("CidrBlock", "10.0.0.0/16")];
    params.extend(tagspec);
    match ec2(&c, "CreateVpc", params).await {
        Ok(x) => {
            let v = xml_one(&x, "vpcId").unwrap_or_default();
            ids.insert("vpc".into(), c.ok("vpc", v));
        }
        Err(e) => c.fail("vpc", &e),
    }
    if let Some(vpc) = ids.get("vpc").cloned() {
        for (ti, tier) in ["public", "compute", "storage"].iter().enumerate() {
            for (ai, az) in AZS.iter().enumerate() {
                let id = format!("subnet-{tier}-{az}");
                c.creating(&id);
                let mut params = vec![
                    p("VpcId", vpc.clone()),
                    p("CidrBlock", format!("10.0.{}.0/21", ti * 16 + ai * 8)),
                    p("AvailabilityZone", format!("{r}{az}")),
                    p("TagSpecification.1.ResourceType", "subnet"),
                ];
                params.extend(c.tags("TagSpecification.1.Tag", &format!("{n}-{tier}-{az}")));
                match ec2(&c, "CreateSubnet", params).await {
                    Ok(x) => {
                        ids.insert(
                            id.clone(),
                            c.ok(&id, xml_one(&x, "subnetId").unwrap_or_default()),
                        );
                    }
                    Err(e) => c.fail(&id, &e),
                }
            }
        }
        c.creating("igw");
        match ec2(&c, "CreateInternetGateway", vec![]).await {
            Ok(x) => {
                let g = xml_one(&x, "internetGatewayId").unwrap_or_default();
                let _ = ec2(
                    &c,
                    "AttachInternetGateway",
                    vec![p("InternetGatewayId", g.clone()), p("VpcId", vpc.clone())],
                )
                .await;
                ids.insert("igw".into(), c.ok("igw", g));
            }
            Err(e) => c.fail("igw", &e),
        }
        let z = crate::sizing::sizing(&project.profile);
        let nat_ids: Vec<(&str, &str)> = if z.nat == "gateway" && z.nat_count > 1 {
            vec![("nat", "a"), ("nat-b", "b")]
        } else {
            vec![("nat", "a")]
        };
        for (nid, az) in nat_ids {
            c.creating(nid);
            let sub = ids
                .get(&format!("subnet-public-{az}"))
                .cloned()
                .unwrap_or_default();
            let nat = async {
                if z.nat == "gateway" {
                    let eip = ec2(&c, "AllocateAddress", vec![p("Domain", "vpc")]).await?;
                    let alloc = xml_one(&eip, "allocationId").unwrap_or_default();
                    let x = ec2(
                        &c,
                        "CreateNatGateway",
                        vec![p("SubnetId", sub), p("AllocationId", alloc)],
                    )
                    .await?;
                    anyhow::Ok(xml_one(&x, "natGatewayId").unwrap_or_default())
                } else {
                    // NAT instance: a t4g.nano with source/dest check off, on an image that
                    // exists in this account/region (real AWS rejects unknown AMIs too)
                    let images = ec2(
                        &c,
                        "DescribeImages",
                        vec![
                            p("Owner.1", "amazon"),
                            p("Filter.1.Name", "architecture"),
                            p("Filter.1.Value.1", "arm64"),
                        ],
                    )
                    .await
                    .unwrap_or_default();
                    let ami = xml_one(&images, "imageId")
                        .unwrap_or_else(|| "ami-0a1b2c3d4e5f60718".into());
                    let x = ec2(
                        &c,
                        "RunInstances",
                        vec![
                            p("ImageId", ami),
                            p("InstanceType", "t4g.nano"),
                            p("MinCount", "1"),
                            p("MaxCount", "1"),
                            p("SubnetId", sub),
                            p("TagSpecification.1.ResourceType", "instance"),
                            p("TagSpecification.1.Tag.1.Key", "Name"),
                            p("TagSpecification.1.Tag.1.Value", format!("{n}-nat")),
                        ],
                    )
                    .await?;
                    let iid = xml_one(&x, "instanceId").unwrap_or_default();
                    let _ = ec2(
                        &c,
                        "ModifyInstanceAttribute",
                        vec![
                            p("InstanceId", iid.clone()),
                            p("SourceDestCheck.Value", "false"),
                        ],
                    )
                    .await;
                    anyhow::Ok(iid)
                }
            }
            .await;
            match nat {
                Ok(g) => {
                    ids.insert(nid.into(), c.ok(nid, g));
                }
                Err(e) => c.fail(nid, &e),
            }
        }
        if z.s3_endpoint {
            c.creating("s3-endpoint");
            match ec2(
                &c,
                "CreateVpcEndpoint",
                vec![
                    p("VpcId", vpc.clone()),
                    p("ServiceName", format!("com.amazonaws.{r}.s3")),
                    p("VpcEndpointType", "Gateway"),
                ],
            )
            .await
            {
                Ok(x) => {
                    ids.insert(
                        "s3-endpoint".into(),
                        c.ok(
                            "s3-endpoint",
                            xml_one(&x, "vpcEndpointId").unwrap_or_default(),
                        ),
                    );
                }
                Err(e) => c.fail("s3-endpoint", &e),
            }
        }
        for (id, name, desc) in [
            ("sg-alb", "alb", "load balancer"),
            ("sg-compute", "compute", "service tasks"),
        ] {
            c.creating(id);
            match ec2(
                &c,
                "CreateSecurityGroup",
                vec![
                    p("GroupName", format!("{n}-{name}")),
                    p("GroupDescription", desc),
                    p("VpcId", vpc.clone()),
                ],
            )
            .await
            {
                Ok(x) => {
                    ids.insert(
                        id.into(),
                        c.ok(id, xml_one(&x, "groupId").unwrap_or_default()),
                    );
                }
                Err(e) => c.fail(id, &e),
            }
        }
        if let (Some(alb_sg), Some(comp_sg)) =
            (ids.get("sg-alb").cloned(), ids.get("sg-compute").cloned())
        {
            let _ = ec2(
                &c,
                "AuthorizeSecurityGroupIngress",
                vec![
                    p("GroupId", alb_sg.clone()),
                    p("IpPermissions.1.IpProtocol", "tcp"),
                    p("IpPermissions.1.FromPort", "80"),
                    p("IpPermissions.1.ToPort", "443"),
                    p("IpPermissions.1.IpRanges.1.CidrIp", "0.0.0.0/0"),
                ],
            )
            .await;
            let _ = ec2(
                &c,
                "AuthorizeSecurityGroupIngress",
                vec![
                    p("GroupId", comp_sg),
                    p("IpPermissions.1.IpProtocol", "tcp"),
                    p("IpPermissions.1.FromPort", "0"),
                    p("IpPermissions.1.ToPort", "65535"),
                    p("IpPermissions.1.Groups.1.GroupId", alb_sg),
                ],
            )
            .await;
        }
    } else {
        for id in ["igw", "nat", "nat-b", "s3-endpoint", "sg-alb", "sg-compute"] {
            c.hub
                .update(id, "emulated-only", None, json!({"error": "no VPC"}));
        }
    }

    // --- load balancer ---
    c.creating("alb");
    let alb = async {
        let mut params = vec![
            p("Name", aws_name(n, "alb", 32)),
            p("Scheme", "internet-facing"),
            p("Type", "application"),
        ];
        for (i, az) in AZS.iter().enumerate() {
            params.push(p(
                format!("Subnets.member.{}", i + 1),
                ids.get(&format!("subnet-public-{az}"))
                    .cloned()
                    .unwrap_or_default(),
            ));
        }
        if let Some(sg) = ids.get("sg-alb") {
            params.push(p("SecurityGroups.member.1", sg.clone()));
        }
        let x = c
            .aws
            .query(ELB.0, ELB.1, "CreateLoadBalancer", &params)
            .await?;
        anyhow::Ok((
            xml_one(&x, "LoadBalancerArn").unwrap_or_default(),
            xml_one(&x, "DNSName").unwrap_or_default(),
        ))
    }
    .await;
    match alb {
        Ok((arn, dns)) => {
            hub.update("alb", "ready", Some(arn.clone()), json!({"dns": dns}));
            ids.insert("alb".into(), arn);
        }
        Err(e) => c.fail("alb", &e),
    }

    // --- IAM + cluster ---
    c.creating("iam-exec");
    let trust = json!({"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Principal": {"Service": "ecs-tasks.amazonaws.com"}, "Action": "sts:AssumeRole"}]});
    match c
        .aws
        .query(
            IAM.0,
            IAM.1,
            "CreateRole",
            &[
                p("RoleName", aws_name(n, "task-exec", 64)),
                p("AssumeRolePolicyDocument", trust.to_string()),
            ],
        )
        .await
    {
        Ok(x) => {
            let arn = xml_one(&x, "Arn").unwrap_or_default();
            let _ = c
                .aws
                .query(
                    IAM.0,
                    IAM.1,
                    "AttachRolePolicy",
                    &[
                        p("RoleName", aws_name(n, "task-exec", 64)),
                        p(
                            "PolicyArn",
                            "arn:aws:iam::aws:policy/service-role/AmazonECSTaskExecutionRolePolicy",
                        ),
                    ],
                )
                .await;
            ids.insert("iam-exec".into(), c.ok("iam-exec", arn));
        }
        Err(e) => c.fail("iam-exec", &e),
    }
    c.creating("cluster");
    if project.compute == "eks" {
        c.hub.update(
            "cluster",
            "emulated-only",
            None,
            json!({"note": "EKS is drawn and priced; containers run on Docker"}),
        );
    } else {
        match c
            .aws
            .json(
                "ecs",
                "AmazonEC2ContainerServiceV20141113.CreateCluster",
                "1.1",
                json!({"clusterName": n, "capacityProviders": ["FARGATE"]}),
            )
            .await
        {
            Ok(v) => {
                ids.insert(
                    "cluster".into(),
                    c.ok(
                        "cluster",
                        v["cluster"]["clusterArn"].as_str().unwrap_or_default(),
                    ),
                );
            }
            Err(e) => c.fail("cluster", &e),
        }
    }

    // --- per service: ECR, logs, task definition, target group, ECS service ---
    for (i, s) in project.services.iter().enumerate() {
        let ecr_id = format!("ecr:{}", s.name);
        c.creating(&ecr_id);
        match c
            .aws
            .json(
                "ecr",
                "AmazonEC2ContainerRegistry_V20150921.CreateRepository",
                "1.1",
                json!({"repositoryName": format!("{n}/{}", s.name)}),
            )
            .await
        {
            Ok(v) => {
                ids.insert(
                    ecr_id.clone(),
                    c.ok(
                        &ecr_id,
                        v["repository"]["repositoryUri"]
                            .as_str()
                            .unwrap_or_default(),
                    ),
                );
            }
            Err(e) => c.fail(&ecr_id, &e),
        }
        let log_id = format!("logs:{}", s.name);
        c.creating(&log_id);
        let group = format!("/prodview/{n}/{}", s.name);
        match c
            .aws
            .json(
                "logs",
                "Logs_20140328.CreateLogGroup",
                "1.1",
                json!({"logGroupName": group}),
            )
            .await
        {
            Ok(_) => {
                c.ok(&log_id, group.clone());
            }
            Err(e) => c.fail(&log_id, &e),
        }
        let port = plan::service_port(project, i, 0);
        let svc_id = format!("svc:{}", s.name);
        let tg = async {
            let x = c
                .aws
                .query(
                    ELB.0,
                    ELB.1,
                    "CreateTargetGroup",
                    &[
                        p(
                            "Name",
                            aws_name(n, &s.name.chars().take(14).collect::<String>(), 32),
                        ),
                        p("Protocol", "HTTP"),
                        p("Port", port.to_string()),
                        p("VpcId", ids.get("vpc").cloned().unwrap_or_default()),
                        p("TargetType", "ip"),
                        p("HealthCheckPath", s.health.clone()),
                    ],
                )
                .await?;
            let arn = xml_one(&x, "TargetGroupArn").unwrap_or_default();
            if let Some(alb) = ids.get("alb") {
                let listener = ids.get("listener").cloned();
                if listener.is_none() {
                    let lx = c
                        .aws
                        .query(
                            ELB.0,
                            ELB.1,
                            "CreateListener",
                            &[
                                p("LoadBalancerArn", alb.clone()),
                                p("Protocol", "HTTP"),
                                p("Port", "80"),
                                p("DefaultActions.member.1.Type", "forward"),
                                p("DefaultActions.member.1.TargetGroupArn", arn.clone()),
                            ],
                        )
                        .await?;
                    return anyhow::Ok((arn, xml_one(&lx, "ListenerArn")));
                }
            }
            anyhow::Ok((arn, None))
        }
        .await;
        let tg_arn = match tg {
            Ok((arn, listener)) => {
                if let Some(l) = listener {
                    ids.insert("listener".into(), l);
                }
                Some(arn)
            }
            Err(e) => {
                hub.update(
                    &svc_id,
                    "planned",
                    None,
                    json!({"alb_error": e.to_string()}),
                );
                None
            }
        };
        if let Some(cluster) = ids.get("cluster").cloned() {
            let image = ids.get(&ecr_id).cloned().unwrap_or_else(|| s.name.clone());
            let td = c.aws.json("ecs", "AmazonEC2ContainerServiceV20141113.RegisterTaskDefinition", "1.1", json!({
                "family": format!("{n}-{}", s.name), "requiresCompatibilities": ["FARGATE"], "networkMode": "awsvpc",
                "cpu": s.cpu.to_string(), "memory": s.memory.to_string(),
                "executionRoleArn": ids.get("iam-exec").cloned().unwrap_or_default(),
                "containerDefinitions": [{
                    "name": s.name, "image": format!("{image}:latest"), "essential": true,
                    "portMappings": [{"containerPort": port}],
                    "logConfiguration": {"logDriver": "awslogs", "options": {"awslogs-group": group, "awslogs-region": r, "awslogs-stream-prefix": s.name}},
                }],
            })).await;
            match td {
                Ok(v) => {
                    let td_arn = v["taskDefinition"]["taskDefinitionArn"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    let mut body = json!({
                        "cluster": cluster, "serviceName": s.name, "taskDefinition": td_arn, "desiredCount": s.replicas, "launchType": "FARGATE",
                        "networkConfiguration": {"awsvpcConfiguration": {
                            "subnets": AZS.iter().filter_map(|az| ids.get(&format!("subnet-compute-{az}")).cloned()).collect::<Vec<_>>(),
                            "securityGroups": ids.get("sg-compute").cloned().into_iter().collect::<Vec<_>>(), "assignPublicIp": "DISABLED"}},
                    });
                    if let Some(tg) = &tg_arn {
                        body["loadBalancers"] = json!([{"targetGroupArn": tg, "containerName": s.name, "containerPort": port}]);
                    }
                    match c
                        .aws
                        .json(
                            "ecs",
                            "AmazonEC2ContainerServiceV20141113.CreateService",
                            "1.1",
                            body,
                        )
                        .await
                    {
                        Ok(v) => hub.update(
                            &svc_id,
                            "planned",
                            Some(
                                v["service"]["serviceArn"]
                                    .as_str()
                                    .unwrap_or_default()
                                    .to_string(),
                            ),
                            json!({"task_definition": td_arn}),
                        ),
                        Err(e) => hub.update(
                            &svc_id,
                            "planned",
                            None,
                            json!({"ecs_error": e.to_string()}),
                        ),
                    }
                }
                Err(e) => hub.update(
                    &svc_id,
                    "planned",
                    None,
                    json!({"ecs_error": e.to_string()}),
                ),
            }
        }
    }

    // --- datastores mirrored as managed services ---
    let storage_subnets: Vec<String> = AZS
        .iter()
        .filter_map(|az| ids.get(&format!("subnet-storage-{az}")).cloned())
        .collect();
    if !project.databases.is_empty() || !project.caches.is_empty() {
        let mut params = vec![
            p("DBSubnetGroupName", format!("{n}-storage")),
            p("DBSubnetGroupDescription", "storage tier"),
        ];
        for (i, s) in storage_subnets.iter().enumerate() {
            params.push(p(format!("SubnetIds.member.{}", i + 1), s.clone()));
        }
        let _ = c
            .aws
            .query(RDS.0, RDS.1, "CreateDBSubnetGroup", &params)
            .await;
    }
    let zz = crate::sizing::sizing(&project.profile);
    for d in &project.databases {
        if d.engine.contains("mongo") {
            hub.update(
                &format!("mongo:{}", d.name),
                "running",
                None,
                json!({"aws": "MongoDB container running locally (priced as managed cluster)"}),
            );
            continue;
        }
        let id = format!("rds:{}", d.name);
        let engine = if d.engine.contains("mysql") {
            "mysql"
        } else {
            "postgres"
        };
        let rds_id = aws_db_id(n, &d.name);
        let safe_dbname = {
            let s: String = d
                .name
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect();
            if s.starts_with(|c: char| c.is_ascii_alphabetic()) {
                s
            } else {
                format!("db_{s}")
            }
        };
        let res = c
            .aws
            .query(
                RDS.0,
                RDS.1,
                "CreateDBInstance",
                &[
                    p("DBInstanceIdentifier", rds_id.clone()),
                    p("DBInstanceClass", zz.db_class),
                    p("Engine", engine),
                    p("MasterUsername", "prodview"),
                    p("MasterUserPassword", "prodview-local-only"),
                    p("AllocatedStorage", zz.db_storage_gb.to_string()),
                    p("MultiAZ", zz.db_multi_az.to_string()),
                    p("BackupRetentionPeriod", zz.db_backup_days.to_string()),
                    p("StorageEncrypted", "true"),
                    p("DBName", safe_dbname),
                    p("DBSubnetGroupName", format!("{n}-storage")),
                ],
            )
            .await;
        match res {
            Ok(x) => hub.update(
                &id,
                "running",
                xml_one(&x, "DBInstanceArn").or(Some(rds_id)),
                json!({"aws": "RDS instance recorded"}),
            ),
            Err(e) => hub.update(
                &id,
                "running",
                None,
                json!({"aws": format!("not recorded in emulator: {}", err_code(&e))}),
            ),
        }
    }
    for cch in &project.caches {
        let id = format!("cache:{}", cch.name);
        let res = c
            .aws
            .query(
                ELC.0,
                ELC.1,
                "CreateReplicationGroup",
                &[
                    p("ReplicationGroupId", aws_name(n, &cch.name, 40)),
                    p("ReplicationGroupDescription", "prodview cache"),
                    p("Engine", "redis"),
                    p("CacheNodeType", zz.cache_class),
                    p("NumCacheClusters", zz.cache_nodes.to_string()),
                    p("AutomaticFailoverEnabled", (zz.cache_nodes > 1).to_string()),
                ],
            )
            .await;
        match res {
            Ok(x) => hub.update(
                &id,
                "running",
                xml_one(&x, "ARN"),
                json!({"aws": "ElastiCache group recorded"}),
            ),
            Err(e) => hub.update(
                &id,
                "running",
                None,
                json!({"aws": format!("not recorded in emulator: {}", err_code(&e))}),
            ),
        }
    }

    // --- buckets, queues, topics, secrets, crons ---
    for b in &project.buckets {
        let id = format!("bucket:{}", b.name);
        let mut bucket = aws_name(&runtime_slug(n), &runtime_slug(&b.name), 63).to_lowercase();
        while bucket.contains("--") {
            bucket = bucket.replace("--", "-");
        }
        if bucket.len() < 3 {
            bucket = format!("pv-{bucket}-bkt");
        }
        c.creating(&id);
        // every region except us-east-1 must be named in the request body
        let body = if r == "us-east-1" {
            vec![]
        } else {
            format!("<CreateBucketConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><LocationConstraint>{r}</LocationConstraint></CreateBucketConfiguration>").into_bytes()
        };
        match c.aws.s3("PUT", &format!("/{bucket}"), body).await {
            Ok(_) => {
                ids.insert(id.clone(), c.ok(&id, bucket));
            }
            Err(e) => c.fail(&id, &e),
        }
    }
    for q in &project.queues {
        let id = format!("queue:{}", q.name);
        c.creating(&id);
        let dlq = c
            .aws
            .json(
                "sqs",
                "AmazonSQS.CreateQueue",
                "1.0",
                json!({"QueueName": aws_name(n, &format!("{}-dlq", q.name), 80)}),
            )
            .await
            .ok();
        match c
            .aws
            .json(
                "sqs",
                "AmazonSQS.CreateQueue",
                "1.0",
                json!({"QueueName": aws_name(n, &q.name, 80)}),
            )
            .await
        {
            Ok(v) => {
                hub.update(&id, "ready", v["QueueUrl"].as_str().map(String::from), json!({"dead_letter": dlq.and_then(|d| d["QueueUrl"].as_str().map(String::from))}));
                ids.insert(
                    id.clone(),
                    v["QueueUrl"].as_str().unwrap_or_default().to_string(),
                );
            }
            Err(e) => c.fail(&id, &e),
        }
    }
    for t in &project.topics {
        let id = format!("topic:{}", t.name);
        c.creating(&id);
        match c
            .aws
            .query(
                SNS.0,
                SNS.1,
                "CreateTopic",
                &[p("Name", aws_name(n, &t.name, 256))],
            )
            .await
        {
            Ok(x) => {
                ids.insert(
                    id.clone(),
                    c.ok(&id, xml_one(&x, "TopicArn").unwrap_or_default()),
                );
            }
            Err(e) => c.fail(&id, &e),
        }
    }
    for s in &project.secrets {
        let id = format!("secret:{}", s.name);
        c.creating(&id);
        let value = secret_value(s);
        match c
            .aws
            .json(
                "secretsmanager",
                "secretsmanager.CreateSecret",
                "1.1",
                json!({"Name": format!("{n}/{}", s.name), "SecretString": value}),
            )
            .await
        {
            Ok(v) => {
                ids.insert(id.clone(), c.ok(&id, v["ARN"].as_str().unwrap_or_default()));
            }
            Err(e) => c.fail(&id, &e),
        }
    }
    for cr in &project.crons {
        hub.update(
            &format!("cron:{}", cr.name),
            "ready",
            None,
            json!({"note": "scheduler is managed, no AWS resource"}),
        );
    }
    Ok(ids)
}

/// An AWS-valid name within `max` characters: letters, digits and hyphens, the suffix
/// kept whole, the base shortened, no leading, trailing, or doubled hyphen (ALB/TG: 32).
pub fn aws_name(base: &str, suffix: &str, max: usize) -> String {
    let clean = |s: &str| {
        let mut out = String::new();
        for c in s.chars() {
            if c.is_ascii_alphanumeric() {
                out.push(c);
            } else if !out.ends_with('-') {
                out.push('-');
            }
        }
        out.trim_matches('-').to_string()
    };
    let suffix = clean(suffix);
    let room = max.saturating_sub(suffix.len() + if suffix.is_empty() { 0 } else { 1 });
    let mut b: String = clean(base).chars().take(room).collect();
    b = b.trim_matches('-').to_string();
    let out = if suffix.is_empty() {
        b
    } else if b.is_empty() {
        suffix.chars().take(max).collect()
    } else {
        format!("{b}-{suffix}")
    };
    out.trim_matches('-').to_string()
}

/// RDS identifier: <=63 chars, starts with an ASCII letter, no doubled or trailing hyphen.
pub fn aws_db_id(base: &str, suffix: &str) -> String {
    let raw = aws_name(base, suffix, 63).to_lowercase();
    if raw.starts_with(|c: char| c.is_ascii_alphabetic()) {
        raw
    } else {
        aws_name(&format!("db-{base}"), suffix, 63).to_lowercase()
    }
}

pub fn runtime_slug(s: &str) -> String {
    crate::runtime::slug(s)
}

fn secret_value(s: &crate::project::Named) -> String {
    match &s.value {
        Some(v) if v.starts_with("${") && v.ends_with('}') => {
            std::env::var(&v[2..v.len() - 1]).unwrap_or_default()
        }
        Some(v) => v.clone(),
        None => String::new(),
    }
}

fn applies(list: &[String], svc: &str) -> bool {
    list.is_empty() || list.iter().any(|s| s == svc)
}

fn env_name(
    explicit: &Option<String>,
    default_single: &str,
    prefix: &str,
    name: &str,
    count: usize,
) -> String {
    explicit.clone().unwrap_or_else(|| {
        if count == 1 {
            default_single.to_string()
        } else {
            format!("{prefix}_{}", name.to_uppercase().replace('-', "_"))
        }
    })
}

/// The environment one service receives: its env file, then everything prodview
/// wires (AWS endpoint and emulator credentials replace any real keys), then the
/// service's explicit `env`, which always wins.
pub fn service_env(
    project: &Project,
    svc_index: usize,
    aws: &Aws,
    ids: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let s = &project.services[svc_index];
    let mut env = BTreeMap::new();
    if let Some(f) = &s.env_file {
        env.extend(crate::runtime::read_env_file(&s.path.join(f)));
    }
    // outside systems stay present but never real: APIs → the local mock, datastores the
    // simulation does not own → the local one of the same kind (wired values come later)
    let url_re = regex::Regex::new(r"(?i)^([a-z0-9+]+://)(?:([^@/]*)@)?([^/?]+)(.*)$").unwrap();
    for (k, v) in env.iter_mut() {
        if crate::analyze::is_cors_allowlist_key(k) {
            continue;
        }
        if crate::safety::is_mail_prefix_key(k) && crate::safety::is_email_address(v) {
            if let Some((local, domain)) = v.trim().split_once('@') {
                if !crate::safety::is_local_host(domain) {
                    *v = format!("{local}@prodview.test");
                }
            }
            continue;
        }
        if let Some(kind) = crate::analyze::classify(k, v) {
            if kind == "smtp" && !v.contains("://") {
                let has_port = v
                    .rsplit_once(':')
                    .is_some_and(|(_, p)| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
                *v = if has_port {
                    format!("127.0.0.1:{}", crate::runtime::SMTP_PORT)
                } else {
                    "127.0.0.1".into()
                };
                continue;
            }
            if matches!(
                kind,
                "postgres" | "mysql" | "mongodb" | "redis" | "rabbitmq"
            ) {
                let hosts = crate::safety::hosts_of(v);
                if hosts.iter().any(|h| !crate::safety::is_local_host(h)) {
                    let port = match kind {
                        "mysql" => 3306,
                        "mongodb" => 27017,
                        "redis" => 6379,
                        "rabbitmq" => 5672,
                        _ => 5432,
                    };
                    if let Some(c) = url_re.captures(v) {
                        let auth = c
                            .get(2)
                            .map(|a| format!("{}@", a.as_str()))
                            .unwrap_or_default();
                        *v = format!("{}{}127.0.0.1:{}{}", &c[1], auth, port, &c[4]);
                    }
                }
                continue;
            }
        }
        if let Some(r) = crate::mock::rewrite_http(v) {
            *v = r;
        }
    }
    // email settings left empty in the example (EMAIL_HOST=, SMTP_PORT=) go to the mailbox
    let mail_re = regex::Regex::new(
        r"^(EMAIL|SMTP|MAIL|MAILER)_(HOST|HOSTNAME|SERVER|ADDR|ADDRESS|PORT|USER|USERNAME|PASSWORD|PASS|FROM|FROM_ADDRESS|EMAIL_ADDRESS|SENDER)$",
    )
    .unwrap();
    for (k, v) in env.iter_mut() {
        if !v.is_empty() {
            continue;
        }
        if let Some(c) = mail_re.captures(&k.to_uppercase()) {
            *v = match &c[2] {
                "HOST" | "HOSTNAME" | "SERVER" | "ADDR" | "ADDRESS" => "127.0.0.1".into(),
                "PORT" => crate::runtime::SMTP_PORT.to_string(),
                "FROM" | "FROM_ADDRESS" | "EMAIL_ADDRESS" | "SENDER" => {
                    "noreply@prodview.test".into()
                }
                _ => "prodview".into(),
            };
        }
    }
    let port = aws
        .endpoint
        .rsplit(':')
        .next()
        .unwrap_or("9297")
        .to_string();
    for (k, v) in [
        ("AWS_ENDPOINT_URL", aws.endpoint.clone()),
        ("AWS_CA_BUNDLE", "/prodview-aws/ca.pem".into()),
        ("NODE_EXTRA_CA_CERTS", "/prodview-aws/bundle.pem".into()),
        ("AWS_ACCESS_KEY_ID", aws.access_key.clone()),
        ("AWS_SECRET_ACCESS_KEY", aws.secret_key.clone()),
        ("AWS_REGION", project.region.clone()),
        ("AWS_DEFAULT_REGION", project.region.clone()),
        ("AWS_EC2_METADATA_DISABLED", "true".into()),
        ("AWS_DISABLE_HOST_PREFIX_INJECTION", "true".into()),
        ("PRODVIEW", "1".into()),
        ("PRODVIEW_AWS_PORT", port),
    ] {
        env.insert(k.into(), v);
    }
    env.remove("AWS_SESSION_TOKEN");
    env.remove("AWS_PROFILE");
    for (i, d) in project
        .databases
        .iter()
        .enumerate()
        .filter(|(_, d)| applies(&d.services, &s.name))
    {
        let port = plan::db_port_for(&d.engine, i);
        let dbname = &d.name;
        let is_mongo = d.engine.contains("mongo");
        let is_mysql = d.engine.contains("mysql");
        let tmpl = d.url_template.clone().unwrap_or_else(|| {
            if is_mongo {
                "mongodb://{host}:{port}/{db}".into()
            } else if is_mysql {
                "mysql://{user}:{password}@{host}:{port}/{db}".into()
            } else {
                "postgresql://{user}:{password}@{host}:{port}/{db}".into()
            }
        });
        let user = if is_mysql { "root" } else { "prodview" };
        let url = tmpl
            .replace("{user}", user)
            .replace("{password}", "prodview")
            .replace("{host}", "127.0.0.1")
            .replace("{port}", &port.to_string())
            .replace("{db}", dbname);
        let default_key = if is_mongo {
            "MONGODB_URI"
        } else {
            "DATABASE_URL"
        };
        env.insert(
            env_name(
                &d.env,
                default_key,
                default_key,
                &d.name,
                project.databases.len(),
            ),
            url,
        );
        // apps that use split settings (DB_HOST, DB_HOSTNAME, DB_SERVER, DB_PSWD, PGHOST …) are rewired too
        let keys: Vec<String> = env.keys().cloned().collect();
        let prefixes: &[&str] = if is_mongo {
            &["MONGO_", "MONGODB_"]
        } else if is_mysql {
            &["DB_", "DATABASE_", "MYSQL_", "MARIADB_"]
        } else {
            &["DB_", "DATABASE_", "POSTGRES_", "POSTGRESQL_", "PG"]
        };
        for prefix in prefixes {
            let has_host = ["HOST", "HOSTNAME", "SERVER", "ADDR", "ADDRESS"]
                .iter()
                .any(|sfx| keys.iter().any(|k| k == &format!("{prefix}{sfx}")));
            if !has_host {
                continue;
            }
            for k in &keys {
                let Some(rest) = k.strip_prefix(prefix) else {
                    continue;
                };
                let v = match rest {
                    "HOST" | "HOSTNAME" | "SERVER" | "ADDR" | "ADDRESS" => "127.0.0.1".to_string(),
                    "PORT" => port.to_string(),
                    "USER" | "USERNAME" => user.to_string(),
                    "PASSWORD" | "PASS" | "PSWD" | "PWD" => "prodview".to_string(),
                    "NAME" | "DATABASE" | "DB" | "DBNAME" => dbname.to_string(),
                    "SSL" | "SSLMODE" => {
                        if rest == "SSLMODE" {
                            "disable".into()
                        } else {
                            "false".into()
                        }
                    }
                    _ => continue,
                };
                env.insert(k.clone(), v);
            }
        }
        if !is_mongo && project.analysis.frameworks.contains("Spring Boot") {
            let jdbc_engine = if is_mysql { "mysql" } else { "postgresql" };
            env.entry("SPRING_DATASOURCE_URL".into())
                .or_insert_with(|| format!("jdbc:{jdbc_engine}://127.0.0.1:{port}/{dbname}"));
            env.entry("SPRING_DATASOURCE_USERNAME".into())
                .or_insert_with(|| user.to_string());
            env.entry("SPRING_DATASOURCE_PASSWORD".into())
                .or_insert_with(|| "prodview".to_string());
        }
    }
    for (i, c) in project
        .caches
        .iter()
        .enumerate()
        .filter(|(_, c)| applies(&c.services, &s.name))
    {
        let port = plan::cache_port(i);
        env.insert(
            env_name(
                &c.env,
                "REDIS_URL",
                "REDIS_URL",
                &c.name,
                project.caches.len(),
            ),
            format!("redis://127.0.0.1:{port}/0"),
        );
        let keys: Vec<String> = env.keys().cloned().collect();
        for prefix in ["REDIS_", "CACHE_", "VALKEY_"] {
            if ["HOST", "HOSTNAME", "SERVER", "ADDR"]
                .iter()
                .any(|sfx| keys.iter().any(|k| k == &format!("{prefix}{sfx}")))
            {
                for k in &keys {
                    let Some(rest) = k.strip_prefix(prefix) else {
                        continue;
                    };
                    match rest {
                        "HOST" | "HOSTNAME" | "SERVER" | "ADDR" => {
                            env.insert(k.clone(), "127.0.0.1".into());
                        }
                        "PORT" => {
                            env.insert(k.clone(), port.to_string());
                        }
                        "PASSWORD" | "PASS" => {
                            env.insert(k.clone(), String::new());
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    // Synthesize deterministic local-only simulation secrets for required secret keys from
    // .env.sample / .env.example when unset, so apps that fail-fast on missing HMAC_KEY boot cleanly.
    for key in &project.analysis.sample_secret_keys {
        if env.get(key).is_none_or(|v| v.is_empty()) {
            use sha2::{Digest, Sha256};
            let digest =
                Sha256::digest(format!("prodview-sim-only:{}:{key}", project.name).as_bytes());
            env.insert(key.clone(), hex::encode(digest));
        }
    }
    for b in project
        .buckets
        .iter()
        .filter(|b| applies(&b.services, &s.name))
    {
        if let Some(v) = ids.get(&format!("bucket:{}", b.name)) {
            env.insert(
                env_name(
                    &b.env,
                    "S3_BUCKET",
                    "S3_BUCKET",
                    &b.name,
                    project.buckets.len(),
                ),
                v.clone(),
            );
        }
    }
    for q in project
        .queues
        .iter()
        .filter(|q| applies(&q.services, &s.name))
    {
        if let Some(v) = ids.get(&format!("queue:{}", q.name)) {
            env.insert(
                env_name(
                    &q.env,
                    "QUEUE_URL",
                    "QUEUE_URL",
                    &q.name,
                    project.queues.len(),
                ),
                v.clone(),
            );
        }
    }
    for t in project
        .topics
        .iter()
        .filter(|t| applies(&t.services, &s.name))
    {
        if let Some(v) = ids.get(&format!("topic:{}", t.name)) {
            env.insert(
                env_name(
                    &t.env,
                    "TOPIC_ARN",
                    "TOPIC_ARN",
                    &t.name,
                    project.topics.len(),
                ),
                v.clone(),
            );
        }
    }
    for sec in project
        .secrets
        .iter()
        .filter(|x| applies(&x.services, &s.name))
    {
        let v = secret_value(sec);
        if !v.is_empty() {
            env.insert(sec.env.clone().unwrap_or_else(|| sec.name.clone()), v);
        }
    }
    // explicit values may reference wired ones: AWS_S3_BUCKET_NAME = "${S3_BUCKET}"
    let re = regex::Regex::new(r"\$\{([A-Za-z0-9_]+)\}").unwrap();
    let wired = env.clone();
    for (k, v) in &s.env {
        let v = re.replace_all(v, |c: &regex::Captures| {
            wired.get(&c[1]).cloned().unwrap_or_default()
        });
        env.insert(k.clone(), v.into_owned());
    }
    env.insert("AWS_ENDPOINT_URL".into(), aws.endpoint.clone());
    let per_service: Vec<String> = env
        .keys()
        .filter(|k| k.starts_with("AWS_ENDPOINT_URL_"))
        .cloned()
        .collect();
    for k in per_service {
        env.insert(k, aws.endpoint.clone());
    }
    env.remove("AWS_SESSION_TOKEN");
    env.remove("AWS_PROFILE");
    env
}
