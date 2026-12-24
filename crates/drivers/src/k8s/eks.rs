//! `openporch/k8s-cluster-eks`: an EKS cluster, described with the
//! definition's cloud account, and a token for it.

use std::time::{Duration, SystemTime};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Map, Value, json};

use super::client::{ClusterAccess, ClusterAuth, KubeClient};
use super::{
    CALL_TIMEOUT, MAX_RESPONSE_BYTES, check_type, cluster_outputs_schema, invalid, opt_str, outputs,
};
use crate::{
    Capabilities, DeleteOutcome, Driver, DriverError, DriverFuture, DriverInfo, DriverOutputs,
    DriverRequest, Observation, Plan, PutOutcome, SecretMap, Targets,
};

const ID: &str = "openporch/k8s-cluster-eks";

/// How long the presigned request inside a token is valid. EKS accepts a
/// token for fifteen minutes regardless; `aws-iam-authenticator` signs for 60
/// seconds, and so does this.
const PRESIGN_EXPIRES: Duration = Duration::from_secs(60);

/// The prefix of an EKS token.
const TOKEN_PREFIX: &str = "k8s-aws-v1.";

/// Where the EKS API is called.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EksConfig {
    /// The EKS endpoint for every region, as for an emulator or a test server.
    /// Tokens always presign the real regional STS endpoint, which EKS checks.
    pub endpoint: Option<String>,
}

impl EksConfig {
    /// The endpoint from `AWS_ENDPOINT_URL_EKS` or `AWS_ENDPOINT_URL`, as the
    /// AWS SDKs read them.
    pub fn from_env() -> Self {
        let endpoint = ["AWS_ENDPOINT_URL_EKS", "AWS_ENDPOINT_URL"]
            .into_iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()));
        Self { endpoint }
    }
}

/// Describes the EKS cluster `name` in `region` with the definition's account
/// credentials, and outputs its endpoint and CA with a token for it.
#[derive(Debug, Clone)]
pub struct Eks {
    info: DriverInfo,
    config: EksConfig,
    http: reqwest::Client,
}

impl Eks {
    pub fn new(config: EksConfig) -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let http = reqwest::Client::builder()
            .timeout(CALL_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Self {
            info: DriverInfo {
                id: ID.into(),
                protocol_version: "builtin".into(),
                cookie_version: 0,
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "values": {
                            "type": "object",
                            "properties": {
                                "name": {"type": "string"},
                                "region": {"type": "string"},
                                "loadbalancer": {"type": "string"}
                            },
                            "required": ["name"]
                        }
                    }
                }),
                output_schema: cluster_outputs_schema(),
                capabilities: Capabilities {
                    targets: Targets {
                        resources: true,
                        workloads: false,
                        triggers: false,
                    },
                    observe: true,
                    recover: true,
                    preview: true,
                    cancel: false,
                },
            },
            config,
            http,
        }
    }

    async fn observe(&self, req: &DriverRequest) -> Result<DriverOutputs, DriverError> {
        let inputs = Inputs::parse(req)?;
        let creds = AwsKeys::from_request(req.credentials.as_ref())?;
        let region = inputs
            .region
            .clone()
            .or_else(|| creds.region.clone())
            .ok_or_else(|| {
                invalid(format!(
                    "`{ID}` needs the input `region`, or a cloud account with a region"
                ))
            })?;
        let cluster = self.describe(&creds, &inputs.name, &region).await?;
        let token = eks_token(
            &creds.access_key_id,
            &creds.secret_access_key,
            creds.session_token.as_deref(),
            &inputs.name,
            &region,
            SystemTime::now(),
        )?;
        let access = ClusterAccess {
            server: cluster.endpoint,
            ca_data: Some(cluster.ca_data),
            auth: ClusterAuth::Token(token),
        };
        // Fails early on an endpoint or CA a client cannot use.
        KubeClient::new(&access)?;
        let mut extra = vec![("region", region)];
        if let Some(lb) = inputs.loadbalancer {
            extra.push(("loadbalancer", lb));
        }
        Ok(outputs(
            &access,
            &inputs.name,
            extra,
            cluster.arn.into_iter().collect(),
        ))
    }

    /// `DescribeCluster`, signed with SigV4.
    async fn describe(
        &self,
        creds: &AwsKeys,
        name: &str,
        region: &str,
    ) -> Result<Described, DriverError> {
        use aws_sigv4::http_request::{SignableBody, SignableRequest, SigningSettings, sign};
        use aws_sigv4::sign::v4;

        let base = match &self.config.endpoint {
            Some(e) => e.trim_end_matches('/').to_owned(),
            None => format!("https://eks.{region}.{}", domain(region)),
        };
        let url = format!("{base}/clusters/{name}");
        let identity = aws_credential_types::Credentials::new(
            creds.access_key_id.clone(),
            creds.secret_access_key.clone(),
            creds.session_token.clone(),
            None,
            "openporch",
        )
        .into();
        let params = v4::SigningParams::builder()
            .identity(&identity)
            .region(region)
            .name("eks")
            .time(SystemTime::now())
            .settings(SigningSettings::default())
            .build()
            .map_err(|e| invalid(format!("signing DescribeCluster: {e}")))?
            .into();
        let signable =
            SignableRequest::new("GET", &url, std::iter::empty(), SignableBody::Bytes(&[]))
                .map_err(|e| invalid(format!("signing DescribeCluster: {e}")))?;
        let (instructions, _) = sign(signable, &params)
            .map_err(|e| invalid(format!("signing DescribeCluster: {e}")))?
            .into_parts();
        let mut call = self.http.get(&url).header("accept", "application/json");
        for (k, v) in instructions.headers() {
            call = call.header(k, v);
        }
        let mut res = call.send().await.map_err(|e| DriverError::Transient {
            message: format!("EKS DescribeCluster could not reach {base}: {e}"),
            retry_after: None,
        })?;
        let status = res.status().as_u16();
        let mut bytes = Vec::new();
        while let Some(chunk) = res.chunk().await.map_err(|e| DriverError::Transient {
            message: format!("reading EKS DescribeCluster failed: {e}"),
            retry_after: None,
        })? {
            if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(invalid("EKS DescribeCluster answered with too many bytes"));
            }
            bytes.extend_from_slice(&chunk);
        }
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        let error = || {
            let kind = body
                .get("__type")
                .or_else(|| body.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .rsplit('#')
                .next()
                .unwrap_or("")
                .to_owned();
            let message = body
                .get("message")
                .or_else(|| body.get("Message"))
                .and_then(Value::as_str)
                .unwrap_or("no message")
                .to_owned();
            format!(
                "EKS DescribeCluster of `{name}` in {region} failed with HTTP {status} {kind}: {message}"
            )
        };
        match status {
            200..=299 => {}
            429 | 500..=599 => {
                return Err(DriverError::Transient {
                    message: error(),
                    retry_after: None,
                });
            }
            _ => return Err(invalid(error())),
        }
        let cluster = body
            .get("cluster")
            .ok_or_else(|| invalid("EKS DescribeCluster answered without a cluster"))?;
        let field = |path: &[&str]| {
            path.iter()
                .try_fold(cluster, |v, k| v.get(k))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        match field(&["status"]).as_deref() {
            Some("ACTIVE" | "UPDATING") => {}
            Some("CREATING") | Some("PENDING") => {
                return Err(DriverError::Transient {
                    message: format!("EKS cluster `{name}` in {region} is still being created"),
                    retry_after: Some(Duration::from_secs(30)),
                });
            }
            Some(other) => {
                return Err(invalid(format!(
                    "EKS cluster `{name}` in {region} is {other}, not ACTIVE"
                )));
            }
            None => return Err(invalid("EKS DescribeCluster answered without a status")),
        }
        Ok(Described {
            endpoint: field(&["endpoint"]).ok_or_else(|| {
                invalid(format!("EKS cluster `{name}` in {region} has no endpoint"))
            })?,
            ca_data: field(&["certificateAuthority", "data"]).ok_or_else(|| {
                invalid(format!(
                    "EKS cluster `{name}` in {region} has no certificate authority"
                ))
            })?,
            arn: field(&["arn"]),
        })
    }
}

/// What `DescribeCluster` returned.
struct Described {
    endpoint: String,
    ca_data: String,
    arn: Option<String>,
}

/// The definition's inputs.
struct Inputs {
    name: String,
    region: Option<String>,
    loadbalancer: Option<String>,
}

impl Inputs {
    fn parse(req: &DriverRequest) -> Result<Self, DriverError> {
        check_type(ID, &req.resource_type)?;
        check_values(&req.values)?;
        if !req.secrets.is_empty() {
            return Err(invalid(format!(
                "`{ID}` takes no secret inputs; it uses the definition's cloud account"
            )));
        }
        Ok(Self {
            name: opt_str(&req.values, "name", "input")?
                .ok_or_else(|| invalid(format!("`{ID}` needs the input `name`")))?
                .to_owned(),
            region: opt_str(&req.values, "region", "input")?.map(str::to_owned),
            loadbalancer: opt_str(&req.values, "loadbalancer", "input")?.map(str::to_owned),
        })
    }
}

/// Checks input names and, when they are not placeholders, the cluster name
/// and region.
fn check_values(values: &Map<String, Value>) -> Result<(), DriverError> {
    for key in values.keys() {
        if !matches!(key.as_str(), "name" | "region" | "loadbalancer") {
            return Err(invalid(format!(
                "unknown `{ID}` input `{key}`; the inputs are `name`, `region` and `loadbalancer`"
            )));
        }
    }
    let placeholder = |s: &str| s.contains("${");
    if let Some(name) = opt_str(values, "name", "input")?
        && !placeholder(name)
        && !valid_cluster_name(name)
    {
        return Err(invalid(format!(
            "`{name}` is not an EKS cluster name: up to 100 letters, digits, `-` and `_`, \
             starting with a letter or digit"
        )));
    }
    if let Some(region) = opt_str(values, "region", "input")?
        && !placeholder(region)
        && !valid_region(region)
    {
        return Err(invalid(format!("`{region}` is not an AWS region")));
    }
    Ok(())
}

/// Checks a definition's inputs without calling AWS.
pub(crate) fn check_definition(
    values: &Map<String, Value>,
    secrets: &Map<String, Value>,
) -> Result<(), String> {
    if !secrets.is_empty() {
        return Err(format!(
            "`{ID}` takes no secret inputs; it uses the definition's cloud account"
        ));
    }
    check_values(values).map_err(|e| e.to_string())?;
    if opt_str(values, "name", "input")
        .map_err(|e| e.to_string())?
        .is_none()
    {
        return Err(format!("`{ID}` needs the input `name`"));
    }
    Ok(())
}

fn valid_cluster_name(name: &str) -> bool {
    name.len() <= 100
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn valid_region(region: &str) -> bool {
    !region.is_empty()
        && region.len() <= 32
        && region
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// The partition's domain for `region`.
fn domain(region: &str) -> &'static str {
    if region.starts_with("cn-") {
        "amazonaws.com.cn"
    } else {
        "amazonaws.com"
    }
}

/// Account credentials as the executor passes them to drivers.
struct AwsKeys {
    access_key_id: String,
    secret_access_key: String,
    session_token: Option<String>,
    region: Option<String>,
}

impl AwsKeys {
    fn from_request(credentials: Option<&SecretMap>) -> Result<Self, DriverError> {
        let c = credentials.ok_or_else(|| {
            invalid(format!(
                "`{ID}` needs a `driver_account`: the cloud account that can describe the cluster"
            ))
        })?;
        let get = |k: &str| {
            c.expose()
                .get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        Ok(Self {
            access_key_id: get("AccessKeyId")
                .ok_or_else(|| invalid("the cloud account gave no access key"))?,
            secret_access_key: get("SecretAccessKey")
                .ok_or_else(|| invalid("the cloud account gave no secret key"))?,
            session_token: get("SessionToken"),
            region: get("Region"),
        })
    }
}

/// An EKS token for `cluster`: `k8s-aws-v1.` and the unpadded URL-safe base64
/// of an STS `GetCallerIdentity` URL in `region`, presigned at `now` with the
/// header `x-k8s-aws-id: <cluster>` signed, as `aws-iam-authenticator` makes it.
pub fn eks_token(
    access_key_id: &str,
    secret_access_key: &str,
    session_token: Option<&str>,
    cluster: &str,
    region: &str,
    now: SystemTime,
) -> Result<String, DriverError> {
    use aws_sigv4::http_request::{
        SignableBody, SignableRequest, SignatureLocation, SigningSettings, sign,
    };
    use aws_sigv4::sign::v4;

    let host = format!("sts.{region}.{}", domain(region));
    let base = [("Action", "GetCallerIdentity"), ("Version", "2011-06-15")];
    let url = format!("https://{host}/?Action=GetCallerIdentity&Version=2011-06-15");
    let identity = aws_credential_types::Credentials::new(
        access_key_id,
        secret_access_key,
        session_token.map(str::to_owned),
        None,
        "openporch",
    )
    .into();
    let mut settings = SigningSettings::default();
    settings.signature_location = SignatureLocation::QueryParams;
    settings.expires_in = Some(PRESIGN_EXPIRES);
    let params = v4::SigningParams::builder()
        .identity(&identity)
        .region(region)
        .name("sts")
        .time(now)
        .settings(settings)
        .build()
        .map_err(|e| invalid(format!("signing an EKS token: {e}")))?
        .into();
    let headers = [("host", host.as_str()), ("x-k8s-aws-id", cluster)];
    let signable = SignableRequest::new("GET", &url, headers.into_iter(), SignableBody::Bytes(&[]))
        .map_err(|e| invalid(format!("signing an EKS token: {e}")))?;
    let (instructions, _) = sign(signable, &params)
        .map_err(|e| invalid(format!("signing an EKS token: {e}")))?
        .into_parts();
    // The query in the order botocore and `aws-iam-authenticator` write it,
    // so a token can be compared with theirs.
    const ORDER: [&str; 9] = [
        "Action",
        "Version",
        "X-Amz-Algorithm",
        "X-Amz-Credential",
        "X-Amz-Date",
        "X-Amz-Expires",
        "X-Amz-SignedHeaders",
        "X-Amz-Security-Token",
        "X-Amz-Signature",
    ];
    let mut pairs: Vec<(String, String)> = base
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    let mut signature = None;
    for (k, v) in instructions.params() {
        if *k == "X-Amz-Signature" {
            signature = Some(v.to_string());
        } else {
            pairs.push(((*k).to_owned(), v.to_string()));
        }
    }
    let signature = signature.ok_or_else(|| invalid("signing an EKS token gave no signature"))?;
    pairs.sort_by_key(|(k, _)| ORDER.iter().position(|o| o == k).unwrap_or(ORDER.len()));
    pairs.push(("X-Amz-Signature".into(), signature));
    let query = pairs
        .iter()
        .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    let presigned = format!("https://{host}/?{query}");
    Ok(format!(
        "{TOKEN_PREFIX}{}",
        URL_SAFE_NO_PAD.encode(presigned)
    ))
}

/// Percent-encodes all but RFC 3986 unreserved characters.
fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

impl Driver for Eks {
    fn info(&self) -> &DriverInfo {
        &self.info
    }

    fn short_lived_secrets(&self) -> bool {
        true
    }

    fn plan<'a>(&'a self, req: &'a DriverRequest) -> DriverFuture<'a, Plan> {
        Box::pin(async move {
            Inputs::parse(req)?;
            Ok(Plan::NoEffects)
        })
    }

    fn plan_delete<'a>(&'a self, _req: &'a DriverRequest) -> DriverFuture<'a, Plan> {
        Box::pin(async { Ok(Plan::NoEffects) })
    }

    fn put<'a>(&'a self, req: &'a DriverRequest) -> DriverFuture<'a, PutOutcome> {
        Box::pin(async move {
            Ok(PutOutcome::Ready {
                outputs: self.observe(req).await?,
                cookie: None,
            })
        })
    }

    fn get<'a>(&'a self, req: &'a DriverRequest) -> DriverFuture<'a, Observation> {
        Box::pin(async move { super::observation(self.observe(req).await) })
    }

    /// The cluster is not openporch's: deleting the resource leaves it alone.
    fn delete<'a>(&'a self, _req: &'a DriverRequest) -> DriverFuture<'a, DeleteOutcome> {
        Box::pin(async { Ok(DeleteOutcome::Deleted) })
    }
}
