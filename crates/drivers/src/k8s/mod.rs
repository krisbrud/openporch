//! Kubernetes cluster access and the built-in cluster drivers.
//!
//! A `k8s-cluster` resource tells consumers, such as the Kubernetes workload
//! driver, how to reach a cluster: its API server, the CA that signs the
//! server's certificate and the credentials to present. Two built-in drivers
//! provide it:
//!
//! - `openporch/k8s-cluster-static` takes the server, CA and a token or client
//!   certificate from the definition, and checks that the cluster accepts them.
//! - `openporch/k8s-cluster-eks` describes an EKS cluster with the definition's
//!   cloud account and mints a token for it the way `aws-iam-authenticator`
//!   does, by presigning STS `GetCallerIdentity`.
//!
//! Neither creates or deletes a cluster: deleting the resource leaves the
//! cluster as it is. Tokens minted for EKS expire after about fifteen minutes,
//! so consumers use the outputs of the deployment that produced them, and a
//! later reader observes the resource again for a fresh token.

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Map, Value, json};

use crate::{DriverError, DriverOutputs, SecretMap};

mod api;
mod client;
mod eks;
mod static_cluster;
mod workload;

pub use client::{ClusterAccess, ClusterAuth, KubeClient};
pub(crate) use eks::check_definition as check_eks_definition;
pub use eks::{Eks, EksConfig, eks_token};
pub use static_cluster::StaticCluster;
pub(crate) use static_cluster::check_definition as check_static_definition;
pub(crate) use workload::check_definition as check_workload_definition;
pub use workload::{KubernetesWorkload, check_workload};

/// The resource type the cluster drivers provision.
const CLUSTER_TYPE: &str = "k8s-cluster";

/// How long one call to a cluster or to AWS may take, including connecting.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// The most read from one response.
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// The input and output schema shared by the cluster drivers' records.
fn cluster_outputs_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "values": {
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "server": {"type": "string"},
                    "ca_data": {"type": "string"},
                    "region": {"type": "string"},
                    "loadbalancer": {"type": "string"}
                },
                "required": ["name", "server"]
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
    })
}

/// Refuses a call for any resource type but `k8s-cluster`.
fn check_type(driver: &str, resource_type: &str) -> Result<(), DriverError> {
    if resource_type == CLUSTER_TYPE {
        return Ok(());
    }
    Err(DriverError::Invalid {
        code: None,
        message: format!(
            "driver `{driver}` provisions only `{CLUSTER_TYPE}` resources, not `{resource_type}`"
        ),
    })
}

/// An optional string input, refusing other types.
fn opt_str<'a>(
    values: &'a Map<String, Value>,
    key: &str,
    what: &str,
) -> Result<Option<&'a str>, DriverError> {
    match values.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(invalid(format!("{what} `{key}` must be a string"))),
    }
}

fn invalid(message: impl Into<String>) -> DriverError {
    DriverError::Invalid {
        code: None,
        message: message.into(),
    }
}

/// PEM data given either as PEM or, as kubeconfig files and EKS do, as base64
/// of the PEM. Returns the PEM bytes.
fn pem(input: &str, what: &str) -> Result<Vec<u8>, DriverError> {
    let trimmed = input.trim();
    if trimmed.starts_with("-----BEGIN") {
        return Ok(trimmed.as_bytes().to_vec());
    }
    let compact: String = trimmed.split_whitespace().collect();
    let decoded = STANDARD
        .decode(compact)
        .map_err(|_| invalid(format!("{what} is neither PEM nor base64-encoded PEM")))?;
    if !decoded.starts_with(b"-----BEGIN") {
        return Err(invalid(format!(
            "{what} is base64, but does not decode to PEM"
        )));
    }
    Ok(decoded)
}

/// The outputs of a cluster resource.
fn outputs(
    access: &ClusterAccess,
    name: &str,
    extra: impl IntoIterator<Item = (&'static str, String)>,
    external_ids: Vec<String>,
) -> DriverOutputs {
    let mut values = Map::new();
    values.insert("name".into(), name.into());
    values.insert("server".into(), access.server.clone().into());
    if let Some(ca) = &access.ca_data {
        values.insert("ca_data".into(), ca.clone().into());
    }
    for (k, v) in extra {
        values.insert(k.into(), v.into());
    }
    let mut secrets = Map::new();
    match &access.auth {
        ClusterAuth::Token(t) => {
            secrets.insert("token".into(), t.clone().into());
        }
        ClusterAuth::ClientCert { cert, key } => {
            secrets.insert("client_cert".into(), cert.clone().into());
            secrets.insert("client_key".into(), key.clone().into());
        }
    }
    DriverOutputs {
        values,
        secrets: SecretMap::new(secrets),
        manifests: Vec::new(),
        footprint: Box::new(crate::Footprint {
            external_ids,
            ..Default::default()
        }),
    }
}

/// What `get` reports: the outputs, a failure that retrying cannot fix, or a
/// temporary error the caller may retry.
fn observation(
    result: Result<DriverOutputs, DriverError>,
) -> Result<crate::Observation, DriverError> {
    match result {
        Ok(outputs) => Ok(crate::Observation::Ready {
            outputs,
            cookie: None,
        }),
        Err(e) if e.is_retryable() => Err(e),
        Err(error) => Ok(crate::Observation::Failed { error }),
    }
}

#[cfg(test)]
mod tests;
