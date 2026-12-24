//! Pure rendering of a resolved openporch workload into Kubernetes manifests.
//!
//! [`render`] turns the document the `openporch/kubernetes` driver receives as
//! its resource inputs into a list of objects: a `Secret` and a `ConfigMap`
//! when the workload has secret or plain files and secret variables, then a
//! `Deployment` (or a `CronJob` for a workload with exactly one schedule and
//! nothing serving HTTP), and a `Service` when it exposes ports. Rendering
//! reads nothing from a cluster and has no defaults from an API server, so
//! the same input always renders the same objects. Applying them, waiting for
//! readiness and removing them are the driver's separate steps.
//!
//! Rendered `Secret`s hold secret values, so [`Rendered`]'s `Debug` shows only
//! the kinds and names of its objects.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use indexmap::IndexMap;
use openporch_core::workload::{
    Container, ExecProbe, HttpProbe, Probe, Quantities, ScheduleTrigger, Service, Trigger,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// The label every object openporch applies carries, with value `openporch`.
pub const MANAGED_BY: &str = "app.kubernetes.io/managed-by";
/// The application the object belongs to.
pub const APP_LABEL: &str = "openporch.dev/app";
/// The environment the object belongs to.
pub const ENV_LABEL: &str = "openporch.dev/env";
/// The workload the object belongs to.
pub const WORKLOAD_LABEL: &str = "openporch.dev/workload";
/// The deployment that last applied the object.
pub const DEPLOYMENT_LABEL: &str = "openporch.dev/deployment";
/// A hash of the workload's configuration and secrets on the pod template,
/// so pods restart when either changes.
pub const CONFIG_HASH: &str = "openporch.dev/config-hash";

/// Label and annotation prefixes a workload's target fragment may not set.
const RESERVED_PREFIXES: [&str; 3] = ["openporch.dev/", "app.kubernetes.io/", "kubernetes.io/"];

/// Pod fields `${pod.<path>}` may name, as Kubernetes allows them in a
/// field reference.
const POD_FIELDS: [&str; 10] = [
    "metadata.name",
    "metadata.namespace",
    "metadata.uid",
    "spec.nodeName",
    "spec.serviceAccountName",
    "status.hostIP",
    "status.hostIPs",
    "status.podIP",
    "status.podIPs",
    "metadata.labels",
];

/// Why a workload cannot be rendered. Messages never contain secret values.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct RenderError(pub String);

fn err<T>(message: impl Into<String>) -> Result<T, RenderError> {
    Err(RenderError(message.into()))
}

/// A manifest a resource in the graph returned, to merge into the workload's
/// pod template: `container` data is merged into every container, `volume`
/// data is added to the pod's volumes, and `pod` data is merged into the pod
/// spec, such as a `serviceAccountName`. Resources are defined by
/// administrators, so their patches are trusted like their definitions.
#[derive(Clone, PartialEq)]
pub struct PodPatch {
    /// `container`, `volume` or `pod`.
    pub location: String,
    /// The fragment.
    pub data: Value,
}

impl fmt::Debug for PodPatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PodPatch")
            .field("location", &self.location)
            .finish_non_exhaustive()
    }
}

/// What to render. `spec` holds secret values, so `Debug` shows only
/// where the objects go.
#[derive(Clone, Copy)]
pub struct Input<'a> {
    /// The application ID.
    pub app: &'a str,
    /// The environment ID.
    pub env: &'a str,
    /// The workload ID, which names the objects.
    pub workload: &'a str,
    /// The namespace the objects go into.
    pub namespace: &'a str,
    /// The deployment applying the objects, recorded as a label on them but
    /// not on the pod template, so a deployment that changes nothing restarts
    /// nothing.
    pub deployment: Option<&'a str>,
    /// The resolved workload document: the `spec` the driver received, with
    /// secret values in place.
    pub spec: &'a Value,
    /// The paths in `spec` of values that resolved from secrets, such as
    /// `["containers", "main", "variables", "DB_PASSWORD"]`.
    pub secret_paths: &'a [Vec<String>],
    /// Fragments from resources to merge into the pod template.
    pub patches: &'a [PodPatch],
    /// A secret, random key for the pod template's configuration hash, kept
    /// by the caller so the hash stays the same while nothing changes. Keyed,
    /// the hash in pod metadata does not let anyone test guesses of a secret.
    pub hash_key: &'a [u8],
}

impl fmt::Debug for Input<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Input")
            .field("app", &self.app)
            .field("env", &self.env)
            .field("workload", &self.workload)
            .field("namespace", &self.namespace)
            .field("deployment", &self.deployment)
            .field("patches", &self.patches)
            .finish_non_exhaustive()
    }
}

/// The rendered objects, in the order they are applied.
#[derive(Clone, PartialEq)]
pub struct Rendered {
    /// The objects, each with `apiVersion`, `kind` and `metadata.name`.
    pub objects: Vec<Value>,
}

impl fmt::Debug for Rendered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.objects.iter().map(|o| {
                format!(
                    "{}/{}",
                    o["kind"].as_str().unwrap_or("?"),
                    o["metadata"]["name"].as_str().unwrap_or("?")
                )
            }))
            .finish()
    }
}

/// What runs the workload's containers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shape {
    /// A long-running Deployment.
    Deployment,
    /// A CronJob on the one schedule.
    CronJob {
        cron: String,
        timezone: Option<String>,
    },
}

/// The parts of the resolved document the renderer reads. Other keys, such
/// as `deploy` and `annotations`, belong to the driver.
#[derive(Debug, Deserialize)]
struct Spec {
    #[serde(default)]
    containers: Option<IndexMap<String, Container>>,
    #[serde(default)]
    function: Option<Value>,
    #[serde(default)]
    service: Option<Service>,
    #[serde(default)]
    triggers: IndexMap<String, Trigger>,
    #[serde(default)]
    target: Option<Map<String, Value>>,
}

/// The `target.kubernetes` fragment a workload may set.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    #[serde(default)]
    replicas: Option<u32>,
    #[serde(default)]
    pod: PodTarget,
    #[serde(default)]
    service: ServiceTarget,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PodTarget {
    #[serde(default)]
    annotations: BTreeMap<String, String>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default, rename = "nodeSelector")]
    node_selector: BTreeMap<String, String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServiceTarget {
    #[serde(default, rename = "type")]
    ty: Option<String>,
    #[serde(default)]
    annotations: BTreeMap<String, String>,
}

/// Checks that the Kubernetes driver can run the workload, without
/// rendering it: containers only, triggers it supports and a valid
/// `target.kubernetes` fragment. Returns what runs it.
pub fn preflight(spec: &Value) -> Result<Shape, RenderError> {
    let spec = parse(spec)?;
    target(&spec)?;
    shape(&spec, true)
}

/// The checks of [`preflight`] that hold whatever the workload's
/// placeholders (`${...}`) resolve to, for a workload not resolved yet. What
/// depends on a placeholder's value is left to [`preflight`] once resolved.
pub fn preflight_unresolved(spec: &Value) -> Result<(), RenderError> {
    if !unresolved(spec) {
        preflight(spec)?;
        return render_check(spec);
    }
    // What fails to parse only because of a placeholder is set aside, and
    // the rest is still checked.
    let Some((pruned, mut used)) = without_placeholder_errors::<Spec>(spec) else {
        return parse(spec).map(|_| ());
    };
    let mut spec = parse(&pruned)?;
    if let Some(t) = spec.target.as_mut()
        && let Some(fragment) = t.get_mut("kubernetes")
    {
        // Keys and values that come from placeholders are checked once
        // resolved; the rest of the fragment now.
        strip_placeholders(fragment);
    }
    target(&spec)?;
    shape(&spec, false)?;
    // Rendering stops at its first error. One quoting a placeholder waits
    // for its value: a stand-in value that passes that check takes its
    // place, so the checks after it still run. When no stand-in passes, the
    // rest waits too.
    // The Kubernetes fragment's placeholders were set aside above, so its
    // checks do not stop the render checks of everything else.
    let mut spec = pruned;
    if let Some(fragment) = spec.pointer_mut("/target/kubernetes") {
        strip_placeholders(fragment);
    }
    for n in 1..=MAX_STAND_INS {
        let e = match render_check(&spec) {
            Ok(()) => return Ok(()),
            // An error about a stand-in is about the placeholder it stands
            // for, which waits for its value.
            Err(e) if used.iter().any(|u| mentions(&e.0, u)) => return Ok(()),
            Err(e) if !e.0.contains("${") => return Err(e),
            Err(e) => e,
        };
        let Some(placeholder) = quoted_placeholder(&e.0) else {
            return Ok(());
        };
        let mut passed = None;
        for stand_in in stand_ins(n) {
            let mut tried = spec.clone();
            // Placeholders resolve only in values: one in a key stays as
            // written, so the error is the spec's.
            if !replace_strings(&mut tried, &placeholder, &stand_in) {
                return Err(e);
            }
            match render_check(&tried) {
                Ok(()) => return Ok(()),
                Err(next) if next.0 != e.0 && !mentions(&next.0, &stand_in) => {
                    passed = Some(tried);
                    used.push(stand_in);
                    break;
                }
                Err(_) => {}
            }
        }
        match passed {
            Some(next) => spec = next,
            None => return Ok(()),
        }
    }
    Ok(())
}

/// What only rendering checks (ports, probes, names, files), with stand-ins
/// for what the run supplies.
fn render_check(spec: &Value) -> Result<(), RenderError> {
    render(&Input {
        app: "app",
        env: "env",
        workload: "workload",
        namespace: "preflight",
        deployment: None,
        spec,
        secret_paths: &[],
        patches: &[],
        hash_key: b"preflight",
    })
    .map(|_| ())
}

/// How many placeholders [`preflight_unresolved`] stands in for.
const MAX_STAND_INS: usize = 32;

/// Values to try for the `n`th placeholder that a render check stopped at:
/// a name, a path, a quantity, a schedule, a time zone, a file mode, a
/// number, a boolean, a port protocol and a probe scheme (every set of
/// values rendering checks outside the Kubernetes fragment). Names and paths
/// differ by `n`, so two placeholders never stand in as the same name.
fn stand_ins(n: usize) -> [String; 10] {
    [
        format!("standin{n}"),
        format!("/standin{n}"),
        "1m".to_owned(),
        "* * * * *".to_owned(),
        "Etc/UTC".to_owned(),
        "0644".to_owned(),
        format!("{}", 1000 + n),
        "true".to_owned(),
        "TCP".to_owned(),
        "HTTP".to_owned(),
    ]
}

/// Whether an error message is about `stand_in` rather than the spec.
fn mentions(message: &str, stand_in: &str) -> bool {
    message.contains(&format!("`{stand_in}`")) || (stand_in.len() > 4 && message.contains(stand_in))
}

/// The first `${...}` an error message quotes.
fn quoted_placeholder(message: &str) -> Option<String> {
    let start = message.find("${")?;
    let end = message[start..].find('}')?;
    Some(message[start..=start + end].to_owned())
}

/// Replaces `placeholder` with `with` in every string value, keeping the
/// text around it. Returns whether any was replaced.
fn replace_strings(v: &mut Value, placeholder: &str, with: &str) -> bool {
    match v {
        Value::String(s) if s.contains(placeholder) => {
            *s = s.replace(placeholder, with);
            true
        }
        Value::Array(items) => {
            items
                .iter_mut()
                .map(|i| replace_strings(i, placeholder, with))
                .filter(|replaced| *replaced)
                .count()
                > 0
        }
        Value::Object(map) => {
            map.values_mut()
                .map(|i| replace_strings(i, placeholder, with))
                .filter(|replaced| *replaced)
                .count()
                > 0
        }
        _ => false,
    }
}

fn unresolved(v: &Value) -> bool {
    v.to_string().contains("${")
}

/// `v` parsing as a `T` despite values that hold placeholders where a
/// number or boolean goes (a port written as `${values.port}`): each is
/// replaced by a stand-in number or `true` when that parses, so the fields
/// beside it are still checked, and removed otherwise, with any required
/// field such a removal left missing. Also returns the stand-ins used.
/// `None` when it fails to parse for another reason.
fn without_placeholder_errors<T: serde::de::DeserializeOwned>(
    v: &Value,
) -> Option<(Value, Vec<String>)> {
    let fails_at = |v: &Value| {
        serde_path_to_error::deserialize::<_, T>(v.clone())
            .err()
            .map(|e| e.path().to_string())
    };
    let mut current = v.clone();
    let mut removed: Vec<Vec<Step>> = Vec::new();
    let mut used = Vec::new();
    for n in 0..256 {
        let Err(e) = serde_path_to_error::deserialize::<_, T>(current.clone()) else {
            return Some((current, used));
        };
        // The innermost value the error's path reaches.
        let mut path = Vec::new();
        let mut at = &current;
        for segment in e.path().iter() {
            let step = match segment {
                serde_path_to_error::Segment::Map { key } => Step::Key(key.clone()),
                serde_path_to_error::Segment::Seq { index } => Step::Index(*index),
                _ => break,
            };
            match step.get(at) {
                Some(n) => {
                    at = n;
                    path.push(step);
                }
                None => break,
            }
        }
        let below_removed = removed.iter().any(|r| r.starts_with(&path));
        if path.is_empty() || !(unresolved(at) || below_removed) {
            return None;
        }
        if at.as_str().is_some_and(|s| s.contains("${")) {
            let failed = e.path().to_string();
            let stood_in = [Value::from(20000 + n), Value::from(true)]
                .into_iter()
                .find_map(|stand_in| {
                    let mut tried = current.clone();
                    set_at(&mut tried, &path, stand_in.clone());
                    (fails_at(&tried).as_deref() != Some(failed.as_str()))
                        .then_some((tried, stand_in))
                });
            if let Some((tried, stand_in)) = stood_in {
                current = tried;
                used.push(stand_in.to_string());
                continue;
            }
        }
        remove_at(&mut current, &path);
        removed.push(path);
    }
    None
}

/// One step of a path into a JSON document.
#[derive(Debug, Clone, PartialEq)]
enum Step {
    Key(String),
    Index(usize),
}

impl Step {
    fn get<'v>(&self, v: &'v Value) -> Option<&'v Value> {
        match self {
            Step::Key(k) => v.get(k),
            Step::Index(i) => v.get(i),
        }
    }
}

fn set_at(v: &mut Value, path: &[Step], value: Value) {
    let mut at = v;
    for step in path {
        let next = match step {
            Step::Key(k) => at.get_mut(k),
            Step::Index(i) => at.get_mut(*i),
        };
        match next {
            Some(n) => at = n,
            None => return,
        }
    }
    *at = value;
}

fn remove_at(v: &mut Value, path: &[Step]) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let mut at = v;
    for step in parents {
        let next = match step {
            Step::Key(k) => at.get_mut(k),
            Step::Index(i) => at.get_mut(*i),
        };
        match next {
            Some(n) => at = n,
            None => return,
        }
    }
    match (last, at) {
        (Step::Key(k), Value::Object(m)) => {
            m.remove(k);
        }
        (Step::Index(i), Value::Array(a)) if *i < a.len() => {
            a.remove(*i);
        }
        _ => {}
    }
}

/// Removes every map entry whose key or value holds a placeholder.
fn strip_placeholders(v: &mut Value) {
    match v {
        Value::Object(m) => {
            m.retain(|k, v| !k.contains("${") && (v.is_object() || !unresolved(v)));
            for v in m.values_mut() {
                strip_placeholders(v);
            }
        }
        Value::Array(a) => {
            a.retain(|v| !unresolved(v) || v.is_object());
            for v in a {
                strip_placeholders(v);
            }
        }
        _ => {}
    }
}

const NOT_VALID: &str = "the workload document is not valid";

fn parse(spec: &Value) -> Result<Spec, RenderError> {
    let spec: Spec = serde_json::from_value(spec.clone())
        .map_err(|e| RenderError(format!("{NOT_VALID}: {e}")))?;
    if spec.function.as_ref().is_some_and(|f| !f.is_null()) {
        return err(
            "the Kubernetes driver supports container workloads only; this workload is a \
             function, so give it a class whose definition targets functions",
        );
    }
    match &spec.containers {
        Some(c) if !c.is_empty() => Ok(spec),
        _ => err("the workload has no containers"),
    }
}

/// `resolved` is false while placeholders may still stand in strings, whose
/// values are then not checked.
fn shape(spec: &Spec, resolved: bool) -> Result<Shape, RenderError> {
    let mut schedules: Vec<(&String, &ScheduleTrigger)> = Vec::new();
    let mut http = false;
    for (name, t) in &spec.triggers {
        match t {
            Trigger::Schedule(s) => schedules.push((name, s)),
            Trigger::Http(_) => http = true,
            other => {
                return err(format!(
                    "trigger `{name}` is a {} trigger, which the Kubernetes driver does not \
                     support; it runs containers and schedules only",
                    other.kind()
                ));
            }
        }
    }
    let serves = http || spec.service.as_ref().is_some_and(|s| !s.ports.is_empty());
    match schedules.as_slice() {
        [] => Ok(Shape::Deployment),
        [(name, s)] if !serves => {
            if s.input.is_some() {
                return err(format!(
                    "schedule `{name}` has an `input`, which the Kubernetes driver cannot pass \
                     to a container; use variables instead"
                ));
            }
            let known = |v: &str| resolved || !v.contains("${");
            if known(&s.cron)
                && let Err(why) = cron_schedule(&s.cron)
            {
                return err(format!(
                    "schedule `{name}` has cron `{}`, which Kubernetes does not accept: {why}",
                    s.cron
                ));
            }
            if let Some(tz) = &s.timezone
                && known(tz)
                && !time_zone(tz)
            {
                return err(format!(
                    "schedule `{name}` has time zone `{tz}`, which is not an IANA time zone \
                     name such as `Europe/Oslo` or `UTC`"
                ));
            }
            Ok(Shape::CronJob {
                cron: s.cron.clone(),
                timezone: s.timezone.clone(),
            })
        }
        [_] => err(
            "the workload has a schedule and also serves HTTP; the Kubernetes driver runs a \
             workload either as a Deployment or as a CronJob, so split it into two workloads",
        ),
        _ => err(format!(
            "the workload has {} schedules; the Kubernetes driver runs one schedule per \
             workload, so split it into one workload per schedule",
            schedules.len()
        )),
    }
}

fn target(spec: &Spec) -> Result<Target, RenderError> {
    let Some(fragment) = spec.target.as_ref().and_then(|t| t.get("kubernetes")) else {
        return Ok(Target::default());
    };
    let t: Target = serde_json::from_value(fragment.clone()).map_err(|e| {
        RenderError(format!(
            "`target.kubernetes` is not valid: {e}; it may set `replicas`, \
             `pod.annotations`, `pod.labels`, `pod.nodeSelector`, `service.type` and \
             `service.annotations`"
        ))
    })?;
    for (what, map) in [
        ("pod.annotations", &t.pod.annotations),
        ("pod.labels", &t.pod.labels),
        ("service.annotations", &t.service.annotations),
    ] {
        for key in map.keys() {
            if RESERVED_PREFIXES.iter().any(|p| key.starts_with(p)) {
                return err(format!(
                    "`target.kubernetes.{what}` may not set `{key}`: openporch and Kubernetes \
                     own that prefix"
                ));
            }
            if !qualified_name(key) {
                return err(format!(
                    "`target.kubernetes.{what}` key `{key}` is not a valid Kubernetes key"
                ));
            }
        }
    }
    for (key, value) in &t.pod.node_selector {
        if !qualified_name(key) {
            return err(format!(
                "`target.kubernetes.pod.nodeSelector` key `{key}` is not a valid Kubernetes label \
                 key"
            ));
        }
        if !label_value(value) {
            return err(format!(
                "`target.kubernetes.pod.nodeSelector.{key}` value `{value}` is not a valid label \
                 value"
            ));
        }
    }
    for (key, value) in &t.pod.labels {
        if !label_value(value) {
            return err(format!(
                "`target.kubernetes.pod.labels.{key}` value `{value}` is not a valid label value"
            ));
        }
    }
    if let Some(ty) = &t.service.ty
        && !matches!(ty.as_str(), "ClusterIP" | "NodePort" | "LoadBalancer")
    {
        return err(format!(
            "`target.kubernetes.service.type` `{ty}` is not supported; use ClusterIP, NodePort \
             or LoadBalancer"
        ));
    }
    Ok(t)
}

/// Renders the workload.
pub fn render(input: &Input<'_>) -> Result<Rendered, RenderError> {
    if !dns_label(input.workload) {
        return err(format!(
            "workload `{}` is not a valid Kubernetes name: lowercase letters, digits and `-`, \
             up to 63 characters",
            input.workload
        ));
    }
    // Secrets reach the cluster only through the Secret: as variables and
    // file content. Anywhere else they would be written in plain text.
    for p in input.secret_paths {
        let at: Vec<&str> = p.iter().map(String::as_str).collect();
        let kept = matches!(
            at.as_slice(),
            ["containers", _, "variables", _]
                | ["containers", _, "files", _, "content"]
                | ["containers", _, "command" | "args", ..]
        );
        if !kept {
            return err(format!(
                "`{}` resolves from a secret; the Kubernetes driver passes secrets only as \
                 container variables and file content, so it would be written in plain text",
                at.join(".")
            ));
        }
    }
    if let Some(at) = misplaced_pod_ref(input.spec, &mut Vec::new()) {
        return err(format!(
            "`{at}` uses a `${{pod.*}}` reference, which Kubernetes expands only in a \
             container's `command`, `args` and `variables`"
        ));
    }
    let spec = parse(input.spec)?;
    let target = target(&spec)?;
    let shape = shape(&spec, true)?;
    // The CronJob controller names each Job `<cronjob>-<11 characters>`.
    if matches!(shape, Shape::CronJob { .. }) && input.workload.len() > 52 {
        return err(format!(
            "workload `{}` runs on a schedule, so its name may have at most 52 characters, \
             the limit Kubernetes sets for CronJobs",
            input.workload
        ));
    }
    let secret_paths: BTreeSet<&[String]> = input.secret_paths.iter().map(Vec::as_slice).collect();
    let name = input.workload;

    let mut labels = Map::new();
    labels.insert(MANAGED_BY.into(), "openporch".into());
    labels.insert(APP_LABEL.into(), label(input.app));
    labels.insert(ENV_LABEL.into(), label(input.env));
    labels.insert(WORKLOAD_LABEL.into(), label(name));
    let selector = labels.clone();
    let mut object_labels = labels.clone();
    if let Some(d) = input.deployment {
        object_labels.insert(DEPLOYMENT_LABEL.into(), label(d));
    }
    let metadata =
        |name: &str| json!({"name": name, "namespace": input.namespace, "labels": object_labels});

    let mut data = Data::default();
    let containers = spec.containers.as_ref().expect("parse checked containers");
    let mut rendered_containers = Vec::new();
    for (cname, c) in containers {
        if !dns_label(cname) {
            return err(format!(
                "container `{cname}` is not a valid Kubernetes container name: lowercase \
                 letters, digits and `-`, up to 63 characters"
            ));
        }
        rendered_containers.push(container(name, cname, c, &secret_paths, &mut data)?);
    }

    let mut volumes = Vec::new();
    if !data.config_files.is_empty() {
        volumes.push(json!({
            "name": "openporch-files",
            "configMap": {"name": name, "items": data.config_items},
        }));
    }
    if !data.secret_files.is_empty() {
        volumes.push(json!({
            "name": "openporch-secret-files",
            "secret": {"secretName": name, "items": data.secret_items},
        }));
    }
    let mut pod_patches = Vec::new();
    for patch in input.patches {
        match patch.location.as_str() {
            "pod" => pod_patches.push(&patch.data),
            "container" => {
                for c in &mut rendered_containers {
                    merge(c, &patch.data);
                }
            }
            "volume" => volumes.push(patch.data.clone()),
            other => {
                return err(format!(
                    "a resource returned a manifest for `{other}`, which is not merged into \
                     the pod template"
                ));
            }
        }
    }

    let mut pod_annotations: Map<String, Value> = target
        .pod
        .annotations
        .iter()
        .map(|(k, v)| (k.clone(), v.clone().into()))
        .collect();
    if !data.is_empty() {
        pod_annotations.insert(CONFIG_HASH.into(), data.hash(input.hash_key).into());
    }
    let mut pod_labels = labels.clone();
    for (k, v) in &target.pod.labels {
        pod_labels.insert(k.clone(), v.clone().into());
    }
    let mut pod_spec = Map::new();
    pod_spec.insert("containers".into(), Value::Array(rendered_containers));
    if !volumes.is_empty() {
        pod_spec.insert("volumes".into(), Value::Array(volumes));
    }
    if !target.pod.node_selector.is_empty() {
        pod_spec.insert("nodeSelector".into(), json!(target.pod.node_selector));
    }
    let mut pod_spec = Value::Object(pod_spec);
    for patch in pod_patches {
        merge(&mut pod_spec, patch);
    }
    let mut template = json!({"metadata": {"labels": pod_labels}, "spec": pod_spec});
    if !pod_annotations.is_empty() {
        template["metadata"]["annotations"] = Value::Object(pod_annotations);
    }

    let mut objects = Vec::new();
    if !data.secret.is_empty() {
        objects.push(json!({
            "apiVersion": "v1", "kind": "Secret", "metadata": metadata(name),
            // `data`, not `stringData`, which server-side apply cannot
            // track field by field.
            "type": "Opaque", "data": encoded(&data.secret),
        }));
    }
    if !data.config_files.is_empty() {
        objects.push(json!({
            "apiVersion": "v1", "kind": "ConfigMap", "metadata": metadata(name),
            "data": data.config_files,
        }));
    }
    match shape {
        Shape::Deployment => {
            objects.push(json!({
                "apiVersion": "apps/v1", "kind": "Deployment", "metadata": metadata(name),
                "spec": {
                    "replicas": target.replicas.unwrap_or(1),
                    "selector": {"matchLabels": selector},
                    "template": template,
                },
            }));
        }
        Shape::CronJob { cron, timezone } => {
            template["spec"]["restartPolicy"] = "OnFailure".into();
            let mut spec = json!({
                "schedule": cron,
                "concurrencyPolicy": "Forbid",
                "suspend": false,
                "jobTemplate": {"metadata": {"labels": labels}, "spec": {"template": template}},
            });
            // Workload schedules are UTC unless they say otherwise; without
            // a time zone Kubernetes would use the controller manager's.
            spec["timeZone"] = timezone.as_deref().unwrap_or("Etc/UTC").into();
            objects.push(json!({
                "apiVersion": "batch/v1", "kind": "CronJob", "metadata": metadata(name),
                "spec": spec,
            }));
        }
    }
    if let Some(service) = &spec.service
        && !service.ports.is_empty()
    {
        let many = service.ports.len() > 1;
        let mut ports = Vec::new();
        for (pname, p) in &service.ports {
            let protocol = p.protocol.clone().unwrap_or_else(|| "TCP".into());
            if !matches!(protocol.as_str(), "TCP" | "UDP") {
                return err(format!(
                    "port `{pname}` has protocol `{protocol}`; use TCP or UDP"
                ));
            }
            if p.port == 0 || p.target_port == Some(0) {
                return err(format!(
                    "port `{pname}` must have a `port` and `targetPort` from 1 to 65535"
                ));
            }
            let mut port = json!({
                "port": p.port,
                "targetPort": p.target_port.unwrap_or(p.port),
                "protocol": protocol,
            });
            if port_name(pname) {
                port["name"] = pname.clone().into();
            } else if many {
                return err(format!(
                    "port `{pname}` is not a valid Kubernetes port name (lowercase letters, \
                     digits and `-`, up to 15 characters), which a service with several ports \
                     needs"
                ));
            }
            ports.push(port);
        }
        let mut svc_meta = metadata(name);
        if !target.service.annotations.is_empty() {
            svc_meta["annotations"] = json!(target.service.annotations);
        }
        objects.push(json!({
            "apiVersion": "v1", "kind": "Service", "metadata": svc_meta,
            "spec": {
                "type": target.service.ty.as_deref().unwrap_or("ClusterIP"),
                "selector": selector,
                "ports": ports,
            },
        }));
    }
    Ok(Rendered { objects })
}

/// The workload's Secret and ConfigMap contents.
#[derive(Default)]
struct Data {
    /// Secret keys: secret variables and secret files.
    secret: Map<String, Value>,
    /// Secret file keys, also in `secret`.
    secret_files: BTreeSet<String>,
    secret_items: Vec<Value>,
    /// ConfigMap keys: plain files.
    config_files: Map<String, Value>,
    config_items: Vec<Value>,
}

impl Data {
    fn is_empty(&self) -> bool {
        self.secret.is_empty() && self.config_files.is_empty()
    }

    /// A keyed hash (HMAC-SHA256) over every key and value, so the pod
    /// template changes when any of them does.
    fn hash(&self, key: &[u8]) -> String {
        let mut h =
            ring::hmac::Context::with_key(&ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key));
        for (section, map) in [("secret", &self.secret), ("config", &self.config_files)] {
            for (k, v) in map {
                h.update(section.as_bytes());
                h.update(&[0]);
                h.update(k.as_bytes());
                h.update(&[0]);
                h.update(v.as_str().unwrap_or_default().as_bytes());
                h.update(&[0]);
            }
        }
        let digest = h.sign();
        digest.as_ref()[..16]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

/// Renders one container.
fn container(
    workload: &str,
    cname: &str,
    c: &Container,
    secret_paths: &BTreeSet<&[String]>,
    data: &mut Data,
) -> Result<Value, RenderError> {
    let path = |rest: &[&str]| -> Vec<String> {
        ["containers", cname]
            .iter()
            .chain(rest)
            .map(|s| (*s).to_owned())
            .collect()
    };
    let is_secret = |p: &[String]| secret_paths.contains(p);

    if c.image.is_empty() || c.image == "." {
        return err(format!(
            "container `{cname}` has no image; supply one when deploying"
        ));
    }
    let mut out = Map::new();
    out.insert("name".into(), cname.into());
    out.insert("image".into(), c.image.clone().into());

    let mut pod_refs = PodRefs::default();
    for (key, list) in [("command", &c.command), ("args", &c.args)] {
        if let Some(list) = list {
            let mut items = Vec::new();
            for (i, item) in list.iter().enumerate() {
                if is_secret(&path(&[key, &i.to_string()])) {
                    return err(format!(
                        "container `{cname}` `{key}` uses a secret; pass secrets as variables, \
                         which reach the container through a Secret"
                    ));
                }
                items.push(Value::String(
                    pod_refs.expand(item, &format!("{cname} {key}"))?,
                ));
            }
            out.insert(key.into(), Value::Array(items));
        }
    }

    let mut env = Vec::new();
    for (var, value) in &c.variables {
        if !env_name(var) {
            return err(format!(
                "variable `{var}` of container `{cname}` is not a valid environment variable name"
            ));
        }
        if var.starts_with(POD_REF_PREFIX) {
            return err(format!(
                "variable `{var}` of container `{cname}` uses the prefix `{POD_REF_PREFIX}`, \
                 which openporch reserves for `${{pod.*}}` references"
            ));
        }
        if is_secret(&path(&["variables", var])) {
            // A Secret's value reaches the container unexpanded, and putting
            // it in the Deployment to expand would expose the secret.
            if value.contains("${pod.") {
                return err(format!(
                    "variable `{var}` of container `{cname}` combines a secret with a \
                     `${{pod.*}}` reference, which Kubernetes cannot expand inside a Secret; \
                     pass the pod field in a variable of its own"
                ));
            }
            let key = data_key(cname, "env", var, data.secret.len());
            data.secret.insert(key.clone(), value.clone().into());
            env.push(json!({
                "name": var,
                "valueFrom": {"secretKeyRef": {"name": workload, "key": key}},
            }));
        } else if let Some(field) = whole_pod_ref(value)? {
            env.push(json!({"name": var, "valueFrom": {"fieldRef": {"fieldPath": field}}}));
        } else {
            env.push(json!({"name": var, "value": pod_refs.expand(value, &format!("variable `{var}`"))?}));
        }
    }
    // Variables a value refers to come first, so Kubernetes expands them.
    let mut all_env = pod_refs.env();
    all_env.extend(env);
    if !all_env.is_empty() {
        out.insert("env".into(), Value::Array(all_env));
    }

    let mut mounts = Vec::new();
    for (i, (target, file)) in c.files.iter().enumerate() {
        if !target.starts_with('/') || target.split('/').any(|s| s == "..") {
            return err(format!(
                "file `{target}` of container `{cname}` must be an absolute path without `..`"
            ));
        }
        let Some(content) = &file.content else {
            return err(format!(
                "file `{target}` of container `{cname}` has no content; files from `source` \
                 must be read into `content` before deploying"
            ));
        };
        // Kubernetes expands nothing in mounted files, so a pod reference
        // would reach the container as literal text.
        if file.no_expand != Some(true) && content.contains("${pod.") {
            return err(format!(
                "file `{target}` of container `{cname}` uses a `${{pod.*}}` reference, which \
                 Kubernetes cannot expand inside a file; pass the pod field in a variable, or \
                 set `noExpand: true` to keep the text as written"
            ));
        }
        let mode = match &file.mode {
            Some(m) => Some(
                u32::from_str_radix(m.trim_start_matches("0o"), 8).map_err(|_| {
                    RenderError(format!(
                        "file `{target}` of container `{cname}` has mode `{m}`, which is not octal"
                    ))
                })?,
            ),
            None => None,
        };
        if mode.is_some_and(|m| m > 0o777) {
            return err(format!(
                "file `{target}` of container `{cname}` has a mode above 0777"
            ));
        }
        let item = |key: &str| {
            let mut item = json!({"key": key, "path": key});
            if let Some(m) = mode {
                item["mode"] = m.into();
            }
            item
        };
        let secret = is_secret(&path(&["files", target, "content"]));
        if secret {
            let key = data_key(cname, "file", &i.to_string(), 0);
            data.secret.insert(key.clone(), content.clone().into());
            data.secret_files.insert(key.clone());
            data.secret_items.push(item(&key));
            mounts.push(json!({"name": "openporch-secret-files", "mountPath": target, "subPath": key, "readOnly": true}));
        } else {
            let key = data_key(cname, "file", &i.to_string(), 0);
            data.config_files
                .insert(key.clone(), content.clone().into());
            data.config_items.push(item(&key));
            mounts.push(json!({"name": "openporch-files", "mountPath": target, "subPath": key, "readOnly": true}));
        }
    }
    if !mounts.is_empty() {
        out.insert("volumeMounts".into(), Value::Array(mounts));
    }

    if let Some(r) = &c.resources {
        let mut res = Map::new();
        for (key, q) in [("limits", &r.limits), ("requests", &r.requests)] {
            if let Some(q) = q {
                let q = quantities(cname, q)?;
                if !q.is_empty() {
                    res.insert(key.into(), Value::Object(q));
                }
            }
        }
        if !res.is_empty() {
            out.insert("resources".into(), Value::Object(res));
        }
    }
    for (key, probe) in [
        ("livenessProbe", &c.liveness_probe),
        ("readinessProbe", &c.readiness_probe),
    ] {
        if let Some(p) = probe {
            out.insert(key.into(), self::probe(cname, key, p)?);
        }
    }
    Ok(Value::Object(out))
}

fn quantities(cname: &str, q: &Quantities) -> Result<Map<String, Value>, RenderError> {
    let mut out = Map::new();
    for (key, v) in [("cpu", &q.cpu), ("memory", &q.memory)] {
        if let Some(v) = v {
            if !openporch_core::workload::is_quantity(v) {
                return err(format!(
                    "container `{cname}` {key} `{v}` is not a Kubernetes quantity"
                ));
            }
            out.insert(key.into(), v.clone().into());
        }
    }
    Ok(out)
}

fn probe(cname: &str, key: &str, p: &Probe) -> Result<Value, RenderError> {
    match (&p.http_get, &p.exec) {
        (
            Some(HttpProbe {
                scheme,
                host,
                path,
                port,
                http_headers,
            }),
            None,
        ) => {
            if *port == 0 {
                return err(format!(
                    "container `{cname}` {key} port must be from 1 to 65535"
                ));
            }
            let mut get = json!({"path": path, "port": port});
            if let Some(s) = scheme {
                if !matches!(s.as_str(), "HTTP" | "HTTPS") {
                    return err(format!(
                        "container `{cname}` {key} scheme `{s}` is not HTTP or HTTPS"
                    ));
                }
                get["scheme"] = s.clone().into();
            }
            if let Some(h) = host {
                get["host"] = h.clone().into();
            }
            if !http_headers.is_empty() {
                get["httpHeaders"] = http_headers
                    .iter()
                    .map(|h| json!({"name": h.name, "value": h.value}))
                    .collect();
            }
            Ok(json!({"httpGet": get}))
        }
        (None, Some(ExecProbe { command })) if !command.is_empty() => {
            Ok(json!({"exec": {"command": command}}))
        }
        _ => err(format!(
            "container `{cname}` {key} needs exactly one of `httpGet` and `exec`"
        )),
    }
}

/// The prefix of the variables that carry `${pod.*}` references inside
/// longer values.
const POD_REF_PREFIX: &str = "OPENPORCH_POD_";

/// Field references a container's values use, each through a variable
/// Kubernetes expands as `$(NAME)`.
#[derive(Default)]
struct PodRefs {
    fields: Vec<String>,
}

impl PodRefs {
    fn var(i: usize) -> String {
        format!("{POD_REF_PREFIX}{i}")
    }

    /// `value` with each `${pod.<path>}` replaced by `$(OPENPORCH_POD_<n>)`
    /// and any other `$(` escaped as `$$(`, so Kubernetes expands only ours.
    fn expand(&mut self, value: &str, what: &str) -> Result<String, RenderError> {
        let mut out = String::new();
        let mut rest = value;
        while let Some(start) = rest.find("${pod.") {
            out.push_str(&escape(&rest[..start]));
            let Some(len) = rest[start..].find('}') else {
                return err(format!("{what} has an unterminated `${{pod.` reference"));
            };
            let field = pod_field(&rest[start + 6..start + len], what)?;
            let i = match self.fields.iter().position(|f| *f == field) {
                Some(i) => i,
                None => {
                    self.fields.push(field);
                    self.fields.len() - 1
                }
            };
            out.push_str(&format!("$({})", Self::var(i)));
            rest = &rest[start + len + 1..];
        }
        out.push_str(&escape(rest));
        Ok(out)
    }

    fn env(&self) -> Vec<Value> {
        self.fields
            .iter()
            .enumerate()
            .map(
                |(i, f)| json!({"name": Self::var(i), "valueFrom": {"fieldRef": {"fieldPath": f}}}),
            )
            .collect()
    }
}

/// Escapes `$(` so Kubernetes leaves it as written.
fn escape(s: &str) -> String {
    s.replace("$(", "$$(")
}

/// The field path of a value that is exactly one `${pod.<path>}`.
fn whole_pod_ref(value: &str) -> Result<Option<String>, RenderError> {
    match value
        .strip_prefix("${pod.")
        .and_then(|v| v.strip_suffix('}'))
    {
        Some(path) if !path.contains(['}', '$']) => pod_field(path, "a variable").map(Some),
        _ => Ok(None),
    }
}

/// Checks a `${pod.<path>}` path against the fields Kubernetes allows.
fn pod_field(path: &str, what: &str) -> Result<String, RenderError> {
    let ok = POD_FIELDS.contains(&path)
        || ["metadata.labels.", "metadata.annotations."]
            .iter()
            .any(|p| path.strip_prefix(p).is_some_and(qualified_name));
    if !ok || path == "metadata.labels" {
        return err(format!(
            "{what} uses `${{pod.{path}}}`, which is not a pod field Kubernetes can reference; \
             use metadata.name, metadata.namespace, metadata.uid, metadata.labels.<key>, \
             metadata.annotations.<key>, spec.nodeName, spec.serviceAccountName, status.hostIP \
             or status.podIP"
        ));
    }
    // Labels and annotations are addressed as `metadata.labels['<key>']`.
    for p in ["metadata.labels.", "metadata.annotations."] {
        if let Some(key) = path.strip_prefix(p) {
            return Ok(format!("{}['{key}']", &p[..p.len() - 1]));
        }
    }
    Ok(path.to_owned())
}

/// A Secret or ConfigMap key for a container's variable or file.
fn data_key(cname: &str, kind: &str, name: &str, fallback: usize) -> String {
    let key = format!("{cname}.{kind}.{name}");
    if key.len() <= 253
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        key
    } else {
        format!("{cname}.{kind}.{fallback}")
    }
}

/// Merges `patch` into `target`: objects key by key, arrays appended, other
/// values replaced.
fn merge(target: &mut Value, patch: &Value) {
    match (target, patch) {
        (Value::Object(t), Value::Object(p)) => {
            for (k, v) in p {
                match t.get_mut(k) {
                    Some(existing) => merge(existing, v),
                    None => {
                        t.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (Value::Array(t), Value::Array(p)) => t.extend(p.iter().cloned()),
        (t, p) => *t = p.clone(),
    }
}

/// A label value for `s`: itself when valid, otherwise a hash.
fn label(s: &str) -> Value {
    if label_value(s) {
        s.into()
    } else {
        let digest = Sha256::digest(s.as_bytes());
        let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
        format!("h-{hex}").into()
    }
}

/// The path of a string in `value` holding a `${pod.*}` reference where
/// Kubernetes cannot expand it: anywhere but a container's `command`,
/// `args`, `variables` and file `content`, whose checks explain more.
fn misplaced_pod_ref(value: &Value, at: &mut Vec<String>) -> Option<String> {
    match value {
        Value::String(s) if s.contains("${pod.") => {
            let p: Vec<&str> = at.iter().map(String::as_str).collect();
            let allowed = matches!(
                p.as_slice(),
                ["containers", _, "command" | "args", ..]
                    | ["containers", _, "variables", _]
                    | ["containers", _, "files", _, "content"]
            );
            (!allowed).then(|| at.join("."))
        }
        Value::Object(m) => m.iter().find_map(|(k, v)| {
            at.push(k.clone());
            let found = misplaced_pod_ref(v, at);
            at.pop();
            found
        }),
        Value::Array(items) => items.iter().enumerate().find_map(|(i, v)| {
            at.push(i.to_string());
            let found = misplaced_pod_ref(v, at);
            at.pop();
            found
        }),
        _ => None,
    }
}

/// Whether `tz` has the shape of an IANA time zone name (`UTC`,
/// `Europe/Oslo`, `America/Argentina/Buenos_Aires`, `Etc/GMT+2`). Which names
/// exist depends on the cluster's time zone database, which the API server
/// checks when the CronJob is applied.
fn time_zone(tz: &str) -> bool {
    !tz.is_empty()
        && tz.len() <= 64
        && !tz.starts_with('/')
        && !tz.ends_with('/')
        && tz.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part.starts_with(|c: char| c.is_ascii_alphabetic())
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+'))
        })
}

/// Checks a cron expression the way Kubernetes' CronJob controller parses
/// it: five fields (minute, hour, day of month, month, day of week) of `*`,
/// `?`, values, ranges, steps and lists, with month and weekday names, or a
/// macro such as `@daily`. Time zones go in `timezone`, not the expression.
fn cron_schedule(cron: &str) -> Result<(), String> {
    let cron = cron.trim();
    if cron.starts_with('@') {
        return match cron {
            "@yearly" | "@annually" | "@monthly" | "@weekly" | "@daily" | "@midnight"
            | "@hourly" => Ok(()),
            other => Err(format!("`{other}` is not a supported macro")),
        };
    }
    if cron.starts_with("TZ=") || cron.starts_with("CRON_TZ=") {
        return Err("set the time zone with `timezone`, not in the expression".into());
    }
    const MONTHS: [&str; 12] = [
        "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
    ];
    const DAYS: [&str; 7] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];
    let fields: Vec<&str> = cron.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(format!("it has {} fields, not 5", fields.len()));
    }
    let specs: [(&str, u32, u32, &[&str]); 5] = [
        ("minute", 0, 59, &[]),
        ("hour", 0, 23, &[]),
        ("day of month", 1, 31, &[]),
        ("month", 1, 12, &MONTHS),
        ("day of week", 0, 6, &DAYS),
    ];
    for (field, (what, min, max, names)) in fields.iter().zip(specs) {
        let value = |v: &str| -> Result<u32, String> {
            let n = match names.iter().position(|n| n.eq_ignore_ascii_case(v)) {
                Some(i) => i as u32 + min,
                None => v
                    .parse::<u32>()
                    .map_err(|_| format!("`{v}` is not a {what}"))?,
            };
            if n < min || n > max {
                return Err(format!("{what} `{v}` is not from {min} to {max}"));
            }
            Ok(n)
        };
        for part in field.split(',') {
            let (range, step) = match part.split_once('/') {
                Some((r, s)) => (r, Some(s)),
                None => (part, None),
            };
            if let Some(step) = step {
                match step.parse::<u32>() {
                    Ok(n) if n > 0 => {}
                    _ => return Err(format!("`{step}` is not a step for the {what}")),
                }
            }
            if range == "?" && !what.starts_with("day of") {
                return Err(format!("`?` may stand only for a day, not the {what}"));
            }
            if range == "*" || range == "?" {
                continue;
            }
            match range.split_once('-') {
                Some((a, b)) => {
                    if value(a)? > value(b)? {
                        return Err(format!("{what} range `{range}` runs backwards"));
                    }
                }
                None => {
                    value(range)?;
                }
            }
        }
    }
    Ok(())
}

/// Secret data, base64-encoded as a Secret's `data` holds it.
fn encoded(values: &Map<String, Value>) -> Map<String, Value> {
    use base64::Engine as _;
    values
        .iter()
        .map(|(k, v)| {
            let raw = v.as_str().map_or_else(|| v.to_string(), str::to_owned);
            (
                k.clone(),
                base64::engine::general_purpose::STANDARD.encode(raw).into(),
            )
        })
        .collect()
}

fn label_value(s: &str) -> bool {
    s.len() <= 63
        && (s.is_empty()
            || (s.starts_with(|c: char| c.is_ascii_alphanumeric())
                && s.ends_with(|c: char| c.is_ascii_alphanumeric())
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))))
}

/// An RFC 1123 label, as Kubernetes names most objects.
fn dns_label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && s.ends_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn port_name(s: &str) -> bool {
    s.len() <= 15 && dns_label(s) && s.chars().any(|c| c.is_ascii_lowercase())
}

fn env_name(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(|c: char| c.is_ascii_digit())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// A label or annotation key: an optional DNS-subdomain prefix and `/`, and a
/// name of up to 63 characters.
fn qualified_name(key: &str) -> bool {
    let (prefix, name) = match key.rsplit_once('/') {
        Some((p, n)) => (Some(p), n),
        None => (None, key),
    };
    let prefix_ok =
        prefix.is_none_or(|p| !p.is_empty() && p.len() <= 253 && p.split('.').all(dns_label));
    prefix_ok && label_value(name) && !name.is_empty()
}

#[cfg(test)]
mod tests;
