//! A workload's runtime status, read live from the cluster: a Deployment's
//! replicas and pods, or a CronJob's schedule and recent Jobs.

use super::{
    Inputs, KubernetesWorkload, answer, encode, invalid, pod_status, pods_path, read_cookie,
};
use crate::k8s::client::KubeClient;
use crate::{DriverError, DriverRequest};
use serde_json::{Value, json};

/// How many of a CronJob's Jobs the status lists, newest first.
const RECENT_JOBS: usize = 5;

impl KubernetesWorkload {
    /// The workload's status: for a Deployment, its desired, updated, ready
    /// and available replicas and each pod's phase; for a CronJob, its
    /// schedule, last schedule and success, and its recent Jobs' outcomes.
    pub(super) async fn read_status(&self, req: &DriverRequest) -> Result<Value, DriverError> {
        let Some(inventory) = read_cookie(req)? else {
            return Err(invalid("the workload has not been applied"));
        };
        let inputs = Inputs::parse(req)?;
        inventory.on(&inputs.access.server)?;
        let client = KubeClient::new(&inputs.access)?;
        let ns = &inventory.namespace;
        let Some(main) = inventory
            .objects
            .iter()
            .find(|o| o.kind == "Deployment" || o.kind == "CronJob")
        else {
            return Err(invalid(format!(
                "the workload has no Deployment or CronJob in namespace `{ns}`"
            )));
        };
        let kind = self
            .kinds
            .resolve(&client, &main.api_version, &main.kind)
            .await?;
        let res = client.get(&kind.object(ns, &main.name)).await?;
        let missing =
            || json!({"kind": main.kind, "name": main.name, "namespace": ns, "found": false});
        match res.status {
            200 if !main.uid.is_empty() && res.body["metadata"]["uid"] != main.uid.as_str() => {
                return Ok(missing());
            }
            200 => {}
            404 => return Ok(missing()),
            _ => {
                return Err(answer(
                    &client,
                    &format!("reading {} `{}`", main.kind, main.name),
                    &res,
                ));
            }
        }
        let object = res.body;
        if main.kind == "Deployment" {
            let pods = client.get(&pods_path(&inventory, &object)).await?;
            if pods.status != 200 {
                return Err(answer(&client, "listing the workload's pods", &pods));
            }
            Ok(deployment_status(ns, &object, &pods.body))
        } else {
            // The Jobs carry the labels of the CronJob's template; their
            // owner reference picks the CronJob's own among them.
            let selector = object["spec"]["jobTemplate"]["metadata"]["labels"]
                .as_object()
                .map(|m| {
                    m.iter()
                        .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or_default()))
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .unwrap_or_default();
            let jobs = client
                .get(&format!(
                    "/apis/batch/v1/namespaces/{ns}/jobs?labelSelector={}",
                    encode(&selector)
                ))
                .await?;
            if jobs.status != 200 {
                return Err(answer(&client, "listing the workload's Jobs", &jobs));
            }
            Ok(cron_job_status(ns, &object, &jobs.body))
        }
    }
}

fn count(v: &Value) -> u64 {
    v.as_u64().unwrap_or(0)
}

/// A Deployment's replicas and its pods.
pub(super) fn deployment_status(namespace: &str, d: &Value, pods: &Value) -> Value {
    let status = &d["status"];
    let pods: Vec<Value> = pods["items"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| {
            let ready = p["status"]["conditions"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|c| c["type"] == "Ready" && c["status"] == "True");
            let restarts: u64 = p["status"]["containerStatuses"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|c| count(&c["restartCount"]))
                .sum();
            let mut pod = json!({
                "name": p["metadata"]["name"],
                "phase": p["status"]["phase"].as_str().unwrap_or("Unknown"),
                "ready": ready,
                "restarts": restarts,
            });
            if !p["metadata"]["deletionTimestamp"].is_null() {
                pod["terminating"] = true.into();
            }
            if !ready && let Some(message) = pod_status(p) {
                pod["message"] = message.into();
            }
            pod
        })
        .collect();
    json!({
        "kind": "Deployment",
        "name": d["metadata"]["name"],
        "namespace": namespace,
        "found": true,
        "replicas": d["spec"]["replicas"].as_u64().unwrap_or(1),
        "updated": count(&status["updatedReplicas"]),
        "ready": count(&status["readyReplicas"]),
        "available": count(&status["availableReplicas"]),
        "pods": pods,
    })
}

/// A CronJob's schedule and its most recent Jobs, newest first.
pub(super) fn cron_job_status(namespace: &str, c: &Value, jobs: &Value) -> Value {
    let uid = &c["metadata"]["uid"];
    let mut owned: Vec<&Value> = jobs["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|j| {
            j["metadata"]["ownerReferences"]
                .as_array()
                .is_some_and(|refs| refs.iter().any(|r| r["uid"] == *uid))
        })
        .collect();
    let started = |j: &Value| {
        j["status"]["startTime"]
            .as_str()
            .or(j["metadata"]["creationTimestamp"].as_str())
            .unwrap_or_default()
            .to_owned()
    };
    owned.sort_by_key(|j| std::cmp::Reverse(started(j)));
    let recent: Vec<Value> = owned
        .iter()
        .take(RECENT_JOBS)
        .map(|j| {
            let s = &j["status"];
            let condition = |t: &str| {
                s["conditions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|c| c["type"] == t && c["status"] == "True")
            };
            // A Job neither complete nor failed, suspended ones included,
            // counts as running.
            let outcome = if condition("Complete") {
                "succeeded"
            } else if condition("Failed") {
                "failed"
            } else {
                "running"
            };
            json!({
                "name": j["metadata"]["name"],
                "started": s["startTime"],
                "completed": s["completionTime"],
                "outcome": outcome,
                "succeeded": count(&s["succeeded"]),
                "failed": count(&s["failed"]),
                "active": count(&s["active"]),
            })
        })
        .collect();
    json!({
        "kind": "CronJob",
        "name": c["metadata"]["name"],
        "namespace": namespace,
        "found": true,
        "schedule": c["spec"]["schedule"],
        "suspended": c["spec"]["suspend"].as_bool().unwrap_or(false),
        "last_schedule": c["status"]["lastScheduleTime"],
        "last_successful": c["status"]["lastSuccessfulTime"],
        "active": c["status"]["active"].as_array().map_or(0, Vec::len),
        "jobs": recent,
    })
}
