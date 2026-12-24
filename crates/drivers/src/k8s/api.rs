//! Where Kubernetes objects live in the API: paths by `apiVersion` and `kind`.

use std::collections::HashMap;

use serde_json::Value;
use tokio::sync::Mutex;

use super::client::KubeClient;
use super::invalid;
use crate::DriverError;

/// A kind's resource name and whether its objects live in a namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Kind {
    pub api_version: String,
    pub plural: String,
    pub namespaced: bool,
}

impl Kind {
    /// The collection's path, in `namespace` for a namespaced kind.
    pub fn collection(&self, namespace: &str) -> String {
        let base = if self.api_version.contains('/') {
            format!("/apis/{}", self.api_version)
        } else {
            format!("/api/{}", self.api_version)
        };
        if self.namespaced {
            format!("{base}/namespaces/{namespace}/{}", self.plural)
        } else {
            format!("{base}/{}", self.plural)
        }
    }

    /// One object's path.
    pub fn object(&self, namespace: &str, name: &str) -> String {
        format!("{}/{name}", self.collection(namespace))
    }
}

/// The kinds openporch renders, which need no discovery.
fn builtin(api_version: &str, kind: &str) -> Option<(&'static str, bool)> {
    Some(match (api_version, kind) {
        ("v1", "Secret") => ("secrets", true),
        ("v1", "ConfigMap") => ("configmaps", true),
        ("v1", "Service") => ("services", true),
        ("v1", "ServiceAccount") => ("serviceaccounts", true),
        ("v1", "Pod") => ("pods", true),
        ("v1", "Namespace") => ("namespaces", false),
        ("v1", "PersistentVolumeClaim") => ("persistentvolumeclaims", true),
        ("apps/v1", "Deployment") => ("deployments", true),
        ("apps/v1", "ReplicaSet") => ("replicasets", true),
        ("batch/v1", "CronJob") => ("cronjobs", true),
        ("batch/v1", "Job") => ("jobs", true),
        _ => return None,
    })
}

/// Resolves kinds, asking the cluster's discovery for kinds it does not know.
#[derive(Debug, Default)]
pub(crate) struct Kinds {
    found: Mutex<HashMap<(String, String), Kind>>,
}

impl Kinds {
    /// Where objects of `kind` in `api_version` live.
    pub async fn resolve(
        &self,
        client: &KubeClient,
        api_version: &str,
        kind: &str,
    ) -> Result<Kind, DriverError> {
        if let Some((plural, namespaced)) = builtin(api_version, kind) {
            return Ok(Kind {
                api_version: api_version.to_owned(),
                plural: plural.to_owned(),
                namespaced,
            });
        }
        let key = (api_version.to_owned(), kind.to_owned());
        if let Some(k) = self.found.lock().await.get(&key) {
            return Ok(k.clone());
        }
        if !valid_api_version(api_version) {
            return Err(invalid(format!(
                "`{api_version}` is not a Kubernetes apiVersion"
            )));
        }
        let path = if api_version.contains('/') {
            format!("/apis/{api_version}")
        } else {
            format!("/api/{api_version}")
        };
        let res = client.get(&path).await?;
        if res.status == 404 {
            return Err(invalid(format!(
                "the cluster does not serve `{api_version}`, so it cannot hold a `{kind}`"
            )));
        }
        if !(200..300).contains(&res.status) {
            return Err(DriverError::Transient {
                message: format!(
                    "discovering `{api_version}` failed with HTTP {}: {}",
                    res.status,
                    client.status_message(&res.body)
                ),
                retry_after: None,
            });
        }
        let found = res
            .body
            .get("resources")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|r| {
                r.get("kind").and_then(Value::as_str) == Some(kind)
                    && r.get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|n| !n.contains('/'))
            })
            .ok_or_else(|| {
                invalid(format!(
                    "the cluster serves `{api_version}` but has no kind `{kind}` in it"
                ))
            })?;
        let k = Kind {
            api_version: api_version.to_owned(),
            plural: found["name"].as_str().unwrap_or_default().to_owned(),
            namespaced: found
                .get("namespaced")
                .and_then(Value::as_bool)
                .unwrap_or(true),
        };
        self.found.lock().await.insert(key, k.clone());
        Ok(k)
    }
}

/// `v1`, or `<group>/<version>` with a DNS group.
fn valid_api_version(s: &str) -> bool {
    let ok = |p: &str| {
        !p.is_empty()
            && p.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.')
    };
    match s.split_once('/') {
        Some((group, version)) => ok(group) && ok(version) && !version.contains('.'),
        None => ok(s) && !s.contains('.'),
    }
}

/// Every namespaced kind the cluster serves that objects can be listed and
/// deleted in (a kind that can be deleted but not listed is an `Err`), at each group's preferred version. Events are left out: they
/// only describe other objects. `Err` names a group whose discovery failed,
/// so the caller cannot know the namespace is empty.
pub(crate) async fn namespaced_kinds(client: &KubeClient) -> Result<Vec<Kind>, String> {
    let mut versions = vec!["v1".to_owned()];
    let res = client
        .get("/apis")
        .await
        .map_err(|e| format!("API groups: {e}"))?;
    if !(200..300).contains(&res.status) {
        return Err(format!("API groups: HTTP {}", res.status));
    }
    for group in res.body["groups"].as_array().into_iter().flatten() {
        match group["preferredVersion"]["groupVersion"].as_str() {
            Some(v) => versions.push(v.to_owned()),
            None => {
                return Err(format!(
                    "API group `{}` names no preferred version",
                    group["name"].as_str().unwrap_or_default()
                ));
            }
        }
    }
    let mut kinds = Vec::new();
    for version in versions {
        let path = if version.contains('/') {
            format!("/apis/{version}")
        } else {
            format!("/api/{version}")
        };
        let res = client
            .get(&path)
            .await
            .map_err(|e| format!("`{version}`: {e}"))?;
        if !(200..300).contains(&res.status) {
            return Err(format!("`{version}`: HTTP {}", res.status));
        }
        kinds.extend(listable(&version, &res.body)?);
    }
    Ok(kinds)
}

/// The namespaced kinds in one version's discovery document that can be
/// deleted, all of which must be listable: `Err` names one that cannot be
/// listed, as what it holds cannot be seen.
pub(crate) fn listable(version: &str, discovery: &Value) -> Result<Vec<Kind>, String> {
    let group = version.split_once('/').map_or("", |(g, _)| g);
    let mut kinds = Vec::new();
    for r in discovery["resources"].as_array().into_iter().flatten() {
        let Some(name) = r["name"].as_str() else {
            continue;
        };
        if r["namespaced"].as_bool() != Some(true) || name.contains('/') {
            continue;
        }
        let verbs: Vec<&str> = r["verbs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if !verbs.contains(&"delete") {
            continue;
        }
        if !verbs.contains(&"list") {
            return Err(format!(
                "`{name}` in `{version}` can be deleted but not listed"
            ));
        }
        if name == "events" && (group.is_empty() || group == "events.k8s.io") {
            continue;
        }
        kinds.push(Kind {
            api_version: version.to_owned(),
            plural: name.to_owned(),
            namespaced: true,
        });
    }
    Ok(kinds)
}
