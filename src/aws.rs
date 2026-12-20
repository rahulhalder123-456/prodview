//! Minimal AWS client: Signature V4 over the three wire protocols the provisioner
//! needs (Query/XML for EC2, ELBv2, IAM, RDS, ElastiCache, SNS; JSON for ECS, ECR,
//! Secrets Manager, CloudWatch Logs, SQS; REST for S3). It talks only to the
//! emulator endpoint, trusting the emulator's own CA.

use anyhow::{anyhow, bail, Context, Result};
use hmac::{Hmac, Mac};
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::Path;

type HmacSha256 = Hmac<Sha256>;

#[derive(Clone)]
pub struct Aws {
    http: reqwest::Client,
    pub endpoint: String,
    host: String,
    pub region: String,
    pub access_key: String,
    pub secret_key: String,
}

/// Error from the emulator: AWS error code + message.
#[derive(Debug)]
pub struct AwsError {
    pub code: String,
    pub message: String,
}
impl std::fmt::Display for AwsError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for AwsError {}

fn sha_hex(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}
fn hmac(key: &[u8], msg: &str) -> Vec<u8> {
    let mut m = HmacSha256::new_from_slice(key).unwrap();
    m.update(msg.as_bytes());
    m.finalize().into_bytes().to_vec()
}
/// RFC 3986 encoding as SigV4 requires.
pub fn enc(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

impl Aws {
    /// Reads the credentials and CA the emulator wrote into `dir` (…/<port>/).
    pub fn from_emulator_dir(dir: &Path, port: u16, region: &str) -> Result<Self> {
        let creds = std::fs::read_to_string(dir.join("emulator_credentials"))
            .context("emulator credentials not written yet")?;
        let get = |k: &str| {
            Regex::new(&format!(r"{k}\s*=\s*(\S+)"))
                .unwrap()
                .captures(&creds)
                .map(|c| c[1].to_string())
                .ok_or_else(|| anyhow!("{k} missing"))
        };
        let ca = std::fs::read(dir.join("ca.pem"))?;
        let http = reqwest::Client::builder()
            .add_root_certificate(reqwest::Certificate::from_pem(&ca)?)
            .timeout(std::time::Duration::from_secs(30))
            .build()?;
        Ok(Self {
            http,
            endpoint: format!("https://127.0.0.1:{port}"),
            host: format!("127.0.0.1:{port}"),
            region: region.into(),
            access_key: get("aws_access_key_id")?,
            secret_key: get("aws_secret_access_key")?,
        })
    }

    #[cfg(test)]
    pub fn for_tests() -> Self {
        Self {
            http: reqwest::Client::new(),
            endpoint: "https://127.0.0.1:9297".into(),
            host: "127.0.0.1:9297".into(),
            region: "us-east-1".into(),
            access_key: "AKIAEMULATOR".into(),
            secret_key: "x".into(),
        }
    }

    pub async fn healthy(&self) -> bool {
        self.http
            .get(format!("{}/__admin/health", self.endpoint))
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    }

    async fn send(
        &self,
        method: &str,
        service: &str,
        path: &str,
        query: &str,
        mut headers: Vec<(String, String)>,
        body: Vec<u8>,
    ) -> Result<(u16, String)> {
        let now = chrono::Utc::now();
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let date = now.format("%Y%m%d").to_string();
        let payload_hash = sha_hex(&body);
        headers.push(("host".into(), self.host.clone()));
        headers.push(("x-amz-date".into(), amz_date.clone()));
        headers.push(("x-amz-content-sha256".into(), payload_hash.clone()));
        headers.sort_by(|a, b| a.0.cmp(&b.0));
        let canon_headers: String = headers
            .iter()
            .map(|(k, v)| format!("{}:{}\n", k, v.trim()))
            .collect();
        let signed: String = headers
            .iter()
            .map(|(k, _)| k.as_str())
            .collect::<Vec<_>>()
            .join(";");
        let canon_req =
            format!("{method}\n{path}\n{query}\n{canon_headers}\n{signed}\n{payload_hash}");
        let scope = format!("{date}/{}/{service}/aws4_request", self.region);
        let to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
            sha_hex(canon_req.as_bytes())
        );
        let k = hmac(format!("AWS4{}", self.secret_key).as_bytes(), &date);
        let k = hmac(&k, &self.region);
        let k = hmac(&k, service);
        let k = hmac(&k, "aws4_request");
        let sig = hex::encode(hmac(&k, &to_sign));
        let auth = format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={sig}",
            self.access_key
        );

        let url = if query.is_empty() {
            format!("{}{path}", self.endpoint)
        } else {
            format!("{}{path}?{query}", self.endpoint)
        };
        let mut req = self
            .http
            .request(method.parse()?, url)
            .header("authorization", auth);
        for (k, v) in &headers {
            if k != "host" {
                req = req.header(k, v);
            }
        }
        let resp = req
            .body(body)
            .send()
            .await
            .with_context(|| format!("{service} request failed"))?;
        let status = resp.status().as_u16();
        Ok((status, resp.text().await.unwrap_or_default()))
    }

    /// Query protocol (form POST, XML response).
    pub async fn query(
        &self,
        service: &str,
        version: &str,
        action: &str,
        params: &[(String, String)],
    ) -> Result<String> {
        let mut all = vec![
            ("Action".to_string(), action.to_string()),
            ("Version".to_string(), version.to_string()),
        ];
        all.extend_from_slice(params);
        let body = all
            .iter()
            .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
            .collect::<Vec<_>>()
            .join("&");
        let headers = vec![(
            "content-type".to_string(),
            "application/x-www-form-urlencoded; charset=utf-8".to_string(),
        )];
        let (status, text) = self
            .send("POST", service, "/", "", headers, body.into_bytes())
            .await?;
        if status >= 300 {
            bail!(AwsError {
                code: xml_one(&text, "Code").unwrap_or_else(|| status.to_string()),
                message: xml_one(&text, "Message").unwrap_or(text)
            });
        }
        Ok(text)
    }

    /// JSON protocol (X-Amz-Target).
    pub async fn json(
        &self,
        service: &str,
        target: &str,
        json_version: &str,
        body: Value,
    ) -> Result<Value> {
        let headers = vec![
            (
                "content-type".to_string(),
                format!("application/x-amz-json-{json_version}"),
            ),
            ("x-amz-target".to_string(), target.to_string()),
        ];
        let (status, text) = self
            .send(
                "POST",
                service,
                "/",
                "",
                headers,
                body.to_string().into_bytes(),
            )
            .await?;
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status >= 300 {
            let code = v["__type"]
                .as_str()
                .or(v["code"].as_str())
                .unwrap_or("Error");
            let code = code.rsplit('#').next().unwrap_or(code).to_string();
            let message = v["message"]
                .as_str()
                .or(v["Message"].as_str())
                .unwrap_or(&text)
                .to_string();
            bail!(AwsError { code, message });
        }
        Ok(v)
    }

    /// S3 REST, path-style.
    pub async fn s3(&self, method: &str, path: &str, body: Vec<u8>) -> Result<(u16, String)> {
        let segs: Vec<String> = path.split('/').map(enc).collect();
        let (status, text) = self
            .send(method, "s3", &segs.join("/"), "", vec![], body)
            .await?;
        if status >= 300 {
            bail!(AwsError {
                code: xml_one(&text, "Code").unwrap_or_else(|| status.to_string()),
                message: xml_one(&text, "Message").unwrap_or(text)
            });
        }
        Ok((status, text))
    }
}

/// First `<tag ...>value</tag>` in an XML document, with basic entity unescaping.
pub fn xml_one(xml: &str, tag: &str) -> Option<String> {
    let t = regex::escape(tag);
    let raw = Regex::new(&format!(r"<{t}(?:\s[^>]*)?>([^<]*)</{t}>"))
        .ok()?
        .captures(xml)?[1]
        .to_string();
    Some(
        raw.replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'"),
    )
}

/// Flattens nested query parameters: ("Tags.member.1.Key", "x").
pub fn p(k: impl Into<String>, v: impl Into<String>) -> (String, String) {
    (k.into(), v.into())
}

pub fn err_code(e: &anyhow::Error) -> String {
    e.downcast_ref::<AwsError>()
        .map(|a| a.code.clone())
        .unwrap_or_else(|| "Error".into())
}
