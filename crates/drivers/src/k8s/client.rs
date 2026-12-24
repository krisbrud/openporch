//! A small Kubernetes API client: HTTPS to the API server with its CA, and a
//! bearer token or client certificate.

use std::fmt;

use serde_json::Value;

use super::{CALL_TIMEOUT, MAX_RESPONSE_BYTES, invalid, pem};
use crate::DriverError;

/// What a cluster presents to prove who openporch is. `Debug` hides the values.
#[derive(Clone, PartialEq, Eq)]
pub enum ClusterAuth {
    /// A bearer token, such as a service account token or an EKS token.
    Token(String),
    /// A client certificate and its private key, each PEM or base64 PEM.
    ClientCert { cert: String, key: String },
}

impl fmt::Debug for ClusterAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Token(_) => "Token([REDACTED])",
            Self::ClientCert { .. } => "ClientCert([REDACTED])",
        })
    }
}

/// How to reach a cluster's API server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterAccess {
    /// The API server's `https://` URL.
    pub server: String,
    /// The CA that signs the server's certificate, PEM or base64 PEM. Without
    /// it the server must present a publicly trusted certificate.
    pub ca_data: Option<String>,
    pub auth: ClusterAuth,
}

impl ClusterAccess {
    /// Reads a `k8s-cluster` resource's outputs: values `server` and `ca_data`,
    /// secrets `token` or `client_cert` and `client_key`.
    pub fn from_outputs(
        values: &serde_json::Map<String, Value>,
        secrets: &serde_json::Map<String, Value>,
    ) -> Result<Self, DriverError> {
        let server = super::opt_str(values, "server", "cluster output")?
            .ok_or_else(|| invalid("the cluster has no `server` output"))?;
        let ca_data = super::opt_str(values, "ca_data", "cluster output")?.map(str::to_owned);
        let auth = auth(secrets, "cluster output")?;
        Ok(Self {
            server: server.to_owned(),
            ca_data,
            auth,
        })
    }
}

/// Reads `token`, or `client_cert` and `client_key`, from `secrets`.
pub(super) fn auth(
    secrets: &serde_json::Map<String, Value>,
    what: &str,
) -> Result<ClusterAuth, DriverError> {
    let token = super::opt_str(secrets, "token", what)?;
    let cert = super::opt_str(secrets, "client_cert", what)?;
    let key = super::opt_str(secrets, "client_key", what)?;
    match (token, cert, key) {
        (Some(t), None, None) => Ok(ClusterAuth::Token(t.to_owned())),
        (None, Some(c), Some(k)) => Ok(ClusterAuth::ClientCert {
            cert: c.to_owned(),
            key: k.to_owned(),
        }),
        (None, None, None) => Err(invalid(format!(
            "the cluster needs a {what} `token`, or `client_cert` and `client_key`"
        ))),
        (Some(_), _, _) => Err(invalid(format!(
            "give either a {what} `token` or `client_cert` and `client_key`, not both"
        ))),
        _ => Err(invalid(format!(
            "{what}s `client_cert` and `client_key` go together"
        ))),
    }
}

/// The field manager openporch applies as.
pub const FIELD_MANAGER: &str = "openporch";

/// Calls one cluster's API.
#[derive(Clone)]
pub struct KubeClient {
    http: reqwest::Client,
    server: String,
    token: Option<String>,
}

impl fmt::Debug for KubeClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KubeClient")
            .field("server", &self.server)
            .finish_non_exhaustive()
    }
}

/// A response from the API server.
#[derive(Debug, Clone, PartialEq)]
pub struct KubeResponse {
    pub status: u16,
    pub body: Value,
}

impl KubeClient {
    /// A client for `access`. Refuses a server that is not `https://`, so
    /// credentials never travel in the clear.
    pub fn new(access: &ClusterAccess) -> Result<Self, DriverError> {
        check_server(&access.server)?;
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut builder = reqwest::Client::builder()
            .timeout(CALL_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            // Cluster traffic goes straight to the API server.
            .no_proxy();
        if let Some(ca) = &access.ca_data {
            let pem = pem(ca, "the cluster CA `ca_data`")?;
            let certs = reqwest::Certificate::from_pem_bundle(&pem).map_err(|e| {
                invalid(format!(
                    "the cluster CA `ca_data` is not usable: {}",
                    without_url(&e)
                ))
            })?;
            if certs.is_empty() {
                return Err(invalid("the cluster CA `ca_data` holds no certificate"));
            }
            builder = builder.tls_certs_only(certs);
        }
        let token = match &access.auth {
            ClusterAuth::Token(t) => {
                if t.contains(['\r', '\n']) || t.trim().is_empty() {
                    return Err(invalid("the cluster token is empty or spans lines"));
                }
                Some(t.trim().to_owned())
            }
            ClusterAuth::ClientCert { cert, key } => {
                let mut both = pem(key, "the client key `client_key`")?;
                both.push(b'\n');
                both.extend(pem(cert, "the client certificate `client_cert`")?);
                let identity = reqwest::Identity::from_pem(&both).map_err(|e| {
                    // The error names the problem, never the key.
                    invalid(format!(
                        "the client certificate and key are not usable: {}",
                        without_url(&e)
                    ))
                })?;
                builder = builder.identity(identity);
                None
            }
        };
        let http = builder.build().map_err(|e| {
            invalid(format!(
                "the cluster CA `ca_data` or the client certificate is not usable: {}",
                without_url(&e)
            ))
        })?;
        Ok(Self {
            http,
            server: access.server.trim_end_matches('/').to_owned(),
            token,
        })
    }

    /// A message from the cluster, with the token removed in case the server
    /// or a proxy in front of it echoes the request's credentials.
    pub(crate) fn status_message(&self, body: &Value) -> String {
        let message = message(body);
        match &self.token {
            Some(t) if !t.is_empty() => message.replace(t.as_str(), "[REDACTED]"),
            _ => message,
        }
    }

    /// The API server URL.
    pub fn server(&self) -> &str {
        &self.server
    }

    /// `GET path`, such as `/api`.
    pub async fn get(&self, path: &str) -> Result<KubeResponse, DriverError> {
        self.send(self.http.get(format!("{}{path}", self.server)), path)
            .await
    }

    /// `POST path` with a JSON body as field manager `openporch`, such as
    /// creating a namespace. Unlike an apply, it never changes an object
    /// that exists: that is a `409`.
    pub async fn create(&self, path: &str, body: &Value) -> Result<KubeResponse, DriverError> {
        let req = self
            .http
            .post(format!(
                "{}{path}?fieldManager={FIELD_MANAGER}",
                self.server
            ))
            .header("content-type", "application/json")
            .body(body.to_string());
        self.send(req, path).await
    }

    /// Server-side applies `object` at `path` as field manager `openporch`,
    /// without forcing conflicts.
    pub async fn apply(&self, path: &str, object: &Value) -> Result<KubeResponse, DriverError> {
        self.apply_as(path, object, FIELD_MANAGER, false).await
    }

    /// Server-side applies `object` at `path` as `manager`.
    pub(crate) async fn apply_as(
        &self,
        path: &str,
        object: &Value,
        manager: &str,
        force: bool,
    ) -> Result<KubeResponse, DriverError> {
        let req = self
            .http
            .patch(format!(
                "{}{path}?fieldManager={manager}&force={force}",
                self.server
            ))
            .header("content-type", "application/apply-patch+yaml")
            // JSON is YAML.
            .body(object.to_string());
        self.send(req, path).await
    }

    /// Makes the fields `openporch` set by creating `object` (at `path`)
    /// fields it applied, so later applies own them; a create records its
    /// fields as an update. Only while `object` is unchanged. `None` when
    /// there is nothing to change.
    pub async fn adopt_created_fields(
        &self,
        path: &str,
        object: &Value,
    ) -> Result<Option<KubeResponse>, DriverError> {
        let Some(fields) = object["metadata"]["managedFields"].as_array() else {
            return Ok(None);
        };
        let ours = |m: &Value| m["manager"] == FIELD_MANAGER && m["subresource"].is_null();
        let applied = fields.iter().any(|m| ours(m) && m["operation"] == "Apply");
        let updated = fields.iter().any(|m| ours(m) && m["operation"] == "Update");
        if applied || !updated {
            return Ok(None);
        }
        let fields: Vec<Value> = fields
            .iter()
            .map(|m| {
                let mut m = m.clone();
                if ours(&m) && m["operation"] == "Update" {
                    m["operation"] = "Apply".into();
                }
                m
            })
            .collect();
        let patch = serde_json::json!([
            {"op": "test", "path": "/metadata/resourceVersion",
                "value": object["metadata"]["resourceVersion"]},
            {"op": "replace", "path": "/metadata/managedFields", "value": fields},
        ]);
        let req = self
            .http
            .patch(format!(
                "{}{path}?fieldManager={FIELD_MANAGER}",
                self.server
            ))
            .header("content-type", "application/json-patch+json")
            .body(patch.to_string());
        self.send(req, path).await.map(Some)
    }

    /// `DELETE path`, only if the object still has `uid` when one is given,
    /// with its dependents deleted in the background.
    pub async fn delete(&self, path: &str, uid: Option<&str>) -> Result<KubeResponse, DriverError> {
        let mut options = serde_json::json!({
            "apiVersion": "v1", "kind": "DeleteOptions", "propagationPolicy": "Background",
        });
        if let Some(uid) = uid {
            options["preconditions"] = serde_json::json!({"uid": uid});
        }
        let req = self
            .http
            .delete(format!("{}{path}", self.server))
            .header("content-type", "application/json")
            .body(options.to_string());
        self.send(req, path).await
    }

    /// `DELETE path`, only if the object still has `uid` and has not changed
    /// since `resource_version`.
    pub async fn delete_if(
        &self,
        path: &str,
        uid: &str,
        resource_version: &str,
    ) -> Result<KubeResponse, DriverError> {
        let options = serde_json::json!({
            "apiVersion": "v1", "kind": "DeleteOptions", "propagationPolicy": "Background",
            "preconditions": {"uid": uid, "resourceVersion": resource_version},
        });
        let req = self
            .http
            .delete(format!("{}{path}", self.server))
            .header("content-type", "application/json")
            .body(options.to_string());
        self.send(req, path).await
    }

    /// Sends `req` with the credentials and reads a JSON body.
    pub(crate) async fn send(
        &self,
        mut req: reqwest::RequestBuilder,
        path: &str,
    ) -> Result<KubeResponse, DriverError> {
        if let Some(t) = &self.token {
            req = req.bearer_auth(t);
        }
        let mut res = req
            .header("accept", "application/json")
            .send()
            .await
            .map_err(|e| DriverError::Transient {
                message: format!(
                    "the cluster at {} could not be reached for {path}: {}",
                    self.server,
                    without_url(&e)
                ),
                retry_after: None,
            })?;
        let status = res.status().as_u16();
        let mut bytes = Vec::new();
        while let Some(chunk) = res.chunk().await.map_err(|e| DriverError::Transient {
            message: format!(
                "reading the cluster's answer to {path} failed: {}",
                without_url(&e)
            ),
            retry_after: None,
        })? {
            if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(invalid(format!(
                    "the cluster answered {path} with more than {MAX_RESPONSE_BYTES} bytes"
                )));
            }
            bytes.extend_from_slice(&chunk);
        }
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        Ok(KubeResponse { status, body })
    }

    /// Checks that the cluster accepts the credentials: discovery at `/api`
    /// needs an authenticated user.
    pub async fn check(&self) -> Result<(), DriverError> {
        let res = self.get("/api").await?;
        match res.status {
            200..=299 => Ok(()),
            401 => Err(invalid(format!(
                "the cluster at {} refused the credentials (HTTP 401)",
                self.server
            ))),
            403 => Err(invalid(format!(
                "the cluster at {} accepted the credentials but refused API discovery (HTTP 403): {}",
                self.server,
                self.status_message(&res.body)
            ))),
            429 | 500..=599 => Err(DriverError::Transient {
                message: format!(
                    "the cluster at {} answered HTTP {}: {}",
                    self.server,
                    res.status,
                    self.status_message(&res.body)
                ),
                retry_after: None,
            }),
            s => Err(invalid(format!(
                "the cluster at {} answered HTTP {s} to API discovery",
                self.server
            ))),
        }
    }
}

/// A Kubernetes `Status` message, if the body is one.
pub(crate) fn message(body: &Value) -> String {
    body.get("message")
        .and_then(Value::as_str)
        .unwrap_or("no message")
        .to_owned()
}

/// A request error without its URL, which reqwest includes; the URL holds no
/// secret here, but the error chain reads better without repeating it.
fn without_url(e: &reqwest::Error) -> String {
    let mut msg = e.to_string();
    if let Some(url) = e.url() {
        msg = msg.replace(&format!(" ({url})"), "");
    }
    let mut source = std::error::Error::source(e);
    while let Some(s) = source {
        msg.push_str(": ");
        msg.push_str(&s.to_string());
        source = s.source();
    }
    msg
}

/// Refuses a cluster server that is not an `https://` URL naming a host and
/// no user.
pub(crate) fn check_server(server: &str) -> Result<(), DriverError> {
    let url = reqwest::Url::parse(server)
        .map_err(|e| invalid(format!("the cluster server `{}` is not a URL: {e}", server)))?;
    if url.scheme() != "https" {
        return Err(invalid(format!(
            "the cluster server `{}` must be an https:// URL",
            server
        )));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(invalid(format!(
            "the cluster server `{server}` must have no query or fragment: openporch appends \
             API paths to it"
        )));
    }
    if url.host_str().is_none() || !url.username().is_empty() || url.password().is_some() {
        return Err(invalid(format!(
            "the cluster server `{}` must name a host and no user",
            server
        )));
    }
    Ok(())
}
