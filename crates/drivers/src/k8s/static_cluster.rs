//! `openporch/k8s-cluster-static`: a cluster whose API server, CA and
//! credentials the definition gives.

use serde_json::{Map, Value, json};

use super::client::{ClusterAccess, KubeClient, auth};
use super::{check_type, cluster_outputs_schema, invalid, opt_str, outputs};
use crate::{
    Capabilities, DeleteOutcome, Driver, DriverError, DriverFuture, DriverInfo, DriverOutputs,
    DriverRequest, Observation, Plan, PutOutcome, Targets,
};

const ID: &str = "openporch/k8s-cluster-static";

/// Outputs the definition's `server`, `ca_data` and optional `name`, and its
/// secret `token` or `client_cert` and `client_key`, once the cluster accepts
/// them.
#[derive(Debug, Clone)]
pub struct StaticCluster {
    info: DriverInfo,
}

impl Default for StaticCluster {
    fn default() -> Self {
        Self::new()
    }
}

impl StaticCluster {
    pub fn new() -> Self {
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
                                "server": {"type": "string"},
                                "ca_data": {"type": "string"}
                            },
                            "required": ["server"]
                        },
                        "secrets": {
                            "type": "object",
                            "properties": {
                                "token": {"type": "string"},
                                "client_cert": {"type": "string"},
                                "client_key": {"type": "string"}
                            }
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
        }
    }

    /// The cluster the request describes, checked without calling it.
    fn access(req: &DriverRequest) -> Result<(ClusterAccess, String), DriverError> {
        check_type(ID, &req.resource_type)?;
        let (access, name) = parse(&req.values, req.secrets.expose())?;
        // Fails early on an unusable CA or certificate.
        KubeClient::new(&access)?;
        Ok((access, name))
    }

    async fn observe(req: &DriverRequest) -> Result<DriverOutputs, DriverError> {
        let (access, name) = Self::access(req)?;
        KubeClient::new(&access)?.check().await?;
        Ok(outputs(&access, &name, [], Vec::new()))
    }
}

/// Reads the definition's inputs. The name defaults to the server's host.
fn parse(
    values: &Map<String, Value>,
    secrets: &Map<String, Value>,
) -> Result<(ClusterAccess, String), DriverError> {
    for key in values.keys() {
        if !matches!(key.as_str(), "name" | "server" | "ca_data") {
            return Err(invalid(format!(
                "unknown `{ID}` input `{key}`; the inputs are `name`, `server` and `ca_data`"
            )));
        }
    }
    for key in secrets.keys() {
        if !matches!(key.as_str(), "token" | "client_cert" | "client_key") {
            return Err(invalid(format!(
                "unknown `{ID}` secret input `{key}`; the secret inputs are `token`, \
                 `client_cert` and `client_key`"
            )));
        }
    }
    let server = opt_str(values, "server", "input")?
        .ok_or_else(|| invalid(format!("`{ID}` needs the input `server`")))?;
    let ca_data = opt_str(values, "ca_data", "input")?.map(str::to_owned);
    let auth = auth(secrets, "secret input")?;
    let name = match opt_str(values, "name", "input")? {
        Some(n) => n.to_owned(),
        None => reqwest::Url::parse(server)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned))
            .ok_or_else(|| invalid(format!("the cluster server `{server}` is not a URL")))?,
    };
    Ok((
        ClusterAccess {
            server: server.to_owned(),
            ca_data,
            auth,
        },
        name,
    ))
}

/// Checks a definition's inputs without calling the cluster. Secret inputs are
/// references here, so only their names are checked; placeholders are checked
/// when the definition runs.
pub(crate) fn check_definition(
    values: &Map<String, Value>,
    secrets: &Map<String, Value>,
) -> Result<(), String> {
    let placeholder = |v: &Value| v.as_str().is_some_and(|s| s.contains("${"));
    let mut values = values.clone();
    values.retain(|_, v| !placeholder(v));
    if !values.contains_key("server") {
        values.insert("server".into(), "https://placeholder.invalid".into());
    }
    let stand_ins = secrets
        .keys()
        .map(|k| (k.clone(), Value::from("stand-in")))
        .collect();
    let (access, _) = parse(&values, &stand_ins).map_err(|e| e.to_string())?;
    if access.server != "https://placeholder.invalid" {
        let url = reqwest::Url::parse(&access.server)
            .map_err(|e| format!("the cluster server `{}` is not a URL: {e}", access.server))?;
        if url.scheme() != "https" {
            return Err(format!(
                "the cluster server `{}` must be an https:// URL",
                access.server
            ));
        }
    }
    if let Some(ca) = &access.ca_data {
        super::pem(ca, "the cluster CA `ca_data`").map_err(|e| e.to_string())?;
    }
    Ok(())
}

impl Driver for StaticCluster {
    fn info(&self) -> &DriverInfo {
        &self.info
    }

    fn plan<'a>(&'a self, req: &'a DriverRequest) -> DriverFuture<'a, Plan> {
        Box::pin(async move {
            Self::access(req)?;
            Ok(Plan::NoEffects)
        })
    }

    fn plan_delete<'a>(&'a self, _req: &'a DriverRequest) -> DriverFuture<'a, Plan> {
        Box::pin(async { Ok(Plan::NoEffects) })
    }

    fn put<'a>(&'a self, req: &'a DriverRequest) -> DriverFuture<'a, PutOutcome> {
        Box::pin(async move {
            Ok(PutOutcome::Ready {
                outputs: Self::observe(req).await?,
                cookie: None,
            })
        })
    }

    fn get<'a>(&'a self, req: &'a DriverRequest) -> DriverFuture<'a, Observation> {
        Box::pin(async move { super::observation(Self::observe(req).await) })
    }

    /// The cluster is not openporch's: deleting the resource leaves it alone.
    fn delete<'a>(&'a self, _req: &'a DriverRequest) -> DriverFuture<'a, DeleteOutcome> {
        Box::pin(async { Ok(DeleteOutcome::Deleted) })
    }
}
