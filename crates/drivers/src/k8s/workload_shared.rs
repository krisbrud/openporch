//! Objects from the manifests a workload's resources return, such as a
//! ServiceAccount, applied beside the workload's own objects.
//!
//! Every workload that uses a resource applies the resource's objects, so
//! one object can serve several workloads. Each workload marks the object
//! with an annotation of its own, written with a field manager of its own,
//! and takes the mark away again when it stops using the object. The object
//! is deleted only once no mark is left, and only if it has not changed
//! since that was seen: a workload that marks it meanwhile keeps it.

use std::time::Duration;

use openporch_k8s::{APP_LABEL, ENV_LABEL, MANAGED_BY, Rendered};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{Inputs, Inventory, KubernetesWorkload, answer, answer_about, invalid, write_cookie};
use crate::k8s::client::KubeClient;
use crate::{DriverError, DriverRequest};

/// The annotation naming the resource an object came from: the GUResID of
/// the resource whose manifest it is.
const SOURCE: &str = "openporch.dev/source";

/// The prefix of the annotations marking the workloads that use an object.
const CONSUMER: &str = "consumers.openporch.dev/";

/// How often a change that raced another is tried.
const TRIES: usize = 5;

/// An object from a resource's manifest that the workload uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Shared {
    pub api_version: String,
    pub kind: String,
    pub name: String,
    /// Whether it is in the workload's namespace rather than at cluster
    /// scope.
    pub namespaced: bool,
    /// Its UID; empty while a request to create it may have landed.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub uid: String,
    /// The GUResID of the resource whose manifest it is.
    pub source: String,
}

impl Shared {
    pub fn same(&self, other: &Shared) -> bool {
        self.kind == other.kind && self.name == other.name && self.namespaced == other.namespaced
    }

    /// How a plan and the log name it.
    pub fn label(&self, namespace: &str) -> String {
        if self.namespaced {
            format!("{namespace}/{}/{}", self.kind, self.name)
        } else {
            format!("{}/{}", self.kind, self.name)
        }
    }
}

/// An object a resource returned for the workload, ready to apply.
pub(super) struct Wanted {
    pub object: Value,
    pub entry: Shared,
}

/// The objects the workload's resources returned, checked and marked with
/// openporch's labels and the resource they came from. Objects are refused
/// when they would collide with the workload's own or each other, name a
/// namespace, or are cluster-scoped without the definition permitting the
/// kind in `cluster_kinds`.
pub(super) fn wanted(
    req: &DriverRequest,
    inputs: &Inputs,
    rendered: &Rendered,
) -> Result<Vec<Wanted>, DriverError> {
    let mut out: Vec<Wanted> = Vec::new();
    for (n, m) in req.manifests.iter().enumerate() {
        let namespaced = match m.location.as_str() {
            "namespace" => true,
            "cluster" => false,
            _ => continue,
        };
        let what = format!("manifest {} of resource `{}`", n + 1, m.source);
        let mut object = m.data.clone();
        let text = |o: &Value, f: &str| {
            o.get(f)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let (Some(api_version), Some(kind)) = (text(&object, "apiVersion"), text(&object, "kind"))
        else {
            return Err(invalid(format!(
                "{what} needs an `apiVersion` and a `kind`"
            )));
        };
        for field in ["labels", "annotations"] {
            let v = &object["metadata"][field];
            if !(v.is_null() || v.is_object()) {
                return Err(invalid(format!(
                    "{what} ({kind}): `metadata.{field}` must be a map"
                )));
            }
        }
        let name = object["metadata"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if !object_name(&name) {
            return Err(invalid(format!(
                "{what} ({kind}) needs a `metadata.name` of up to 253 characters without `/`, \
                 `%`, `?`, `#` or spaces"
            )));
        }
        match kind.as_str() {
            "Namespace" => {
                return Err(invalid(format!(
                    "{what} is a Namespace; the workload's namespace comes from its definition's \
                     `namespace`, and openporch makes no other"
                )));
            }
            "Secret" => {
                return Err(invalid(format!(
                    "{what} is a Secret; return secrets as secret outputs instead"
                )));
            }
            _ => {}
        }
        let given_namespace = object["metadata"]["namespace"].as_str().map(str::to_owned);
        if namespaced {
            if given_namespace
                .as_deref()
                .is_some_and(|ns| ns != inputs.namespace)
            {
                return Err(invalid(format!(
                    "{what} ({kind} `{name}`) names namespace `{}`; objects from resources go \
                     into the workload's namespace `{}`",
                    given_namespace.unwrap_or_default(),
                    inputs.namespace
                )));
            }
            object["metadata"]["namespace"] = inputs.namespace.clone().into();
        } else {
            if given_namespace.is_some() {
                return Err(invalid(format!(
                    "{what} ({kind} `{name}`) is for cluster scope but names a namespace"
                )));
            }
            let permitted = inputs
                .cluster_kinds
                .iter()
                .any(|k| *k == kind || *k == format!("{api_version}/{kind}"));
            if !permitted {
                return Err(invalid(format!(
                    "{what} is a cluster-scoped {kind} `{name}`; the workload definition's \
                     `cluster_kinds` does not permit `{api_version}/{kind}`, so it is not applied"
                )));
            }
        }
        let entry = Shared {
            api_version: api_version.clone(),
            kind: kind.clone(),
            name: name.clone(),
            namespaced,
            uid: String::new(),
            source: m.source.clone(),
        };
        let renders = namespaced
            && rendered.objects.iter().any(|r| {
                r["kind"].as_str() == Some(kind.as_str())
                    && r["metadata"]["name"].as_str() == Some(name.as_str())
            });
        if renders {
            return Err(invalid(format!(
                "{what} is {kind} `{name}`, which the workload itself renders; rename one of them"
            )));
        }
        if out.iter().any(|w| w.entry.same(&entry)) {
            return Err(invalid(format!(
                "{what} is {kind} `{name}`, which another manifest of the workload's resources \
                 also returns"
            )));
        }
        // Only what describes the object is applied: the server keeps the
        // rest, and a stale version would make the apply fail.
        if let Some(meta) = object["metadata"].as_object_mut() {
            for field in [
                "uid",
                "resourceVersion",
                "managedFields",
                "creationTimestamp",
                "generation",
                "deletionTimestamp",
                "selfLink",
            ] {
                meta.remove(field);
            }
            if let Some(annotations) = meta.get_mut("annotations").and_then(Value::as_object_mut) {
                annotations.retain(|k, _| !k.starts_with(CONSUMER));
            }
        }
        if let Some(o) = object.as_object_mut() {
            o.remove("status");
        }
        object["metadata"]["labels"][MANAGED_BY] = "openporch".into();
        object["metadata"]["labels"][APP_LABEL] = req.context.app.clone().into();
        object["metadata"]["labels"][ENV_LABEL] = req.context.env.clone().into();
        object["metadata"]["annotations"][SOURCE] = m.source.clone().into();
        out.push(Wanted { object, entry });
    }
    Ok(out)
}

/// A name that is safe in a request path.
fn object_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && name != "."
        && name != ".."
        && !name.contains(|c: char| matches!(c, '/' | '%' | '?' | '#') || c.is_whitespace())
}

/// The annotation key and field manager with which the workload of `req`
/// marks the objects it uses.
fn consumer(req: &DriverRequest) -> (String, String) {
    let digest = Sha256::digest(req.guresid.as_str().as_bytes());
    let h: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
    (format!("{CONSUMER}{h}"), format!("openporch-consumer-{h}"))
}

/// The workloads marking `object` as used.
fn consumers(object: &Value) -> usize {
    object["metadata"]["annotations"]
        .as_object()
        .map_or(0, |a| a.keys().filter(|k| k.starts_with(CONSUMER)).count())
}

impl KubernetesWorkload {
    /// Applies `wanted` and marks it used by the workload, creating it when
    /// missing. An object of the same name is taken only when it is the one
    /// the inventory records, or carries the same resource's mark. Records
    /// the object in `inventory` before marking it, so that a failure's
    /// cookie lets a retry or removal find it.
    pub(super) async fn apply_shared(
        &self,
        client: &KubeClient,
        req: &DriverRequest,
        namespace: &str,
        wanted: &Wanted,
        inventory: &mut Inventory,
    ) -> Result<(), DriverError> {
        let w = &wanted.entry;
        let kind = self.kinds.resolve(client, &w.api_version, &w.kind).await?;
        if kind.namespaced != w.namespaced {
            return Err(invalid(format!(
                "resource `{}` returned {} `{}` for {}, but the cluster keeps {}s {}",
                w.source,
                w.kind,
                w.name,
                if w.namespaced {
                    "the namespace"
                } else {
                    "cluster scope"
                },
                w.kind,
                if kind.namespaced {
                    "in namespaces: use `location: namespace`"
                } else {
                    "at cluster scope: use `location: cluster`"
                }
            )));
        }
        let ns = if w.namespaced { namespace } else { "" };
        let path = kind.object(ns, &w.name);
        let label = w.label(namespace);
        let (key, manager) = consumer(req);
        for _ in 0..TRIES {
            let live = client.get(&path).await?;
            let current = match live.status {
                404 => {
                    // Recorded before the request, so the object is found
                    // again if the answer is lost.
                    record(
                        inventory,
                        Shared {
                            uid: String::new(),
                            ..w.clone()
                        },
                    );
                    if let Ok(cookie) = write_cookie(inventory) {
                        self.checkpoint(req, cookie);
                    }
                    let res = client.create(&kind.collection(ns), &wanted.object).await?;
                    match res.status {
                        200..=299 => {}
                        // Another workload created it meanwhile.
                        409 => continue,
                        _ => {
                            return Err(answer_about(
                                client,
                                &format!("creating {} `{}`", w.kind, w.name),
                                &res,
                                &w.kind,
                            ));
                        }
                    }
                    self.adopt_fields(client, &path, &res.body, &w.kind, &w.name)
                        .await?;
                    req.log
                        .line(&format!("created {label} from resource `{}`", w.source));
                    res.body
                }
                200 => {
                    // Any workload using the resource may have made it, so
                    // the resource's mark is what shows it is openporch's.
                    if !from_source(&live.body, &w.source) {
                        return Err(invalid(format!(
                            "{label} exists, but not as an object of resource `{}`; delete or \
                             rename it, or change the resource's manifest",
                            w.source
                        )));
                    }
                    if !live.body["metadata"]["deletionTimestamp"].is_null() {
                        return Err(DriverError::Transient {
                            message: format!(
                                "{label} is being deleted; deploy again once it is gone"
                            ),
                            retry_after: Some(Duration::from_secs(5)),
                        });
                    }
                    self.adopt_fields(client, &path, &live.body, &w.kind, &w.name)
                        .await?;
                    let res = client.apply(&path, &wanted.object).await?;
                    if !(200..300).contains(&res.status) {
                        return Err(answer_about(
                            client,
                            &format!("applying {label}"),
                            &res,
                            &w.kind,
                        ));
                    }
                    req.log
                        .line(&format!("applied {label} from resource `{}`", w.source));
                    res.body
                }
                _ => return Err(answer(client, &format!("reading {label}"), &live)),
            };
            let uid = current["metadata"]["uid"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            record(
                inventory,
                Shared {
                    uid: uid.clone(),
                    ..w.clone()
                },
            );
            if let Ok(cookie) = write_cookie(inventory) {
                self.checkpoint(req, cookie);
            }
            // The mark goes only onto this version of the object: one that
            // was deleted meanwhile is not created again by it.
            let mark = json!({
                "apiVersion": w.api_version,
                "kind": w.kind,
                "metadata": {
                    "name": w.name,
                    "uid": uid,
                    "resourceVersion": current["metadata"]["resourceVersion"],
                    "annotations": {key.as_str(): workload_label(req)},
                },
            });
            let res = client.apply_as(&path, &mark, &manager, false).await?;
            match res.status {
                200..=299 => return Ok(()),
                404 | 409 => continue,
                _ => {
                    return Err(answer(
                        client,
                        &format!("marking {label} as used by the workload"),
                        &res,
                    ));
                }
            }
        }
        Err(DriverError::Transient {
            message: format!("{label} kept changing while openporch applied it; deploy again"),
            retry_after: None,
        })
    }

    /// Takes the workload's mark off `shared`, and deletes the object when
    /// no other workload marks it. An object that is not the recorded one,
    /// or without a UID recorded, not of the recorded resource, stays.
    pub(super) async fn release_shared(
        &self,
        client: &KubeClient,
        req: &DriverRequest,
        namespace: &str,
        shared: &Shared,
    ) -> Result<(), DriverError> {
        let kind = self
            .kinds
            .resolve(client, &shared.api_version, &shared.kind)
            .await?;
        let ns = if shared.namespaced { namespace } else { "" };
        let path = kind.object(ns, &shared.name);
        let label = shared.label(namespace);
        let (key, manager) = consumer(req);
        for _ in 0..TRIES {
            let live = client.get(&path).await?;
            let mut current = match live.status {
                404 => return Ok(()),
                200 => live.body,
                _ => return Err(answer(client, &format!("reading {label}"), &live)),
            };
            let uid = current["metadata"]["uid"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let ours = if shared.uid.is_empty() {
                from_source(&current, &shared.source)
            } else {
                shared.uid == uid
            };
            if !ours {
                return Ok(());
            }
            if !current["metadata"]["annotations"][key.as_str()].is_null() {
                let unmark = json!({
                    "apiVersion": shared.api_version,
                    "kind": shared.kind,
                    "metadata": {
                        "name": shared.name,
                        "uid": uid,
                        "resourceVersion": current["metadata"]["resourceVersion"],
                    },
                });
                let res = client.apply_as(&path, &unmark, &manager, false).await?;
                match res.status {
                    200..=299 => current = res.body,
                    404 => return Ok(()),
                    409 => continue,
                    _ => {
                        return Err(answer(
                            client,
                            &format!("unmarking {label} as used by the workload"),
                            &res,
                        ));
                    }
                }
            }
            let others = consumers(&current);
            if others > 0 {
                req.log.line(&format!(
                    "kept {label}: {others} other workload{} still use{} it",
                    if others == 1 { "" } else { "s" },
                    if others == 1 { "s" } else { "" },
                ));
                return Ok(());
            }
            // Only this version: a workload marking it meanwhile keeps it.
            let res = client
                .delete_if(
                    &path,
                    &uid,
                    current["metadata"]["resourceVersion"]
                        .as_str()
                        .unwrap_or_default(),
                )
                .await?;
            match res.status {
                200..=299 => {
                    req.log
                        .line(&format!("deleted {label}, which no workload uses now"));
                    return Ok(());
                }
                404 => return Ok(()),
                409 => continue,
                _ => return Err(answer(client, &format!("deleting {label}"), &res)),
            }
        }
        Err(DriverError::Transient {
            message: format!("{label} kept changing while openporch released it; deploy again"),
            retry_after: None,
        })
    }
}

/// Whether `object` carries openporch's label and the mark of resource
/// `source`.
fn from_source(object: &Value, source: &str) -> bool {
    !source.is_empty()
        && object["metadata"]["labels"][MANAGED_BY] == "openporch"
        && object["metadata"]["annotations"][SOURCE] == source
}

/// What the mark's value says: the workload, for a person reading it.
fn workload_label(req: &DriverRequest) -> String {
    let id = req
        .resource
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    format!("{}/{}/{id}", req.context.app, req.context.env)
}

/// Records `entry`, replacing an earlier record of the same object.
fn record(inventory: &mut Inventory, entry: Shared) {
    inventory.shared.retain(|s| !s.same(&entry));
    inventory.shared.push(entry);
}
