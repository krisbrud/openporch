//! `openporch/kubernetes`: applies a container workload to a cluster.
//!
//! A call renders the workload with `openporch-k8s` (pure, no cluster
//! access), makes sure the namespace exists, server-side applies the objects
//! as field manager `openporch` without forcing conflicts, prunes the objects
//! an earlier version owned that the new one no longer has, and waits for
//! readiness. The cookie keeps the inventory: the namespace's UID and whether
//! openporch created it, and the UID of every object applied.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use openporch_k8s::{
    APP_LABEL, ENV_LABEL, Input, MANAGED_BY, PodPatch, Rendered, Shape, WORKLOAD_LABEL,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::api::{Kind, Kinds};
use super::client::{ClusterAccess, KubeClient, KubeResponse, auth};
use super::{invalid, opt_str};
use crate::{
    Action, Capabilities, Cookie, DeleteOutcome, Driver, DriverError, DriverFuture, DriverInfo,
    DriverOutputs, DriverRequest, Footprint, Observation, Plan, PutOutcome, Targets,
};

#[path = "workload_shared.rs"]
mod shared;
#[path = "workload_status.rs"]
mod status;

const ID: &str = openporch_core::catalog::KUBERNETES_DRIVER;

/// The cookie format this driver writes.
const COOKIE_VERSION: u32 = 1;

/// How often readiness is checked.
const POLL: Duration = Duration::from_secs(3);

/// The default for `deploy.timeout`.
const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(300);

/// What the cookie records.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Inventory {
    namespace: String,
    namespace_uid: String,
    /// Whether openporch created the namespace; an adopted one is kept.
    namespace_owned: bool,
    objects: Vec<Owned>,
    /// Unix seconds by which the workload must be ready.
    #[serde(default)]
    ready_by: u64,
    /// Whether readiness means more than having applied.
    #[serde(default)]
    wait: bool,
    /// The random key of the pod template's configuration hash.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    hash_key: String,
    /// What the workload left in another namespace when its namespace
    /// changed, removed once the new one is applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    moved_from: Option<Box<Inventory>>,
    /// The ready pods (UIDs and restart counts) seen at the last observation;
    /// the workload is ready once a later one sees the same.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    ready_pods: String,
    /// A namespace this workload asked to create, and the random ID the
    /// request annotated it with: when the answer was lost, the ID shows a
    /// retry that the namespace it finds is the one it created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    creating: Option<(String, String)>,
    /// The random ID of an apply in progress, set on every object it applies
    /// ([`APPLY_ID`]): when an answer was lost, an unrecorded object carrying
    /// it is one this apply made.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    applying: String,
    /// The API server the objects were applied to. Empty in a cookie
    /// written before it was recorded.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    server: String,
    /// Objects from resources' manifests that this workload uses, which it
    /// shares with every other workload using the same resource.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    shared: Vec<shared::Shared>,
}

impl Inventory {
    /// Refuses to act for an inventory recorded on another cluster: what it
    /// records is not there, and acting would lose track of it.
    fn on(&self, server: &str) -> Result<(), DriverError> {
        if self.server.is_empty() || self.server == server {
            return Ok(());
        }
        Err(invalid(format!(
            "this workload's objects are on the cluster at `{}`, but its definition now points \
             at `{server}`; openporch does not move a workload between clusters. Point the \
             definition back and remove the workload, then deploy it to the new cluster",
            self.server
        )))
    }
}

/// The annotation carrying [`Inventory::creating`]'s ID.
const CREATE_ID: &str = "openporch.dev/create-id";

/// The annotation carrying [`Inventory::applying`]'s ID.
const APPLY_ID: &str = "openporch.dev/apply-id";

impl Inventory {
    /// Records `object`, replacing an earlier record of the same object.
    fn record(&mut self, object: Owned) {
        self.objects
            .retain(|o| !(o.kind == object.kind && o.name == object.name));
        self.objects.push(object);
    }
}

/// An object openporch applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Owned {
    api_version: String,
    kind: String,
    name: String,
    uid: String,
}

/// Applies container workloads to the cluster and namespace its definition's
/// inputs name.
#[derive(Debug)]
pub struct KubernetesWorkload {
    info: DriverInfo,
    kinds: Kinds,
    /// The state of each `put` in flight, by GUResID, checkpointed before
    /// each change it makes. A call stopped at its deadline never returns
    /// its cookie, so `cancel` returns this one instead: what a retry needs
    /// to recognise what the call did, such as a namespace it asked to
    /// create.
    in_flight: std::sync::Mutex<std::collections::HashMap<String, Cookie>>,
}

impl Default for KubernetesWorkload {
    fn default() -> Self {
        Self::new()
    }
}

impl KubernetesWorkload {
    pub fn new() -> Self {
        Self {
            info: DriverInfo {
                id: ID.into(),
                protocol_version: "builtin".into(),
                cookie_version: COOKIE_VERSION,
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "values": {
                            "type": "object",
                            "properties": {
                                "cluster": {"type": "string"},
                                "server": {"type": "string"},
                                "ca_data": {"type": "string"},
                                "namespace": {"type": "string"},
                                "adopt_namespace": {"type": "boolean"},
                                "cluster_kinds": {"type": "array", "items": {"type": "string"}},
                                "timeout": {}
                            },
                            "required": ["server", "namespace"]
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
                output_schema: json!({"type": "object"}),
                capabilities: Capabilities {
                    targets: Targets {
                        resources: false,
                        workloads: true,
                        triggers: true,
                    },
                    observe: true,
                    recover: true,
                    preview: true,
                    cancel: true,
                },
            },
            kinds: Kinds::default(),
            in_flight: Default::default(),
        }
    }
}

/// The definition's inputs.
struct Inputs {
    access: ClusterAccess,
    cluster: Option<String>,
    namespace: String,
    adopt_namespace: bool,
    /// The cluster-scoped kinds, as `<apiVersion>/<kind>` or `<kind>`, that
    /// resources may return manifests of: the administrator's policy.
    cluster_kinds: Vec<String>,
}

impl Inputs {
    fn parse(req: &DriverRequest) -> Result<Self, DriverError> {
        if req.resource_type != "workload" {
            return Err(invalid(format!(
                "driver `{ID}` provisions only workloads, not `{}`",
                req.resource_type
            )));
        }
        check_values(&req.values)?;
        let namespace = opt_str(&req.values, "namespace", "input")?
            .ok_or_else(|| invalid(format!("`{ID}` needs the input `namespace`")))?;
        if !dns_label(namespace) {
            return Err(invalid(format!(
                "`{namespace}` is not a Kubernetes namespace name: lowercase letters, digits \
                 and `-`, up to 63 characters"
            )));
        }
        let server = opt_str(&req.values, "server", "input")?
            .ok_or_else(|| invalid(format!("`{ID}` needs the input `server`")))?;
        let adopt_namespace = match req.values.get("adopt_namespace") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(invalid("`adopt_namespace` must be true or false")),
        };
        Ok(Self {
            access: ClusterAccess {
                server: server.to_owned(),
                ca_data: opt_str(&req.values, "ca_data", "input")?.map(str::to_owned),
                auth: auth(req.secrets.expose(), "secret input")?,
            },
            cluster: opt_str(&req.values, "cluster", "input")?.map(str::to_owned),
            namespace: namespace.to_owned(),
            adopt_namespace,
            cluster_kinds: cluster_kinds(req.values.get("cluster_kinds"))?,
        })
    }
}

fn check_values(values: &Map<String, Value>) -> Result<(), DriverError> {
    for key in values.keys() {
        if !matches!(
            key.as_str(),
            "cluster"
                | "server"
                | "ca_data"
                | "namespace"
                | "adopt_namespace"
                | "cluster_kinds"
                | "timeout"
        ) {
            return Err(invalid(format!(
                "unknown `{ID}` input `{key}`; the inputs are `cluster`, `server`, `ca_data`, \
                 `namespace`, `adopt_namespace`, `cluster_kinds` and `timeout`"
            )));
        }
    }
    Ok(())
}

/// `cluster_kinds`: a list of kinds.
fn cluster_kinds(value: Option<&Value>) -> Result<Vec<String>, DriverError> {
    let refuse = || {
        invalid(
            "`cluster_kinds` must be a list of kinds, each `<kind>` or `<apiVersion>/<kind>`, \
             such as `rbac.authorization.k8s.io/v1/ClusterRole`",
        )
    };
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|i| {
                i.as_str()
                    .filter(|s| !s.is_empty() && !s.contains(char::is_whitespace))
                    .map(str::to_owned)
                    .ok_or_else(refuse)
            })
            .collect(),
        Some(_) => Err(refuse()),
    }
}

/// Checks a definition's inputs without calling the cluster.
pub(crate) fn check_definition(
    values: &Map<String, Value>,
    secrets: &Map<String, Value>,
) -> Result<(), String> {
    check_values(values).map_err(|e| e.to_string())?;
    for key in ["server", "namespace"] {
        if !values.contains_key(key) {
            return Err(format!("`{ID}` needs the input `{key}`"));
        }
    }
    // Values that are placeholders are checked once resolved; the rest now,
    // with the rules provisioning applies.
    let placeholder = |v: &Value| v.as_str().is_some_and(|s| s.contains("${"));
    for (key, value) in values {
        if placeholder(value) {
            continue;
        }
        let ok = match key.as_str() {
            "server" => value
                .as_str()
                .is_some_and(|s| super::client::check_server(s).is_ok()),
            "namespace" => value.as_str().is_some_and(dns_label),
            "cluster" | "ca_data" => value.is_null() || value.is_string(),
            "adopt_namespace" => value.is_null() || value.is_boolean(),
            "cluster_kinds" => cluster_kinds(Some(value)).is_ok(),
            "timeout" => crate::run::call_timeout(values, None).is_ok(),
            _ => true,
        };
        if !ok {
            return Err(match key.as_str() {
                "server" => match value.as_str().map(super::client::check_server) {
                    Some(Err(e)) => format!("`{ID}` input `server`: {e}"),
                    _ => format!("`{ID}` input `server` must be the API server's URL"),
                },
                "namespace" => format!(
                    "`{ID}` input `namespace` must be a Kubernetes namespace name: lowercase \
                     letters, digits and `-`, up to 63 characters"
                ),
                "adopt_namespace" => "`adopt_namespace` must be true or false".to_owned(),
                "cluster_kinds" => cluster_kinds(Some(value))
                    .err()
                    .map(|e| e.to_string())
                    .unwrap_or_default(),
                "timeout" => match crate::run::call_timeout(values, None) {
                    Err(e) => e.to_string(),
                    Ok(_) => String::new(),
                },
                _ => format!("`{ID}` input `{key}` must be a string"),
            });
        }
    }
    let stand_ins = secrets
        .keys()
        .map(|k| (k.clone(), Value::from("stand-in")))
        .collect();
    auth(&stand_ins, "secret input").map_err(|e| e.to_string())?;
    Ok(())
}

/// The workload document with secrets in place, and where the secrets are
/// in it.
fn spec(req: &DriverRequest) -> Result<(Value, Vec<Vec<String>>), DriverError> {
    let spec = req
        .resource_secrets
        .expose()
        .get("spec")
        .or_else(|| req.resource.get("spec"))
        .cloned()
        .ok_or_else(|| invalid("the workload has no `spec`"))?;
    let paths = req
        .resource_secret_paths
        .iter()
        .filter_map(|p| match p.split_first() {
            Some((first, rest)) if first == "spec" => Some(rest.to_vec()),
            _ => None,
        })
        .collect();
    Ok((spec, paths))
}

fn workload_id(req: &DriverRequest) -> Result<String, DriverError> {
    req.resource
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| invalid("the workload has no `id`"))
}

/// `deploy.status` and `deploy.timeout`: whether to wait, and for how long.
/// Checks, before anything runs, that the Kubernetes driver can run a
/// workload whose placeholders are not resolved yet: what
/// [`openporch_k8s::preflight_unresolved`] checks, and `deploy.status` and
/// `deploy.timeout` unless they are placeholders.
pub fn check_workload(spec: &Value) -> Result<(), String> {
    openporch_k8s::preflight_unresolved(spec).map_err(|e| e.0)?;
    let mut deploy = spec.get("deploy").cloned().unwrap_or(Value::Null);
    if let Some(d) = deploy.as_object_mut() {
        d.retain(|_, v| !v.as_str().is_some_and(|s| s.contains("${")));
    }
    readiness(&json!({"deploy": deploy}), &Shape::Deployment)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn readiness(spec: &Value, shape: &Shape) -> Result<(bool, Duration), DriverError> {
    let deploy = spec.get("deploy");
    let status = deploy
        .and_then(|d| d.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("available");
    if !matches!(status, "available" | "deploy") {
        return Err(invalid(format!(
            "`deploy.status` must be `available` or `deploy`, not `{status}`"
        )));
    }
    let timeout = match deploy.and_then(|d| d.get("timeout")) {
        None | Some(Value::Null) => DEFAULT_READY_TIMEOUT,
        Some(v) => crate::run::parse_timeout(v)
            .filter(|t| *t <= crate::MAX_TIMEOUT)
            .ok_or_else(|| invalid(format!("`deploy.timeout` {v} is not a duration")))?,
    };
    // A CronJob is ready once its specification is stored.
    let wait = status == "available" && *shape == Shape::Deployment;
    Ok((wait, timeout))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

fn read_cookie(req: &DriverRequest) -> Result<Option<Inventory>, DriverError> {
    match &req.cookie {
        None => Ok(None),
        Some(c) if c.version == COOKIE_VERSION => serde_json::from_str(&c.data)
            .map(Some)
            .map_err(|e| invalid(format!("the driver's cookie is unreadable: {e}"))),
        Some(c) => Err(invalid(format!(
            "the driver's cookie has version {}, not {COOKIE_VERSION}",
            c.version
        ))),
    }
}

fn write_cookie(inventory: &Inventory) -> Result<Cookie, DriverError> {
    Cookie::new(
        COOKIE_VERSION,
        serde_json::to_string(inventory).map_err(|e| invalid(e.to_string()))?,
    )
}

/// A failure for an unexpected answer to `what`.
fn answer(client: &KubeClient, what: &str, res: &KubeResponse) -> DriverError {
    answer_about(client, what, res, "")
}

/// [`answer`] for a request about an object of `kind_name`. The API
/// server's message is left out for a Secret: a webhook or validation error
/// can quote the request, whose data holds secret values in base64, which
/// redaction does not recognize.
fn answer_about(
    client: &KubeClient,
    what: &str,
    res: &KubeResponse,
    kind_name: &str,
) -> DriverError {
    let said = if kind_name == "Secret" {
        format!(
            "{} (the API server's message is left out, since the request carried secret \
             values)",
            res.body["reason"].as_str().unwrap_or("rejected")
        )
    } else {
        client.status_message(&res.body)
    };
    let message = format!("{what} failed with HTTP {}: {said}", res.status);
    match res.status {
        409 => DriverError::Invalid {
            code: None,
            message: format!(
                "{message}. Another field manager owns a field openporch sets; openporch does \
                 not force ownership, so change the other controller or the workload"
            ),
        },
        408 | 429 | 500..=599 => DriverError::Transient {
            message,
            retry_after: None,
        },
        _ => invalid(message),
    }
}

impl KubernetesWorkload {
    /// Renders the workload. `hash_key` keys the pod template's
    /// configuration hash; only `put` applies what it renders, so other
    /// calls may pass any key.
    fn render(
        req: &DriverRequest,
        namespace: &str,
        hash_key: &[u8],
    ) -> Result<(Rendered, Shape, Value), DriverError> {
        let (spec, secret_paths) = spec(req)?;
        let id = workload_id(req)?;
        // Fragments resources returned for the pod template; objects are
        // applied beside the workload's own.
        let patches: Vec<PodPatch> = req
            .manifests
            .iter()
            .filter(|m| matches!(m.location.as_str(), "container" | "volume" | "pod"))
            .map(|m| {
                if m.data.is_object() {
                    Ok(PodPatch {
                        location: m.location.clone(),
                        data: m.data.clone(),
                    })
                } else {
                    Err(invalid(format!(
                        "a `{}` manifest of resource `{}` must be a map",
                        m.location, m.source
                    )))
                }
            })
            .collect::<Result<_, _>>()?;
        let rendered = openporch_k8s::render(&Input {
            app: &req.context.app,
            env: &req.context.env,
            workload: &id,
            namespace,
            deployment: None,
            spec: &spec,
            secret_paths: &secret_paths,
            patches: &patches,
            hash_key,
        })
        .map_err(|e| invalid(e.0))?;
        // Only after rendering, which first refuses secrets anywhere but
        // variables, file content and arguments: the checks here quote the
        // values they refuse.
        let shape = openporch_k8s::preflight(&spec).map_err(|e| invalid(e.0))?;
        Ok((rendered, shape, spec))
    }

    /// Makes sure the namespace exists, creating it when missing. Returns its
    /// UID and whether openporch owns it.
    async fn namespace(
        &self,
        client: &KubeClient,
        req: &DriverRequest,
        inputs: &Inputs,
        previous: Option<&Inventory>,
    ) -> Result<(String, bool), DriverError> {
        let path = format!("/api/v1/namespaces/{}", inputs.namespace);
        let res = client.get(&path).await?;
        match res.status {
            200 => {
                let uid = res.body["metadata"]["uid"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                if res.body["status"]["phase"] == "Terminating" {
                    return Err(DriverError::Transient {
                        message: format!(
                            "namespace `{}` is being deleted; deploy again once it is gone",
                            inputs.namespace
                        ),
                        retry_after: Some(Duration::from_secs(10)),
                    });
                }
                if let Some(p) = previous
                    && p.namespace == inputs.namespace
                    && p.namespace_uid == uid
                {
                    return Ok((uid, p.namespace_owned));
                }
                // Only a recorded UID, or the ID a create request of ours
                // annotated it with, shows openporch created it; labels
                // anyone can set do not.
                if let Some(p) = previous
                    && let Some((ns, id)) = &p.creating
                    && *ns == inputs.namespace
                    && res.body["metadata"]["annotations"][CREATE_ID] == id.as_str()
                {
                    return Ok((uid, true));
                }
                if inputs.adopt_namespace {
                    req.log.line(&format!(
                        "adopting namespace `{}` (UID {uid}); openporch will never delete it",
                        inputs.namespace
                    ));
                    return Ok((uid, false));
                }
                Err(invalid(format!(
                    "namespace `{}` already exists and this workload has no record of creating \
                     it; set `adopt_namespace: true` in the workload definition to \
                     deploy into it, or choose another namespace. If openporch stopped while \
                     creating it (the server restarted mid-deploy), its record of that is lost: \
                     adopt it, or delete it if it is empty and deploy again",
                    inputs.namespace
                )))
            }
            404 => {
                // A retry reuses the ID, so it recognises a namespace an
                // earlier request created though its answer was lost.
                let id = previous
                    .and_then(|p| p.creating.as_ref())
                    .filter(|(ns, _)| *ns == inputs.namespace)
                    .map(|(_, id)| id.clone())
                    .unwrap_or_else(random_id);
                let pending = || {
                    let mut inventory = previous.cloned().unwrap_or_else(|| Inventory {
                        namespace: inputs.namespace.clone(),
                        ..Default::default()
                    });
                    inventory.creating = Some((inputs.namespace.clone(), id.clone()));
                    inventory.server = inputs.access.server.clone();
                    write_cookie(&inventory).ok()
                };
                let body = json!({
                    "apiVersion": "v1", "kind": "Namespace",
                    "metadata": {"name": inputs.namespace, "labels": {
                        MANAGED_BY: "openporch",
                        APP_LABEL: req.context.app,
                        ENV_LABEL: req.context.env,
                    }, "annotations": {CREATE_ID: id}},
                });
                if let Some(cookie) = pending() {
                    self.checkpoint(req, cookie);
                }
                let res = client
                    .create("/api/v1/namespaces", &body)
                    .await
                    .map_err(|e| e.with_cookie(pending()))?;
                match res.status {
                    200..=299 => {
                        let uid = res.body["metadata"]["uid"].as_str().unwrap_or_default();
                        req.log.line(&format!(
                            "created namespace `{}` (UID {uid})",
                            inputs.namespace
                        ));
                        Ok((uid.to_owned(), true))
                    }
                    // Created meanwhile, perhaps by another workload: look again.
                    409 => Err(DriverError::Transient {
                        message: format!("namespace `{}` was created meanwhile", inputs.namespace),
                        retry_after: Some(Duration::from_secs(1)),
                    }
                    .with_cookie(pending())),
                    _ => Err(answer(client, "creating the namespace", &res).with_cookie(pending())),
                }
            }
            _ => Err(answer(client, "reading the namespace", &res)),
        }
    }

    /// Records the state a `put` reached, for `cancel`.
    fn checkpoint(&self, req: &DriverRequest, cookie: Cookie) {
        if let Ok(mut in_flight) = self.in_flight.lock() {
            in_flight.insert(req.guresid.to_string(), cookie);
        }
    }

    fn in_flight_take(&self, req: &DriverRequest) -> Option<Cookie> {
        self.in_flight
            .lock()
            .ok()
            .and_then(|mut in_flight| in_flight.remove(&req.guresid.to_string()))
    }

    async fn kind_of(&self, client: &KubeClient, object: &Value) -> Result<Kind, DriverError> {
        let api_version = object["apiVersion"].as_str().unwrap_or_default();
        let kind = object["kind"].as_str().unwrap_or_default();
        self.kinds.resolve(client, api_version, kind).await
    }

    async fn apply(&self, req: &DriverRequest) -> Result<PutOutcome, DriverError> {
        let inputs = Inputs::parse(req)?;
        let previous = read_cookie(req)?;
        // The key stays with the workload, so its hash changes only with
        // its configuration.
        let hash_key = match previous.as_ref().map(|p| p.hash_key.as_str()) {
            Some(k) if !k.is_empty() => k.to_owned(),
            _ => {
                let bytes: [u8; 32] = rand::random();
                bytes.iter().map(|b| format!("{b:02x}")).collect()
            }
        };
        let (rendered, shape, spec) = Self::render(req, &inputs.namespace, hash_key.as_bytes())?;
        let (wait, timeout) = readiness(&spec, &shape)?;
        let wanted = shared::wanted(req, &inputs, &rendered)?;
        let planned = changes(&rendered, &wanted, previous.as_ref(), &inputs.namespace);
        let destructive: Vec<&str> = planned
            .actions
            .iter()
            .filter(|(a, _)| *a == Action::Delete)
            .map(|(_, what)| what.as_str())
            .collect();
        if !destructive.is_empty() && req.permit.as_deref() != Some(planned.fingerprint.as_str()) {
            return Err(invalid(format!(
                "the change deletes {}; it needs a permit for plan {}",
                destructive.join(", "),
                planned.fingerprint
            )));
        }
        if let Some(p) = &previous {
            p.on(&inputs.access.server)?;
        }
        let client = KubeClient::new(&inputs.access)?;
        let (namespace_uid, namespace_owned) = self
            .namespace(&client, req, &inputs, previous.as_ref())
            .await?;

        // Until the apply finishes, the inventory keeps every object an
        // earlier call applied, so a retry or a removal still finds them.
        let mut inventory = match previous.clone() {
            Some(p) if p.namespace == inputs.namespace => Inventory {
                namespace_uid: namespace_uid.clone(),
                namespace_owned,
                ..p
            },
            mut moved => Inventory {
                // Cluster-scoped objects stay where they are: the workload
                // keeps using those it still wants, and releases the others
                // below, never from the namespace it left.
                shared: moved.as_mut().map(take_cluster_scoped).unwrap_or_default(),
                namespace: inputs.namespace.clone(),
                namespace_uid: namespace_uid.clone(),
                namespace_owned,
                objects: Vec::new(),
                ready_by: 0,
                wait,
                hash_key: String::new(),
                moved_from: moved.map(Box::new),
                ready_pods: String::new(),
                creating: None,
                applying: String::new(),
                server: String::new(),
            },
        };
        inventory.server = inputs.access.server.clone();
        inventory.creating = None;
        // A retry keeps the ID of the apply it repeats, so it recognizes
        // the objects that apply made.
        if inventory.applying.is_empty() {
            inventory.applying = random_id();
        }
        let apply_id = inventory.applying.clone();
        inventory.hash_key = hash_key;
        inventory.ready_pods.clear();
        inventory.ready_by = now() + timeout.as_secs();
        inventory.wait = wait;
        let mut applied = Vec::new();
        // Every failure from here on carries the inventory, so a retry
        // knows the namespace and what was applied.
        let keep =
            |e: DriverError, inventory: &Inventory| e.with_cookie(write_cookie(inventory).ok());
        // Objects from resources go first, so that the pods find what they
        // use, such as a ServiceAccount.
        for w in &wanted {
            if let Err(e) = self
                .apply_shared(&client, req, &inputs.namespace, w, &mut inventory)
                .await
            {
                return Err(keep(e, &inventory));
            }
        }
        for object in &rendered.objects {
            let mut object = object.clone();
            let kind = self
                .kind_of(&client, &object)
                .await
                .map_err(|e| keep(e, &inventory))?;
            let kind_name = object["kind"].as_str().unwrap_or_default().to_owned();
            let kind_name = kind_name.as_str();
            let name = object["metadata"]["name"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let name = name.as_str();
            let path = kind.object(&inputs.namespace, name);
            if let Ok(cookie) = write_cookie(&inventory) {
                self.checkpoint(req, cookie);
            }
            // Apply only to what is ours: an object the inventory records
            // with the same UID, or one an apply of ours made though its
            // answer was lost. Anything else of the same name is someone
            // else's, and applying would take it over.
            let live = client.get(&path).await.map_err(|e| keep(e, &inventory))?;
            match live.status {
                // A missing object is created, which fails rather than
                // changes an object someone else made in the meantime. It
                // carries the apply's ID.
                404 => {
                    object["metadata"]["annotations"][APPLY_ID] = apply_id.clone().into();
                    let res = match client
                        .create(&kind.collection(&inputs.namespace), &object)
                        .await
                    {
                        Ok(res) => res,
                        Err(e) => {
                            // The answer may be lost though the create landed.
                            if let Ok(found) = client.get(&path).await
                                && found.status == 200
                                && applied_by_us(&found.body, &object, &apply_id)
                            {
                                inventory.record(owned(&kind, kind_name, name, &found.body));
                            }
                            return Err(keep(e, &inventory));
                        }
                    };
                    match res.status {
                        200..=299 => {}
                        409 => {
                            return Err(keep(
                                not_ours(kind_name, name, &inputs.namespace),
                                &inventory,
                            ));
                        }
                        _ => {
                            return Err(keep(
                                answer_about(
                                    &client,
                                    &format!("creating {kind_name} `{name}`"),
                                    &res,
                                    kind_name,
                                ),
                                &inventory,
                            ));
                        }
                    }
                    let made = owned(&kind, kind_name, name, &res.body);
                    inventory.record(made.clone());
                    applied.push(made);
                    self.adopt_fields(&client, &path, &res.body, kind_name, name)
                        .await
                        .map_err(|e| keep(e, &inventory))?;
                    req.log.line(&format!("created {kind_name} `{name}`"));
                    continue;
                }
                // One that exists keeps the ID it was created with, so
                // applying again changes nothing.
                200 => {
                    if let Some(id) = live.body["metadata"]["annotations"][APPLY_ID].as_str() {
                        object["metadata"]["annotations"][APPLY_ID] = id.into();
                    }
                    let recorded = inventory
                        .objects
                        .iter()
                        .find(|o| o.kind == kind_name && o.name == name);
                    let ours = match recorded {
                        Some(o) if !o.uid.is_empty() => {
                            live.body["metadata"]["uid"] == o.uid.as_str()
                        }
                        _ => applied_by_us(&live.body, &object, &apply_id),
                    };
                    if !ours {
                        return Err(keep(
                            not_ours(kind_name, name, &inputs.namespace),
                            &inventory,
                        ));
                    }
                    // A create whose follow-up was lost left the fields
                    // recorded as an update.
                    self.adopt_fields(&client, &path, &live.body, kind_name, name)
                        .await
                        .map_err(|e| keep(e, &inventory))?;
                }
                _ => {
                    return Err(keep(
                        answer(&client, &format!("reading {kind_name} `{name}`"), &live),
                        &inventory,
                    ));
                }
            }
            let res = match client.apply(&path, &object).await {
                Ok(res) => res,
                Err(e) => {
                    // The answer may be lost though the apply landed: an
                    // object of this workload that openporch manages fields of
                    // goes into the inventory, so a removal still deletes it.
                    if let Ok(found) = client.get(&path).await
                        && found.status == 200
                        && applied_by_us(&found.body, &object, &apply_id)
                    {
                        inventory.record(owned(&kind, kind_name, name, &found.body));
                    }
                    return Err(keep(e, &inventory));
                }
            };
            if !(200..300).contains(&res.status) {
                let cookie = write_cookie(&inventory).ok();
                return Err(answer_about(
                    &client,
                    &format!("applying {kind_name} `{name}`"),
                    &res,
                    kind_name,
                )
                .with_cookie(cookie));
            }
            let made = owned(&kind, kind_name, name, &res.body);
            inventory.record(made.clone());
            applied.push(made);
            req.log.line(&format!("applied {kind_name} `{name}`"));
        }

        // Objects an earlier version owned that this one does not.
        let stale: Vec<Owned> = inventory
            .objects
            .iter()
            .filter(|o| !applied.iter().any(|a| a.kind == o.kind && a.name == o.name))
            .cloned()
            .collect();
        for old in &stale {
            self.delete_object(&client, &inputs.namespace, old, req)
                .await
                .map_err(|e| e.with_cookie(write_cookie(&inventory).ok()))?;
            inventory
                .objects
                .retain(|o| !(o.kind == old.kind && o.name == old.name));
        }
        // Objects from resources the workload no longer uses.
        let released: Vec<shared::Shared> = inventory
            .shared
            .iter()
            .filter(|s| !wanted.iter().any(|w| w.entry.same(s)))
            .cloned()
            .collect();
        for old in &released {
            self.release_shared(&client, req, &inputs.namespace, old)
                .await
                .map_err(|e| e.with_cookie(write_cookie(&inventory).ok()))?;
            inventory.shared.retain(|s| !s.same(old));
        }
        if let Some(moved) = inventory.moved_from.take()
            && let Err(e) = self.remove_inventory(&client, req, &moved).await
        {
            inventory.moved_from = Some(moved);
            return Err(e.with_cookie(write_cookie(&inventory).ok()));
        }

        inventory.applying.clear();
        let cookie = write_cookie(&inventory)?;
        if !wait {
            return Ok(PutOutcome::Ready {
                outputs: outputs(&inputs, &rendered, &inventory),
                cookie: Some(cookie),
            });
        }
        Ok(PutOutcome::InProgress {
            poll_after: POLL,
            cookie: Some(cookie),
        })
    }

    /// Makes the fields a create recorded as an update applied ones, so the
    /// next apply owns them.
    async fn adopt_fields(
        &self,
        client: &KubeClient,
        path: &str,
        object: &Value,
        kind_name: &str,
        name: &str,
    ) -> Result<(), DriverError> {
        // Controllers change a new object right away (a Deployment's
        // status), which fails the patch's version test: read it again and
        // retry while it is the same object.
        let uid = object["metadata"]["uid"].clone();
        let mut object = object.clone();
        for _ in 0..5 {
            match client.adopt_created_fields(path, &object).await? {
                Some(res) if matches!(res.status, 409 | 422) => {
                    let again = client.get(path).await?;
                    if again.status != 200 || again.body["metadata"]["uid"] != uid {
                        return Err(answer_about(
                            client,
                            &format!("taking over the fields of {kind_name} `{name}`"),
                            &res,
                            kind_name,
                        ));
                    }
                    object = again.body;
                }
                Some(res) if !(200..300).contains(&res.status) => {
                    return Err(answer_about(
                        client,
                        &format!("taking over the fields of {kind_name} `{name}`"),
                        &res,
                        kind_name,
                    ));
                }
                _ => return Ok(()),
            }
        }
        Err(DriverError::Transient {
            retry_after: None,
            message: format!(
                "{kind_name} `{name}` kept changing while openporch took over its fields; \
                 deploy again"
            ),
        })
    }

    async fn delete_object(
        &self,
        client: &KubeClient,
        namespace: &str,
        object: &Owned,
        req: &DriverRequest,
    ) -> Result<(), DriverError> {
        let kind = self
            .kinds
            .resolve(client, &object.api_version, &object.kind)
            .await?;
        let uid = (!object.uid.is_empty()).then_some(object.uid.as_str());
        let res = client
            .delete(&kind.object(namespace, &object.name), uid)
            .await?;
        match res.status {
            200..=299 => {
                req.log
                    .line(&format!("deleted {} `{}`", object.kind, object.name));
                Ok(())
            }
            // Gone already, or replaced by another object of the same name,
            // which is not openporch's to delete.
            404 | 409 => Ok(()),
            _ => Err(answer(
                client,
                &format!("deleting {} `{}`", object.kind, object.name),
                &res,
            )),
        }
    }

    /// Observes readiness of an applied workload.
    async fn observe(&self, req: &DriverRequest) -> Result<Observation, DriverError> {
        let Some(inventory) = read_cookie(req)? else {
            return Ok(Observation::Absent { cookie: None });
        };
        let inputs = Inputs::parse(req)?;
        inventory.on(&inputs.access.server)?;
        let (rendered, _, _) = Self::render(req, &inventory.namespace, b"")?;
        let client = KubeClient::new(&inputs.access)?;
        let mut present = 0;
        let mut deployment = None;
        for o in &inventory.objects {
            let kind = self.kinds.resolve(&client, &o.api_version, &o.kind).await?;
            let res = client
                .get(&kind.object(&inventory.namespace, &o.name))
                .await?;
            // An object of the same name with another UID replaced ours.
            let replaced = !o.uid.is_empty() && res.body["metadata"]["uid"] != o.uid.as_str();
            match res.status {
                200 if replaced => {}
                200 => {
                    present += 1;
                    if o.kind == "Deployment" {
                        deployment = Some(res.body);
                    }
                }
                404 => {}
                _ => {
                    return Err(answer(
                        &client,
                        &format!("reading {} `{}`", o.kind, o.name),
                        &res,
                    ));
                }
            }
        }
        if present == 0 {
            // A namespace whose create answer was lost exists though nothing
            // records it but its ID: not absent, so a deletion removes it.
            if let Some(ns) = self.pending_namespace(&client, &inventory).await? {
                return Ok(Observation::Failed {
                    error: invalid(format!(
                        "namespace `{}` was created but nothing was applied in it; deploy again \
                         to apply the workload, or remove it to delete the namespace",
                        ns.namespace
                    )),
                });
            }
            return Ok(Observation::Absent {
                cookie: req.cookie.clone(),
            });
        }
        if present < inventory.objects.len() {
            return Ok(Observation::Failed {
                error: invalid(format!(
                    "{} of the workload's {} objects in namespace `{}` are missing or were replaced; deploy again \
                     to restore them",
                    inventory.objects.len() - present,
                    inventory.objects.len(),
                    inventory.namespace
                )),
            });
        }
        let ready = || Observation::Ready {
            outputs: outputs(&inputs, &rendered, &inventory),
            cookie: req.cookie.clone(),
        };
        let Some(d) = deployment.filter(|_| inventory.wait) else {
            return Ok(ready());
        };
        let mut state = deployment_state(&d);
        if state == DeploymentState::Ready {
            // The Deployment's status lags its pods: a container that exits
            // right after starting is counted available until it is updated.
            // So every pod must be running and ready, and stay so, with the
            // same restart counts, from one observation to the next.
            let res = client.get(&pods_path(&inventory, &d)).await?;
            if res.status != 200 {
                return Err(answer(&client, "listing the workload's pods", &res));
            }
            let desired = d["spec"]["replicas"].as_u64().unwrap_or(1);
            match ready_pods(&res.body, desired) {
                Err(reason) => state = DeploymentState::Progressing(reason),
                // Confirmed in time; a confirmation after the grace is late.
                Ok(seen)
                    if seen == inventory.ready_pods
                        && now() <= inventory.ready_by + 2 * POLL.as_secs() => {}
                Ok(seen) if seen == inventory.ready_pods => {
                    state = DeploymentState::Progressing(
                        "its pods were not confirmed ready before `deploy.timeout`".into(),
                    );
                }
                Ok(seen) => {
                    if now() > inventory.ready_by + 2 * POLL.as_secs() {
                        state = DeploymentState::Progressing(
                            "its pods did not stay ready between two checks".into(),
                        );
                    } else {
                        let mut confirming = inventory.clone();
                        confirming.ready_pods = seen;
                        return Ok(Observation::InProgress {
                            poll_after: POLL,
                            cookie: Some(write_cookie(&confirming)?),
                        });
                    }
                }
            }
        }
        match state {
            DeploymentState::Ready => Ok(ready()),
            DeploymentState::Stuck(reason) => Ok(Observation::Failed {
                error: invalid(self.failure(&client, &inventory, &d, &reason).await),
            }),
            DeploymentState::Progressing(_) if now() < inventory.ready_by => {
                Ok(Observation::InProgress {
                    poll_after: POLL,
                    cookie: req.cookie.clone(),
                })
            }
            DeploymentState::Progressing(reason) => Ok(Observation::Failed {
                error: invalid(
                    self.failure(
                        &client,
                        &inventory,
                        &d,
                        &format!("not available within `deploy.timeout`: {reason}"),
                    )
                    .await,
                ),
            }),
        }
    }

    /// Why the Deployment is not available, with the last status of its pods.
    async fn failure(
        &self,
        client: &KubeClient,
        inventory: &Inventory,
        deployment: &Value,
        reason: &str,
    ) -> String {
        let name = deployment["metadata"]["name"].as_str().unwrap_or_default();
        let mut message = format!("Deployment `{name}` {reason}");
        if let Ok(res) = client.get(&pods_path(inventory, deployment)).await
            && let Some((pod, status)) = failing_pod(&res.body)
        {
            message.push_str(&format!(
                "; pod `{}`: {status}",
                pod["metadata"]["name"].as_str().unwrap_or("?")
            ));
        }
        client.status_message(&json!({"message": message}))
    }

    async fn remove(&self, req: &DriverRequest) -> Result<DeleteOutcome, DriverError> {
        let inputs = Inputs::parse(req)?;
        let client = KubeClient::new(&inputs.access)?;
        let Some(mut inventory) = read_cookie(req)? else {
            // Without an inventory there is no record that openporch applied
            // anything, and labels anyone can set are no evidence that it
            // did. So nothing is deleted; objects that carry the workload's
            // labels are named for a person to remove.
            let found = self.find(&client, req, &inputs.namespace, None).await?;
            if !found.objects.is_empty() {
                let names: Vec<String> = found
                    .objects
                    .iter()
                    .map(|o| format!("{} `{}`", o.kind, o.name))
                    .collect();
                req.log.line(&format!(
                    "openporch has no record of applying this workload, so it deleted nothing; \
                     namespace `{}` holds objects with its labels ({}): delete them yourself \
                     if they are this workload's",
                    found.namespace,
                    names.join(", ")
                ));
            }
            return Ok(DeleteOutcome::Deleted);
        };
        inventory.on(&inputs.access.server)?;
        // An apply that was stopped before it recorded an object it made
        // left its ID on it; such objects go too.
        if !inventory.applying.is_empty() {
            let made = self
                .find(
                    &client,
                    req,
                    &inventory.namespace,
                    Some(&inventory.applying),
                )
                .await
                .map_err(|e| e.with_cookie(write_cookie(&inventory).ok()))?;
            for o in made.objects {
                if !inventory
                    .objects
                    .iter()
                    .any(|r| r.kind == o.kind && r.name == o.name)
                {
                    inventory.objects.push(o);
                }
            }
        }
        self.remove_inventory(&client, req, &inventory).await?;
        // A namespace whose create answer was lost is not in the inventory.
        if let Some(pending) = self.pending_namespace(&client, &inventory).await?
            && (pending.namespace != inventory.namespace || inventory.namespace_uid.is_empty())
        {
            keep_namespace(req, &pending);
        }
        Ok(DeleteOutcome::Deleted)
    }

    /// The namespace `inventory` records a create request for, as an
    /// inventory owning it, when it exists with that request's ID.
    async fn pending_namespace(
        &self,
        client: &KubeClient,
        inventory: &Inventory,
    ) -> Result<Option<Inventory>, DriverError> {
        let Some((ns, id)) = &inventory.creating else {
            return Ok(None);
        };
        let res = client.get(&format!("/api/v1/namespaces/{ns}")).await?;
        match res.status {
            200 if res.body["metadata"]["annotations"][CREATE_ID] == id.as_str()
                && res.body["metadata"]["deletionTimestamp"].is_null() =>
            {
                Ok(Some(Inventory {
                    namespace: ns.clone(),
                    namespace_uid: res.body["metadata"]["uid"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    namespace_owned: true,
                    ..Default::default()
                }))
            }
            200 | 404 => Ok(None),
            _ => Err(answer(client, &format!("reading namespace `{ns}`"), &res)),
        }
    }

    /// Deletes what `inventory` records. Its namespace stays, even one
    /// openporch created (see [`keep_namespace`]).
    async fn remove_inventory(
        &self,
        client: &KubeClient,
        req: &DriverRequest,
        inventory: &Inventory,
    ) -> Result<(), DriverError> {
        if let Some(moved) = &inventory.moved_from {
            Box::pin(self.remove_inventory(client, req, moved)).await?;
        }
        for o in &inventory.objects {
            self.delete_object(client, &inventory.namespace, o, req)
                .await?;
        }
        for s in &inventory.shared {
            self.release_shared(client, req, &inventory.namespace, s)
                .await?;
        }
        if inventory.namespace_owned && !inventory.namespace_uid.is_empty() {
            keep_namespace(req, inventory);
        }
        Ok(())
    }

    /// The objects carrying the workload's labels, as an inventory that owns
    /// no namespace. Only reported: labels are no evidence of ownership.
    async fn find(
        &self,
        client: &KubeClient,
        req: &DriverRequest,
        namespace: &str,
        apply_id: Option<&str>,
    ) -> Result<Inventory, DriverError> {
        let id = workload_id(req)?;
        let selector = format!(
            "{MANAGED_BY}=openporch,{APP_LABEL}={},{ENV_LABEL}={},{WORKLOAD_LABEL}={id}",
            req.context.app, req.context.env
        );
        let mut objects = Vec::new();
        for (api_version, kind) in [
            ("apps/v1", "Deployment"),
            ("batch/v1", "CronJob"),
            ("v1", "Service"),
            ("v1", "ConfigMap"),
            ("v1", "Secret"),
        ] {
            let k = self.kinds.resolve(client, api_version, kind).await?;
            let res = client
                .get(&format!(
                    "{}?labelSelector={}",
                    k.collection(namespace),
                    encode(&selector)
                ))
                .await?;
            match res.status {
                200 => {}
                404 => continue,
                _ => return Err(answer(client, &format!("listing {kind}s"), &res)),
            }
            for item in res.body["items"].as_array().into_iter().flatten() {
                if let Some(id) = apply_id
                    && item["metadata"]["annotations"][APPLY_ID] != id
                {
                    continue;
                }
                objects.push(Owned {
                    api_version: api_version.into(),
                    kind: kind.into(),
                    name: item["metadata"]["name"].as_str().unwrap_or_default().into(),
                    uid: item["metadata"]["uid"].as_str().unwrap_or_default().into(),
                });
            }
        }
        Ok(Inventory {
            namespace: namespace.to_owned(),
            objects,
            ..Default::default()
        })
    }
}

/// Takes the cluster-scoped objects from resources out of `inventory` and
/// the inventories it moved from.
fn take_cluster_scoped(inventory: &mut Inventory) -> Vec<shared::Shared> {
    let (cluster, namespaced) = std::mem::take(&mut inventory.shared)
        .into_iter()
        .partition(|s| !s.namespaced);
    inventory.shared = namespaced;
    let mut cluster: Vec<shared::Shared> = cluster;
    if let Some(moved) = inventory.moved_from.as_mut() {
        for s in take_cluster_scoped(moved) {
            if !cluster.iter().any(|c| c.kind == s.kind && c.name == s.name) {
                cluster.push(s);
            }
        }
    }
    cluster
}

/// The inventory entry for `object`, as the API server returned it.
fn owned(kind: &Kind, kind_name: &str, name: &str, object: &Value) -> Owned {
    Owned {
        api_version: kind.api_version.clone(),
        kind: kind_name.to_owned(),
        name: name.to_owned(),
        uid: object["metadata"]["uid"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
    }
}

/// The refusal to apply over an object openporch did not create.
fn not_ours(kind_name: &str, name: &str, namespace: &str) -> DriverError {
    invalid(format!(
        "{kind_name} `{name}` in namespace `{namespace}` exists but openporch did not create it \
         for this workload; delete or rename it, or give the workload another ID"
    ))
}

/// A random 128-bit ID, in hex.
fn random_id() -> String {
    let bytes: [u8; 16] = rand::random();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Logs that the namespace openporch created stays. Whether a namespace is
/// empty cannot be established atomically: anything created in it between a
/// check and the deletion would be deleted with it. So openporch never
/// deletes a namespace; a person does once nothing in it is needed.
fn keep_namespace(req: &DriverRequest, inventory: &Inventory) {
    req.log.line(&format!(
        "kept namespace `{}`, which openporch created: deleting a namespace deletes \
         everything in it, so delete it yourself once nothing in it is needed",
        inventory.namespace
    ));
}

/// How far a Deployment is.
#[derive(Debug, PartialEq, Eq)]
enum DeploymentState {
    Ready,
    Progressing(String),
    /// Kubernetes gave up on the rollout.
    Stuck(String),
}

fn deployment_state(d: &Value) -> DeploymentState {
    let int = |v: &Value| v.as_i64().unwrap_or(0);
    let desired = d["spec"]["replicas"].as_i64().unwrap_or(1);
    let status = &d["status"];
    for c in status["conditions"].as_array().into_iter().flatten() {
        if c["type"] == "Progressing" && c["status"] == "False" {
            return DeploymentState::Stuck(format!(
                "stopped progressing: {}",
                c["message"].as_str().unwrap_or("no message")
            ));
        }
    }
    if int(&status["observedGeneration"]) < int(&d["metadata"]["generation"]) {
        return DeploymentState::Progressing("the new specification is not observed yet".into());
    }
    let updated = int(&status["updatedReplicas"]);
    let available = int(&status["availableReplicas"]);
    let total = int(&status["replicas"]);
    if updated >= desired && available >= desired && total <= desired {
        DeploymentState::Ready
    } else {
        DeploymentState::Progressing(format!(
            "{available} of {desired} replicas available, {updated} updated"
        ))
    }
}

/// A pod's last waiting or termination reason and message.
/// Whether `found` is `rendered` as the apply with ID `apply_id` applied it:
/// that apply's random ID, the same workload's labels, and fields managed by
/// openporch's field manager. Labels and the manager alone are no proof,
/// since anyone can set them; the ID is known only to that apply.
fn applied_by_us(found: &Value, rendered: &Value, apply_id: &str) -> bool {
    if apply_id.is_empty() || found["metadata"]["annotations"][APPLY_ID] != apply_id {
        return false;
    }
    let labels = |v: &Value, k: &str| v["metadata"]["labels"][k].clone();
    let same = [MANAGED_BY, APP_LABEL, ENV_LABEL, WORKLOAD_LABEL]
        .iter()
        .all(|k| !labels(rendered, k).is_null() && labels(found, k) == labels(rendered, k));
    let managed = found["metadata"]["managedFields"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|m| m["manager"] == super::client::FIELD_MANAGER);
    same && managed
}

/// The path listing the pods a Deployment selects.
fn pods_path(inventory: &Inventory, deployment: &Value) -> String {
    let selector = deployment["spec"]["selector"]["matchLabels"]
        .as_object()
        .map(|m| {
            m.iter()
                .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or_default()))
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default();
    format!(
        "/api/v1/namespaces/{}/pods?labelSelector={}",
        inventory.namespace,
        encode(&selector)
    )
}

/// The workload's pods that are not being deleted, as UIDs with restart
/// counts, when all of their containers run and are ready and there are at
/// least `desired` of them; otherwise why not.
fn ready_pods(pods: &Value, desired: u64) -> Result<String, String> {
    let mut seen = Vec::new();
    for p in pods["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["metadata"]["deletionTimestamp"].is_null())
    {
        let statuses = p["status"]["containerStatuses"].as_array();
        let ready = statuses.is_some_and(|cs| {
            !cs.is_empty()
                && cs
                    .iter()
                    .all(|c| c["ready"] == true && c["state"]["running"].is_object())
        });
        let name = p["metadata"]["name"].as_str().unwrap_or("?");
        if !ready {
            return Err(match pod_status(p) {
                Some(status) => format!("pod `{name}` is not ready: {status}"),
                None => format!("pod `{name}` is not ready"),
            });
        }
        let restarts: Vec<String> = statuses
            .into_iter()
            .flatten()
            .map(|c| c["restartCount"].as_i64().unwrap_or(0).to_string())
            .collect();
        seen.push(format!(
            "{}:{}",
            p["metadata"]["uid"].as_str().unwrap_or(name),
            restarts.join(",")
        ));
    }
    if (seen.len() as u64) < desired {
        return Err(format!(
            "{} of {desired} pods are running and ready",
            seen.len()
        ));
    }
    seen.sort();
    Ok(seen.join(" "))
}

/// The pod to explain a failure with, and its status: one that is not
/// ready when there is one, so a healthy replica listed first does not hide
/// a failing one.
fn failing_pod(pods: &Value) -> Option<(&Value, String)> {
    let items = pods["items"].as_array()?;
    let ready = |p: &Value| {
        p["status"]["conditions"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|c| c["type"] == "Ready" && c["status"] == "True")
    };
    items
        .iter()
        .filter(|p| !ready(p))
        .chain(items.iter().filter(|p| ready(p)))
        .find_map(|p| pod_status(p).map(|s| (p, s)))
}

fn pod_status(pod: &Value) -> Option<String> {
    for c in pod["status"]["containerStatuses"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let name = c["name"].as_str().unwrap_or("?");
        for (state, key) in [
            (&c["state"]["waiting"], "waiting"),
            (&c["lastState"]["terminated"], "terminated"),
            (&c["state"]["terminated"], "terminated"),
        ] {
            if let Some(reason) = state["reason"].as_str() {
                let message = state["message"].as_str().unwrap_or("");
                let exit = state["exitCode"]
                    .as_i64()
                    .map(|c| format!(" (exit code {c})"))
                    .unwrap_or_default();
                return Some(format!(
                    "container `{name}` {key}: {reason}{exit}{}",
                    if message.is_empty() {
                        String::new()
                    } else {
                        format!(": {message}")
                    }
                ));
            }
        }
    }
    let conditions = pod["status"]["conditions"].as_array()?;
    conditions
        .iter()
        .find(|c| c["status"] == "False" && c["message"].is_string())
        .map(|c| {
            format!(
                "{}: {}",
                c["reason"].as_str().unwrap_or("not ready"),
                c["message"].as_str().unwrap_or_default()
            )
        })
}

/// What a `put` changes.
struct Planned {
    actions: Vec<(Action, String)>,
    fingerprint: String,
}

/// The changes applying `rendered` into `namespace` makes, given the
/// inventory of the previous call. The fingerprint covers the actions and
/// the inventory they were planned against, never object contents, which
/// hold secret values.
fn changes(
    rendered: &Rendered,
    wanted: &[shared::Wanted],
    previous: Option<&Inventory>,
    namespace: &str,
) -> Planned {
    let mut actions = Vec::new();
    let here = previous.filter(|p| p.namespace == namespace);
    if here.is_none() {
        actions.push((Action::Create, format!("Namespace/{namespace}")));
    }
    for o in &rendered.objects {
        let kind = o["kind"].as_str().unwrap_or_default();
        let name = o["metadata"]["name"].as_str().unwrap_or_default();
        let known =
            here.is_some_and(|p| p.objects.iter().any(|k| k.kind == kind && k.name == name));
        let action = if known {
            Action::Update
        } else {
            Action::Create
        };
        actions.push((action, format!("{namespace}/{kind}/{name}")));
    }
    for w in wanted {
        let known = here.is_some_and(|p| p.shared.iter().any(|s| s.same(&w.entry)))
            || (!w.entry.namespaced
                && previous.is_some_and(|p| p.shared.iter().any(|s| s.same(&w.entry))));
        let action = if known {
            Action::Update
        } else {
            Action::Create
        };
        actions.push((action, w.entry.label(namespace)));
    }
    let mut left = Vec::new();
    let mut pending = previous;
    while let Some(p) = pending {
        left.push(p);
        pending = p.moved_from.as_deref();
    }
    for p in left {
        for o in &p.objects {
            let renders = p.namespace == namespace
                && rendered.objects.iter().any(|r| {
                    r["kind"].as_str() == Some(o.kind.as_str())
                        && r["metadata"]["name"].as_str() == Some(o.name.as_str())
                });
            if !renders {
                actions.push((
                    Action::Delete,
                    format!("{}/{}/{}", p.namespace, o.kind, o.name),
                ));
            }
        }
        // Released, and deleted unless another workload still uses it.
        for s in &p.shared {
            let stays = (p.namespace == namespace || !s.namespaced)
                && wanted.iter().any(|w| w.entry.same(s));
            if !stays {
                actions.push((Action::Delete, s.label(&p.namespace)));
            }
        }
    }
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(&(&actions, previous)).unwrap_or_default());
    let fingerprint = hash
        .finalize()
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect();
    Planned {
        actions,
        fingerprint,
    }
}

/// The workload's outputs: where it runs and, with a Service, its in-cluster
/// host and, for a TCP port, URL.
fn outputs(inputs: &Inputs, rendered: &Rendered, inventory: &Inventory) -> DriverOutputs {
    let mut values = Map::new();
    values.insert("namespace".into(), inventory.namespace.clone().into());
    if let Some(c) = &inputs.cluster {
        values.insert("cluster".into(), c.clone().into());
    }
    if let Some(svc) = rendered.objects.iter().find(|o| o["kind"] == "Service") {
        let name = svc["metadata"]["name"].as_str().unwrap_or_default();
        let host = format!("{name}.{}.svc.cluster.local", inventory.namespace);
        // An HTTP URL only for a TCP port; a UDP or SCTP one gets the host.
        let tcp = svc["spec"]["ports"].as_array().and_then(|ports| {
            ports
                .iter()
                .find(|p| matches!(p["protocol"].as_str(), None | Some("TCP")))
                .and_then(|p| p["port"].as_u64())
        });
        if let Some(port) = tcp {
            values.insert("url".into(), format!("http://{host}:{port}").into());
        }
        values.insert("host".into(), host.into());
    }
    let cluster = inputs.cluster.as_deref().unwrap_or(&inputs.access.server);
    DriverOutputs {
        values,
        footprint: Box::new(Footprint {
            external_ids: inventory
                .objects
                .iter()
                .map(|o| format!("{cluster}/{}/{}/{}", inventory.namespace, o.kind, o.name))
                .chain(
                    inventory
                        .shared
                        .iter()
                        .map(|s| format!("{cluster}/{}", s.label(&inventory.namespace))),
                )
                .collect(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Percent-encodes a label selector for a query string.
fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn dns_label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && s.ends_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

impl Driver for KubernetesWorkload {
    fn info(&self) -> &DriverInfo {
        &self.info
    }

    /// Previews from the rendered objects and the inventory, without calling
    /// the cluster: objects the inventory lacks are created, the others
    /// updated, and those the workload no longer renders deleted. A workload
    /// the driver cannot run is refused before anything changes.
    fn plan<'a>(&'a self, req: &'a DriverRequest) -> DriverFuture<'a, Plan> {
        Box::pin(async move {
            let inputs = Inputs::parse(req)?;
            let (rendered, shape, spec) = Self::render(req, &inputs.namespace, b"")?;
            readiness(&spec, &shape)?;
            let wanted = shared::wanted(req, &inputs, &rendered)?;
            let planned = changes(
                &rendered,
                &wanted,
                read_cookie(req)?.as_ref(),
                &inputs.namespace,
            );
            Ok(Plan::Actions {
                actions: planned.actions,
                fingerprint: planned.fingerprint,
            })
        })
    }

    fn put<'a>(&'a self, req: &'a DriverRequest) -> DriverFuture<'a, PutOutcome> {
        Box::pin(async move {
            let outcome = self.apply(req).await;
            // Finished: the outcome carries the cookie.
            self.in_flight_take(req);
            outcome
        })
    }

    /// A call stopped at its deadline is dropped; what it checkpointed comes
    /// back with the failure, so the next call knows what it did.
    fn cancel<'a>(&'a self, req: &'a DriverRequest) -> DriverFuture<'a, Observation> {
        Box::pin(async move {
            let error = DriverError::Transient {
                message: "stopped at the deadline".into(),
                retry_after: None,
            };
            Ok(Observation::Failed {
                error: error.with_cookie(self.in_flight_take(req)),
            })
        })
    }

    /// The Deployment's replicas and pods, or the CronJob's schedule and
    /// recent Jobs, read live from the cluster.
    fn status<'a>(&'a self, req: &'a DriverRequest) -> DriverFuture<'a, Value> {
        Box::pin(self.read_status(req))
    }

    fn get<'a>(&'a self, req: &'a DriverRequest) -> DriverFuture<'a, Observation> {
        Box::pin(async move {
            match self.observe(req).await {
                Err(e) if !e.is_retryable() => Ok(Observation::Failed { error: e }),
                other => other,
            }
        })
    }

    fn delete<'a>(&'a self, req: &'a DriverRequest) -> DriverFuture<'a, DeleteOutcome> {
        Box::pin(self.remove(req))
    }
}

#[cfg(test)]
#[path = "workload_tests.rs"]
mod tests;
