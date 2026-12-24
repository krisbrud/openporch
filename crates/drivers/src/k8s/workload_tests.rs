use std::time::Duration;

use openporch_core::ids::Guresid;
use serde_json::{Map, Value, json};

use super::*;
use crate::{DriverContext, LogSink, Operation, ResourceManifest, SecretMap};

fn object(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        other => panic!("not an object: {other}"),
    }
}

fn web() -> Value {
    json!({
        "containers": {"main": {
            "image": "nginx",
            "variables": {"DB_HOST": "postgres.internal", "DB_PASSWORD": "s3cret-value"}
        }},
        "service": {"ports": {"http": {"port": 80, "targetPort": 80}}},
        "triggers": {"http": {"http": {"port": "http"}}},
        "deploy": {"status": "deploy"}
    })
}

fn request(id: &str, spec: Value, values: Value, secrets: Value) -> DriverRequest {
    let secret = spec["containers"]["main"]["variables"]
        .get("DB_PASSWORD")
        .is_some();
    DriverRequest {
        guresid: Guresid::new("0123456789abcdef0123456789abcdef").unwrap(),
        operation: Operation {
            id: "op-1".into(),
            fingerprint: "f1".into(),
        },
        resource_type: "workload".into(),
        resource: object(json!({"id": id, "class": "kubernetes", "spec": spec})),
        resource_secrets: SecretMap::new(if secret {
            object(json!({"spec": spec}))
        } else {
            Map::new()
        }),
        resource_secret_paths: if secret {
            vec![
                ["spec", "containers", "main", "variables", "DB_PASSWORD"]
                    .map(String::from)
                    .to_vec(),
            ]
        } else {
            Vec::new()
        },
        values: object(values),
        secrets: SecretMap::new(object(secrets)),
        credentials: None,
        context: DriverContext {
            org: "acme".into(),
            app: "shop".into(),
            env: "dev".into(),
            ..Default::default()
        },
        cookie: None,
        permit: None,
        pin: None,
        log: LogSink::default(),
        manifests: Vec::new(),
    }
}

fn offline(spec: Value) -> DriverRequest {
    request(
        "web",
        spec,
        json!({"server": "https://127.0.0.1:1", "namespace": "shop-dev"}),
        json!({"token": "t0ken"}),
    )
}

fn inventory(namespace: &str, objects: &[(&str, &str)]) -> Inventory {
    Inventory {
        namespace: namespace.into(),
        namespace_uid: "ns-uid".into(),
        namespace_owned: true,
        objects: objects
            .iter()
            .map(|(kind, name)| Owned {
                api_version: if *kind == "Deployment" {
                    "apps/v1"
                } else {
                    "v1"
                }
                .into(),
                kind: (*kind).into(),
                name: (*name).into(),
                uid: format!("{kind}-{name}"),
            })
            .collect(),
        ..Default::default()
    }
}

fn with_cookie(mut req: DriverRequest, inventory: &Inventory) -> DriverRequest {
    req.cookie = Some(write_cookie(inventory).unwrap());
    req
}

fn names(plan: &Plan) -> (Vec<String>, String) {
    match plan {
        Plan::Actions {
            actions,
            fingerprint,
        } => (
            actions
                .iter()
                .map(|(a, what)| format!("{a:?} {what}"))
                .collect(),
            fingerprint.clone(),
        ),
        other => panic!("not actions: {other:?}"),
    }
}

#[tokio::test]
async fn plans_come_from_the_render_and_the_inventory() {
    let driver = KubernetesWorkload::new();
    let (first, _) = names(&driver.plan(&offline(web())).await.unwrap());
    assert_eq!(
        first,
        [
            "Create Namespace/shop-dev",
            "Create shop-dev/Secret/web",
            "Create shop-dev/Deployment/web",
            "Create shop-dev/Service/web",
        ]
    );

    let all = inventory(
        "shop-dev",
        &[("Secret", "web"), ("Deployment", "web"), ("Service", "web")],
    );
    let (again, fp) = names(
        &driver
            .plan(&with_cookie(offline(web()), &all))
            .await
            .unwrap(),
    );
    assert!(again.iter().all(|a| a.starts_with("Update ")), "{again:?}");

    // A workload without its service prunes the Service.
    let mut spec = web();
    spec.as_object_mut().unwrap().remove("service");
    spec.as_object_mut().unwrap().remove("triggers");
    let (pruned, pruned_fp) = names(
        &driver
            .plan(&with_cookie(offline(spec), &all))
            .await
            .unwrap(),
    );
    assert!(
        pruned.contains(&"Delete shop-dev/Service/web".to_owned()),
        "{pruned:?}"
    );
    assert_ne!(fp, pruned_fp);

    // Moving to another namespace deletes what the old one holds; the old
    // namespace stays, even one openporch created.
    let mut req = with_cookie(offline(web()), &all);
    req.values.insert("namespace".into(), "shop-dev2".into());
    let (moved, _) = names(&driver.plan(&req).await.unwrap());
    assert!(
        moved.contains(&"Create Namespace/shop-dev2".to_owned()),
        "{moved:?}"
    );
    assert!(moved.contains(&"Delete shop-dev/Deployment/web".to_owned()));
    assert!(!moved.contains(&"Delete Namespace/shop-dev".to_owned()));

    // Plans never show secret values, nor depend on them.
    let (_, fp_other_secret) = {
        let mut spec = web();
        spec["containers"]["main"]["variables"]["DB_PASSWORD"] = "other".into();
        names(
            &driver
                .plan(&with_cookie(offline(spec), &all))
                .await
                .unwrap(),
        )
    };
    assert_eq!(fp, fp_other_secret);
}

#[tokio::test]
async fn pruning_needs_a_permit_for_the_plan() {
    let driver = KubernetesWorkload::new();
    let all = inventory(
        "shop-dev",
        &[("Secret", "web"), ("Deployment", "web"), ("Service", "web")],
    );
    let mut spec = web();
    spec.as_object_mut().unwrap().remove("service");
    spec.as_object_mut().unwrap().remove("triggers");
    let req = with_cookie(offline(spec), &all);
    let e = driver.put(&req).await.unwrap_err();
    assert!(
        matches!(e, DriverError::Invalid { .. })
            && e.to_string().contains("deletes shop-dev/Service/web")
            && e.to_string().contains("needs a permit"),
        "{e}"
    );

    // With the permit, the driver goes on to call the cluster, which here
    // cannot be reached.
    let (_, fp) = names(&driver.plan(&req).await.unwrap());
    let mut permitted = req.clone();
    permitted.permit = Some(fp);
    let e = driver.put(&permitted).await.unwrap_err();
    assert!(e.is_retryable(), "{e}");
}

#[tokio::test]
async fn unsupported_workloads_and_inputs_are_refused_before_any_call() {
    let driver = KubernetesWorkload::new();
    let function = json!({"function": {"package": {"type": "zip", "artifact": "s3://b/k",
        "runtime": "python3.12", "handler": "h"}}});
    for (req, expected) in [
        (offline(function), "container workloads only"),
        (
            offline(json!({"containers": {"main": {"image": "x"}},
                "deploy": {"status": "maybe"}})),
            "`deploy.status`",
        ),
        (
            offline(json!({"containers": {"main": {"image": "x"}},
                "deploy": {"timeout": "soon"}})),
            "`deploy.timeout`",
        ),
        (
            request(
                "web",
                web(),
                json!({"server": "https://k", "namespace": "Shop_Dev"}),
                json!({"token": "t"}),
            ),
            "not a Kubernetes namespace name",
        ),
        (
            request(
                "web",
                web(),
                json!({"server": "https://k", "namespace": "a", "replicas": 2}),
                json!({"token": "t"}),
            ),
            "unknown `openporch/kubernetes` input `replicas`",
        ),
        (
            request(
                "web",
                web(),
                json!({"server": "https://k", "namespace": "a"}),
                json!({}),
            ),
            "token",
        ),
    ] {
        let e = driver.plan(&req).await.unwrap_err();
        assert!(e.to_string().contains(expected), "{e}");
        let e = driver.put(&req).await.unwrap_err();
        assert!(e.to_string().contains(expected), "{e}");
    }
    let mut req = offline(web());
    req.resource_type = "postgres".into();
    let e = driver.put(&req).await.unwrap_err();
    assert!(e.to_string().contains("only workloads"), "{e}");
}

#[test]
fn definitions_are_checked_when_written() {
    let ok = object(json!({"server": "${resources.k8s-cluster.outputs.server}",
        "namespace": "${resources.k8s-namespace.outputs.namespace}"}));
    let token = object(json!({"token": "${resources.k8s-cluster.outputs.token}"}));
    check_definition(&ok, &token).unwrap();
    let cert = object(json!({"client_cert": "x", "client_key": "y"}));
    check_definition(&ok, &cert).unwrap();
    assert!(
        check_definition(&ok, &Map::new())
            .unwrap_err()
            .contains("token")
    );
    let e = check_definition(&object(json!({"server": "https://k"})), &token).unwrap_err();
    assert!(e.contains("`namespace`"), "{e}");
    let e = check_definition(
        &object(json!({"server": "https://k", "namespace": "a", "image": "b"})),
        &token,
    )
    .unwrap_err();
    assert!(e.contains("unknown"), "{e}");
    // Values that are not placeholders are checked as provisioning would.
    for (values, expected) in [
        (json!({"server": null, "namespace": "a"}), "`server`"),
        (json!({"server": "x", "namespace": "a"}), "not a URL"),
        (json!({"server": "http://k", "namespace": "a"}), "https://"),
        (
            json!({"server": "https://k", "namespace": 5}),
            "`namespace`",
        ),
        (
            json!({"server": "https://k", "namespace": "Not_A_Name"}),
            "`namespace`",
        ),
        (
            json!({"server": "https://k", "namespace": "a", "adopt_namespace": "yes"}),
            "true or false",
        ),
        (
            json!({"server": "https://k", "namespace": "a", "ca_data": 1}),
            "`ca_data`",
        ),
        (
            json!({"server": "https://k", "namespace": "a", "timeout": "soon"}),
            "`timeout`",
        ),
    ] {
        let e = check_definition(&object(values.clone()), &token).unwrap_err();
        assert!(e.contains(expected), "{values}: {e}");
    }
    check_definition(
        &object(
            json!({"server": "https://k", "namespace": "shop-${context.env.id}",
            "adopt_namespace": true, "timeout": "${values.timeout}"}),
        ),
        &token,
    )
    .unwrap();
}

#[test]
fn deployments_are_ready_once_every_replica_is_updated_and_available() {
    let d = |generation: i64, observed: i64, status: Value| {
        json!({"metadata": {"generation": generation}, "spec": {"replicas": 2},
            "status": json!({"observedGeneration": observed}).as_object().unwrap().clone()
                .into_iter().chain(status.as_object().unwrap().clone()).collect::<Map<_, _>>()})
    };
    let full = json!({"replicas": 2, "updatedReplicas": 2, "availableReplicas": 2});
    assert_eq!(
        deployment_state(&d(3, 3, full.clone())),
        DeploymentState::Ready
    );
    assert!(matches!(
        deployment_state(&d(3, 2, full)),
        DeploymentState::Progressing(_)
    ));
    // Old pods still running.
    assert!(matches!(
        deployment_state(&d(
            3,
            3,
            json!({"replicas": 3, "updatedReplicas": 2,
            "availableReplicas": 2})
        )),
        DeploymentState::Progressing(_)
    ));
    let stuck = json!({"conditions": [{"type": "Progressing", "status": "False",
        "reason": "ProgressDeadlineExceeded", "message": "ReplicaSet web-1 has timed out"}]});
    assert_eq!(
        deployment_state(&d(3, 3, stuck)),
        DeploymentState::Stuck("stopped progressing: ReplicaSet web-1 has timed out".into())
    );
}

#[test]
fn pod_status_tells_why_a_container_does_not_run() {
    let pod = json!({"status": {"containerStatuses": [{
        "name": "main",
        "state": {"waiting": {"reason": "CrashLoopBackOff",
            "message": "back-off 40s restarting failed container"}},
        "lastState": {"terminated": {"reason": "Error", "exitCode": 1}}
    }]}});
    assert_eq!(
        pod_status(&pod).unwrap(),
        "container `main` waiting: CrashLoopBackOff: back-off 40s restarting failed container"
    );
    let pending = json!({"status": {"conditions": [{"type": "PodScheduled", "status": "False",
        "reason": "Unschedulable", "message": "0/1 nodes are available"}]}});
    assert_eq!(
        pod_status(&pending).unwrap(),
        "Unschedulable: 0/1 nodes are available"
    );
    assert_eq!(pod_status(&json!({})), None);
}

#[test]
fn outputs_name_the_namespace_and_the_service_url() {
    let req = offline(web());
    let inputs = Inputs::parse(&req).unwrap();
    let (rendered, _) = KubernetesWorkload::render(&req, "shop-dev", b"k")
        .map(|(r, s, _)| (r, s))
        .unwrap();
    let inv = inventory("shop-dev", &[("Deployment", "web")]);
    let out = outputs(&inputs, &rendered, &inv);
    assert_eq!(out.values["namespace"], "shop-dev");
    assert_eq!(
        out.values["url"],
        "http://web.shop-dev.svc.cluster.local:80"
    );
    assert_eq!(
        out.footprint.external_ids,
        ["https://127.0.0.1:1/shop-dev/Deployment/web"]
    );
    assert_eq!(out.values["host"], "web.shop-dev.svc.cluster.local");

    // A UDP-only Service has a host but no HTTP URL.
    let mut spec = web();
    spec["service"] = json!({"ports": {"dns": {"port": 53, "protocol": "UDP"}}});
    spec.as_object_mut().unwrap().remove("triggers");
    let req = offline(spec);
    let (rendered, _) = KubernetesWorkload::render(&req, "shop-dev", b"k")
        .map(|(r, s, _)| (r, s))
        .unwrap();
    let out = outputs(&inputs, &rendered, &inv);
    assert_eq!(out.values["host"], "web.shop-dev.svc.cluster.local");
    assert!(out.values.get("url").is_none(), "{:?}", out.values);
}

// Against a real cluster: `just test-k8s` (scripts/test-k8s.sh) sets the
// variables, as the "Kubernetes drivers against kind" CI job does. Set
// OPENPORCH_TEST_K8S_PODS=1 where pods run (kind), to check readiness and a
// crash loop too; an API server alone (envtest) runs no pods.

struct Cluster {
    values: Value,
    secrets: Value,
    client: KubeClient,
    pods: bool,
}

fn cluster(namespace: &str) -> Cluster {
    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
    let server = env("OPENPORCH_TEST_K8S_SERVER");
    let ca = env("OPENPORCH_TEST_K8S_CA_DATA");
    let token = env("OPENPORCH_TEST_K8S_TOKEN");
    let access = ClusterAccess {
        server: server.clone(),
        ca_data: Some(ca.clone()),
        auth: super::super::ClusterAuth::Token(token.clone()),
    };
    Cluster {
        values: json!({"server": server, "ca_data": ca, "namespace": namespace,
            "cluster": "kind"}),
        secrets: json!({"token": token}),
        client: KubeClient::new(&access).unwrap(),
        pods: std::env::var("OPENPORCH_TEST_K8S_PODS").is_ok_and(|v| v == "1"),
    }
}

fn unique(prefix: &str) -> String {
    format!(
        "{prefix}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
            % 1_000_000_000
    )
}

/// Runs `put` like the engine: polls `get` while in progress, keeps cookies.
async fn deploy(driver: &KubernetesWorkload, req: &mut DriverRequest) -> Result<(), DriverError> {
    let settled = crate::converge(driver, req, Duration::from_secs(180)).await;
    if settled.cookie.is_some() {
        req.cookie = settled.cookie;
    }
    settled.result.map(|_| ())
}

async fn status(c: &Cluster, path: &str) -> u16 {
    c.client.get(path).await.unwrap().status
}

#[tokio::test]
#[ignore = "needs a Kubernetes cluster; run with `just test-k8s`"]
async fn real_kubernetes_workload() {
    let ns = unique("porch-test");
    let c = cluster(&ns);
    let driver = KubernetesWorkload::new();
    let mut spec = web();
    if c.pods {
        spec["deploy"] = json!({"status": "available", "timeout": "120s"});
    }
    let mut req = request("web", spec.clone(), c.values.clone(), c.secrets.clone());

    // Apply creates the namespace and the objects, as field manager openporch.
    deploy(&driver, &mut req).await.unwrap();
    let base = format!("/api/v1/namespaces/{ns}");
    let namespace = c.client.get(&base).await.unwrap().body;
    assert_eq!(namespace["metadata"]["labels"][MANAGED_BY], "openporch");
    let d = c
        .client
        .get(&format!("/apis/apps/v1/namespaces/{ns}/deployments/web"))
        .await
        .unwrap()
        .body;
    assert_eq!(d["metadata"]["managedFields"][0]["manager"], "openporch");
    assert_eq!(status(&c, &format!("{base}/services/web")).await, 200);
    let secret = c
        .client
        .get(&format!("{base}/secrets/web"))
        .await
        .unwrap()
        .body;
    assert!(secret["data"].as_object().is_some_and(|d| !d.is_empty()));
    let inv: Inventory = serde_json::from_str(&req.cookie.as_ref().unwrap().data).unwrap();
    assert_eq!(inv.namespace_uid, namespace["metadata"]["uid"]);
    assert!(inv.namespace_owned);
    assert_eq!(inv.objects.len(), 3);
    assert!(matches!(
        driver.get(&req).await.unwrap(),
        Observation::Ready { .. }
    ));

    // Applying again is idempotent: the pod template, with its keyed
    // configuration hash, stays the same, so nothing restarts.
    let generation = d["metadata"]["generation"].clone();
    // The apply that created it left its ID, which the next apply keeps.
    let apply_id = d["metadata"]["annotations"][APPLY_ID].clone();
    assert!(apply_id.is_string(), "{d}");
    // It was created, which never changes someone else's object, and the
    // fields the create recorded as an update are now openporch's apply.
    let ops: Vec<&str> = d["metadata"]["managedFields"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["manager"] == "openporch")
        .filter_map(|m| m["operation"].as_str())
        .collect();
    assert_eq!(ops, ["Apply"], "{d}");
    let inv: Inventory = serde_json::from_str(&req.cookie.as_ref().unwrap().data).unwrap();
    assert!(inv.applying.is_empty());
    deploy(&driver, &mut req).await.unwrap();
    let d = c
        .client
        .get(&format!("/apis/apps/v1/namespaces/{ns}/deployments/web"))
        .await
        .unwrap()
        .body;
    assert_eq!(d["metadata"]["generation"], generation);
    assert_eq!(d["metadata"]["annotations"][APPLY_ID], apply_id);

    // Another controller owning a field openporch sets is a conflict, not
    // forced, and the other controller's value stays.
    let other = json!({"apiVersion": "apps/v1", "kind": "Deployment",
        "metadata": {"name": "web", "namespace": ns}, "spec": {"replicas": 2}});
    let res = c
        .client
        .apply_as(
            &format!("/apis/apps/v1/namespaces/{ns}/deployments/web"),
            &other,
            "other-controller",
            true,
        )
        .await
        .unwrap();
    assert_eq!(res.status, 200, "{}", res.body);
    let e = deploy(&driver, &mut req).await.unwrap_err();
    assert!(
        matches!(e.clone().split().0, DriverError::Invalid { .. })
            && e.to_string().contains("HTTP 409")
            && e.to_string().contains("does not force"),
        "{e}"
    );
    let d = c
        .client
        .get(&format!("/apis/apps/v1/namespaces/{ns}/deployments/web"))
        .await
        .unwrap()
        .body;
    assert_eq!(d["spec"]["replicas"], 2);
    // The other controller lets go of the field again.
    let res = c
        .client
        .apply_as(
            &format!("/apis/apps/v1/namespaces/{ns}/deployments/web"),
            &json!({"apiVersion": "apps/v1", "kind": "Deployment",
                "metadata": {"name": "web", "namespace": ns}}),
            "other-controller",
            true,
        )
        .await
        .unwrap();
    assert_eq!(res.status, 200, "{}", res.body);
    deploy(&driver, &mut req).await.unwrap();

    // Dropping the service prunes it, with a permit for the plan.
    let mut no_service = spec.clone();
    no_service.as_object_mut().unwrap().remove("service");
    no_service.as_object_mut().unwrap().remove("triggers");
    let cookie = req.cookie.clone();
    req = request("web", no_service, c.values.clone(), c.secrets.clone());
    req.cookie = cookie;
    let (_, fp) = names(&driver.plan(&req).await.unwrap());
    req.permit = Some(fp);
    deploy(&driver, &mut req).await.unwrap();
    assert_eq!(status(&c, &format!("{base}/services/web")).await, 404);

    // Another workload has no record of creating the namespace, so it
    // shares it only by adopting it.
    let mut adopting = c.values.clone();
    adopting["adopt_namespace"] = true.into();
    let mut cron = request(
        "nightly",
        json!({"containers": {"main": {"image": "busybox", "command": ["true"]}},
            "triggers": {"nightly": {"schedule": {"cron": "0 3 * * *"}}}}),
        c.values.clone(),
        c.secrets.clone(),
    );
    let e = deploy(&driver, &mut cron).await.unwrap_err();
    assert!(e.to_string().contains("adopt_namespace: true"), "{e}");
    cron.values = object(adopting.clone());
    // A scheduled container is a CronJob, ready once applied.
    deploy(&driver, &mut cron).await.unwrap();
    let job = c
        .client
        .get(&format!("/apis/batch/v1/namespaces/{ns}/cronjobs/nightly"))
        .await
        .unwrap()
        .body;
    assert_eq!(job["spec"]["schedule"], "0 3 * * *");
    assert_eq!(job["spec"]["suspend"], false);

    if c.pods {
        // A container that keeps exiting fails with the pod's last status.
        let mut crash = request(
            "crash",
            json!({"containers": {"main": {"image": "busybox", "command": ["sh", "-c", "exit 3"]}},
                "deploy": {"status": "available", "timeout": "45s"}}),
            adopting.clone(),
            c.secrets.clone(),
        );
        let e = deploy(&driver, &mut crash).await.unwrap_err();
        let m = e.to_string();
        assert!(
            m.contains("pod `crash-")
                && (m.contains("CrashLoopBackOff") || m.contains("exit code 3")),
            "{m}"
        );
        assert!(matches!(
            driver.delete(&crash).await.unwrap(),
            DeleteOutcome::Deleted
        ));
    }

    // Removing a workload that adopted the namespace deletes its objects
    // and keeps the namespace.
    assert!(matches!(
        driver.delete(&cron).await.unwrap(),
        DeleteOutcome::Deleted
    ));
    assert_eq!(
        status(
            &c,
            &format!("/apis/batch/v1/namespaces/{ns}/cronjobs/nightly")
        )
        .await,
        404
    );
    let kept = c.client.get(&base).await.unwrap().body;
    assert!(kept["metadata"]["deletionTimestamp"].is_null(), "{kept}");

    // Removing the workload that created the namespace deletes its objects
    // and keeps the namespace too: whether it is empty cannot be checked
    // atomically, so a person deletes it.
    remove_keeping(&driver, &mut req, &c, &ns).await;
    assert_eq!(
        status(
            &c,
            &format!("/apis/apps/v1/namespaces/{ns}/deployments/web")
        )
        .await,
        404
    );
    assert_eq!(status(&c, &format!("{base}/secrets/web")).await, 404);
    c.client.delete(&base, None).await.unwrap();
}

#[tokio::test]
#[ignore = "needs a Kubernetes cluster; run with `just test-k8s`"]
async fn real_adopted_namespace() {
    let ns = unique("porch-adopt");
    let c = cluster(&ns);
    let driver = KubernetesWorkload::new();
    let created = c
        .client
        .create(
            "/api/v1/namespaces",
            &json!({"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": ns}}),
        )
        .await
        .unwrap();
    assert_eq!(created.status, 201);

    // A namespace openporch did not create needs explicit adoption.
    let mut req = request("web", web(), c.values.clone(), c.secrets.clone());
    let e = deploy(&driver, &mut req).await.unwrap_err();
    assert!(e.to_string().contains("adopt_namespace: true"), "{e}");
    assert_eq!(
        status(&c, &format!("/api/v1/namespaces/{ns}/services/web")).await,
        404
    );

    let mut values = c.values.clone();
    values["adopt_namespace"] = true.into();
    let mut req = request("web", web(), values, c.secrets.clone());
    deploy(&driver, &mut req).await.unwrap();
    let inv: Inventory = serde_json::from_str(&req.cookie.as_ref().unwrap().data).unwrap();
    assert!(!inv.namespace_owned);
    assert_eq!(inv.namespace_uid, created.body["metadata"]["uid"]);

    // An object of the same name with another UID is not the workload's.
    let svc = format!("/api/v1/namespaces/{ns}/services/web");
    c.client.delete(&svc, None).await.unwrap();
    for _ in 0..50 {
        if status(&c, &svc).await == 404 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let other = json!({"apiVersion": "v1", "kind": "Service", "metadata": {"name": "web"},
        "spec": {"ports": [{"port": 80}]}});
    let made = c
        .client
        .create(&format!("/api/v1/namespaces/{ns}/services"), &other)
        .await
        .unwrap();
    assert_eq!(made.status, 201, "{}", made.body);
    match driver.get(&req).await.unwrap() {
        Observation::Failed { error } => {
            assert!(error.to_string().contains("were replaced"), "{error}")
        }
        other => panic!("{other:?}"),
    }
    // Its removal leaves the replacement alone.
    assert!(matches!(
        driver.delete(&req).await.unwrap(),
        DeleteOutcome::Deleted
    ));
    assert_eq!(status(&c, &svc).await, 200);
    // Nor does a deployment take it over.
    let e = deploy(&driver, &mut req).await.unwrap_err();
    assert!(e.to_string().contains("openporch did not create it"), "{e}");
    c.client.delete(&svc, None).await.unwrap();
    deploy(&driver, &mut req).await.unwrap();

    // Removal deletes the workload's objects and keeps the adopted namespace.
    assert!(matches!(
        driver.delete(&req).await.unwrap(),
        DeleteOutcome::Deleted
    ));
    assert_eq!(
        status(&c, &format!("/api/v1/namespaces/{ns}/services/web")).await,
        404
    );
    let kept = c
        .client
        .get(&format!("/api/v1/namespaces/{ns}"))
        .await
        .unwrap()
        .body;
    assert!(kept["metadata"]["deletionTimestamp"].is_null(), "{kept}");

    // Without a cookie, labels are no evidence of ownership: removal
    // deletes nothing and names what it found.
    let mut req = request("web", web(), c.values.clone(), c.secrets.clone());
    let mut values = c.values.clone();
    values["adopt_namespace"] = true.into();
    req.values = object(values);
    deploy(&driver, &mut req).await.unwrap();
    req.cookie = None;
    assert!(matches!(
        driver.delete(&req).await.unwrap(),
        DeleteOutcome::Deleted
    ));
    assert_eq!(
        status(
            &c,
            &format!("/apis/apps/v1/namespaces/{ns}/deployments/web")
        )
        .await,
        200
    );
    c.client
        .delete(&format!("/api/v1/namespaces/{ns}"), None)
        .await
        .unwrap();
}

#[test]
fn a_pod_whose_container_stopped_keeps_the_workload_from_being_ready() {
    let running = json!({"metadata": {"name": "web-1", "uid": "u1"}, "status": {"containerStatuses": [
        {"name": "main", "ready": true, "restartCount": 2, "state": {"running": {}}}]}});
    let leaving = json!({"metadata": {"name": "web-0", "deletionTimestamp": "now"},
        "status": {"containerStatuses": [{"name": "main", "ready": false, "state": {"terminated": {}}}]}});
    assert_eq!(
        super::ready_pods(&json!({"items": [running.clone(), leaving.clone()]}), 1).unwrap(),
        "u1:2"
    );
    let crashed = json!({"metadata": {"name": "web-2"}, "status": {"containerStatuses": [
        {"name": "main", "ready": false,
         "state": {"terminated": {"reason": "Error", "exitCode": 3}}}]}});
    assert_eq!(
        super::ready_pods(&json!({"items": [running.clone(), crashed]}), 1).unwrap_err(),
        "pod `web-2` is not ready: container `main` terminated: Error (exit code 3)"
    );
    let pending = json!({"metadata": {"name": "web-3"}, "status": {}});
    assert_eq!(
        super::ready_pods(&json!({"items": [pending]}), 1).unwrap_err(),
        "pod `web-3` is not ready"
    );
    // A stale Deployment status is not enough: the pods must be there.
    assert_eq!(
        super::ready_pods(&json!({"items": [leaving]}), 1).unwrap_err(),
        "0 of 1 pods are running and ready"
    );
    assert_eq!(
        super::ready_pods(&json!({"items": [running]}), 2).unwrap_err(),
        "1 of 2 pods are running and ready"
    );
}

#[tokio::test]
#[ignore = "needs a Kubernetes cluster; run with `just test-k8s`"]
async fn real_lost_namespace_answer() {
    let ns = unique("porch-lost");
    let c = cluster(&ns);
    let driver = KubernetesWorkload::new();
    // As if a create request's answer was lost: the namespace exists with
    // the request's ID, and the error's cookie recorded that ID.
    let created = c
        .client
        .create(
            "/api/v1/namespaces",
            &json!({"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": ns,
                "annotations": {CREATE_ID: "abc123"}}}),
        )
        .await
        .unwrap();
    assert_eq!(created.status, 201);
    let mut req = request("web", web(), c.values.clone(), c.secrets.clone());
    let pending = |id: &str| Inventory {
        namespace: ns.clone(),
        creating: Some((ns.clone(), id.into())),
        ..Default::default()
    };
    // Another ID is no proof.
    req.cookie = Some(write_cookie(&pending("other")).unwrap());
    let e = deploy(&driver, &mut req).await.unwrap_err();
    assert!(e.to_string().contains("adopt_namespace: true"), "{e}");
    req.cookie = Some(write_cookie(&pending("abc123")).unwrap());
    // Observed, the namespace is there but nothing was applied in it.
    match driver.get(&req).await.unwrap() {
        Observation::Failed { error } => {
            assert!(error.to_string().contains("nothing was applied"), "{error}")
        }
        other => panic!("{other:?}"),
    }
    deploy(&driver, &mut req).await.unwrap();
    let inv: Inventory = serde_json::from_str(&req.cookie.as_ref().unwrap().data).unwrap();
    assert!(inv.namespace_owned);
    assert_eq!(inv.namespace_uid, created.body["metadata"]["uid"]);
    assert_eq!(inv.creating, None);
    remove_keeping(&driver, &mut req, &c, &ns).await;

    c.client
        .delete(&format!("/api/v1/namespaces/{ns}"), None)
        .await
        .unwrap();

    // Removed before any retry, the namespace stays, and the log names it.
    let ns2 = unique("porch-lost");
    let made = c
        .client
        .create(
            "/api/v1/namespaces",
            &json!({"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": ns2,
                "annotations": {CREATE_ID: "def456"}}}),
        )
        .await
        .unwrap();
    assert_eq!(made.status, 201);
    let mut values = c.values.clone();
    values["namespace"] = ns2.clone().into();
    let mut req = request("web", web(), values, c.secrets.clone());
    req.cookie = Some(
        write_cookie(&Inventory {
            namespace: ns2.clone(),
            creating: Some((ns2.clone(), "def456".into())),
            ..Default::default()
        })
        .unwrap(),
    );
    remove_keeping(&driver, &mut req, &c, &ns2).await;
    c.client
        .delete(&format!("/api/v1/namespaces/{ns2}"), None)
        .await
        .unwrap();
}

/// Removes the workload and checks that its namespace stayed and the log
/// says so.
async fn remove_keeping(
    driver: &KubernetesWorkload,
    req: &mut DriverRequest,
    c: &Cluster,
    ns: &str,
) {
    let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = lines.clone();
    req.log = LogSink::new(move |l| sink.lock().unwrap().push(l.to_owned()));
    assert!(matches!(
        driver.delete(req).await.unwrap(),
        DeleteOutcome::Deleted
    ));
    let now = c
        .client
        .get(&format!("/api/v1/namespaces/{ns}"))
        .await
        .unwrap();
    assert_eq!(now.status, 200, "{}", now.body);
    assert!(
        now.body["metadata"]["deletionTimestamp"].is_null(),
        "{}",
        now.body
    );
    let lines = lines.lock().unwrap();
    assert!(
        lines
            .iter()
            .any(|l| l.contains(&format!("kept namespace `{ns}`"))),
        "{lines:?}"
    );
}

#[tokio::test]
async fn a_call_stopped_at_its_deadline_returns_its_checkpoint() {
    let driver = KubernetesWorkload::new();
    let req = request("web", web(), json!({}), json!({}));
    let pending = Inventory {
        namespace: "team".into(),
        creating: Some(("team".into(), "abc".into())),
        ..Default::default()
    };
    driver.checkpoint(&req, write_cookie(&pending).unwrap());
    let Observation::Failed { error } = driver.cancel(&req).await.unwrap() else {
        panic!("not failed");
    };
    let (_, cookie) = error.split();
    let back: Inventory = serde_json::from_str(&cookie.unwrap().data).unwrap();
    assert_eq!(back, pending);
    // Taken once: a later cancellation has nothing to return.
    let Observation::Failed { error } = driver.cancel(&req).await.unwrap() else {
        panic!("not failed");
    };
    assert!(error.split().1.is_none());
}

#[test]
fn only_an_object_with_the_apply_id_counts_as_applied_by_us() {
    let labels = json!({MANAGED_BY: "openporch", APP_LABEL: "shop", ENV_LABEL: "dev",
        WORKLOAD_LABEL: "web"});
    let rendered = json!({"metadata": {"name": "web", "labels": labels}});
    let found = |id: Option<&str>| {
        let mut v = json!({"metadata": {"name": "web", "labels": labels,
            "managedFields": [{"manager": "openporch", "operation": "Apply"}]}});
        if let Some(id) = id {
            v["metadata"]["annotations"][APPLY_ID] = id.into();
        }
        v
    };
    assert!(applied_by_us(&found(Some("abc")), &rendered, "abc"));
    // Labels and the field manager can be set by anyone.
    assert!(!applied_by_us(&found(None), &rendered, "abc"));
    assert!(!applied_by_us(&found(Some("other")), &rendered, "abc"));
    assert!(!applied_by_us(&found(Some("")), &rendered, ""));
    let mut unmanaged = found(Some("abc"));
    unmanaged["metadata"]["managedFields"] = json!([]);
    assert!(!applied_by_us(&unmanaged, &rendered, "abc"));
}

#[tokio::test]
#[ignore = "needs a Kubernetes cluster; run with `just test-k8s`"]
async fn real_stopped_apply_is_removed() {
    let ns = unique("porch-stopped");
    let c = cluster(&ns);
    let driver = KubernetesWorkload::new();
    let mut req = request("web", web(), c.values.clone(), c.secrets.clone());
    deploy(&driver, &mut req).await.unwrap();
    let base = format!("/api/v1/namespaces/{ns}");
    let labels = c
        .client
        .get(&format!("{base}/services/web"))
        .await
        .unwrap()
        .body["metadata"]["labels"]
        .clone();
    // An apply stopped at its deadline made an object it never recorded;
    // another object carries the labels but not that apply's ID.
    for (name, id) in [("made", "stopped-apply"), ("forged", "other")] {
        let made = c
            .client
            .create(
                &format!("{base}/configmaps"),
                &json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": name,
                    "labels": labels, "annotations": {APPLY_ID: id}}}),
            )
            .await
            .unwrap();
        assert_eq!(made.status, 201, "{}", made.body);
    }
    let mut inv: Inventory = serde_json::from_str(&req.cookie.as_ref().unwrap().data).unwrap();
    inv.applying = "stopped-apply".into();
    req.cookie = Some(write_cookie(&inv).unwrap());
    assert!(matches!(
        driver.delete(&req).await.unwrap(),
        DeleteOutcome::Deleted
    ));
    assert_eq!(status(&c, &format!("{base}/services/web")).await, 404);
    let made = c
        .client
        .get(&format!("{base}/configmaps/made"))
        .await
        .unwrap();
    assert!(
        made.status == 404 || made.body["metadata"]["deletionTimestamp"].is_string(),
        "{}",
        made.body
    );
    assert_eq!(status(&c, &format!("{base}/configmaps/forged")).await, 200);
    c.client.delete(&base, None).await.unwrap();
}

#[test]
fn a_rejected_secret_keeps_the_api_servers_message_out() {
    let client = KubeClient::new(&ClusterAccess {
        server: "https://127.0.0.1:1".into(),
        ca_data: None,
        auth: super::super::ClusterAuth::Token("t".into()),
    })
    .unwrap();
    let res = KubeResponse {
        status: 422,
        body: json!({"kind": "Status", "reason": "Invalid",
            "message": "denied: data.DB_PASSWORD=czNjcmV0LXZhbHVl"}),
    };
    let e = answer_about(&client, "applying Secret `web`", &res, "Secret").to_string();
    assert!(!e.contains("czNjcmV0"), "{e}");
    assert!(e.contains("HTTP 422") && e.contains("Invalid"), "{e}");
    let e = answer_about(&client, "applying Service `web`", &res, "Service").to_string();
    assert!(e.contains("denied"), "{e}");
}

#[test]
fn a_cluster_server_with_a_query_or_fragment_is_refused() {
    for bad in ["https://k?tenant=x", "https://k#a"] {
        let e = super::super::client::check_server(bad).unwrap_err();
        assert!(e.to_string().contains("query or fragment"), "{bad}: {e}");
    }
    super::super::client::check_server("https://k/proxy").unwrap();
}

#[tokio::test]
async fn a_workload_is_not_moved_between_clusters() {
    let driver = KubernetesWorkload::new();
    let mut inv = inventory("shop-dev", &[("Deployment", "web")]);
    inv.server = "https://old.example".into();
    let req = with_cookie(offline(web()), &inv);
    let e = driver.put(&req).await.unwrap_err();
    assert!(e.to_string().contains("https://old.example"), "{e}");
    let e = driver.delete(&req).await.unwrap_err();
    assert!(e.to_string().contains("does not move a workload"), "{e}");
    match driver.get(&req).await.unwrap() {
        Observation::Failed { error } => {
            assert!(
                error.to_string().contains("does not move a workload"),
                "{error}"
            )
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_failure_names_the_pod_that_is_not_ready() {
    let healthy = json!({"metadata": {"name": "web-1"}, "status": {
        "conditions": [{"type": "Ready", "status": "True"}],
        "containerStatuses": [{"name": "main", "state": {"running": {}},
            "lastState": {"terminated": {"reason": "Completed", "exitCode": 0}}}]}});
    let crashing = json!({"metadata": {"name": "web-2"}, "status": {
        "conditions": [{"type": "Ready", "status": "False"}],
        "containerStatuses": [{"name": "main",
            "state": {"waiting": {"reason": "CrashLoopBackOff"}}}]}});
    let pods = json!({"items": [healthy, crashing]});
    let (pod, status) = failing_pod(&pods).unwrap();
    assert_eq!(pod["metadata"]["name"], "web-2");
    assert!(status.contains("CrashLoopBackOff"), "{status}");
}

#[tokio::test]
async fn a_misplaced_secret_is_refused_without_its_value() {
    let driver = KubernetesWorkload::new();
    let spec = json!({"containers": {"main": {"image": "nginx"}},
        "triggers": {"nightly": {"schedule": {"cron": "hunter2-not-a-cron"}}}});
    let mut req = offline(spec.clone());
    req.resource_secrets = SecretMap::new(object(json!({"spec": spec})));
    req.resource_secret_paths = vec![
        ["spec", "triggers", "nightly", "schedule", "cron"]
            .map(String::from)
            .to_vec(),
    ];
    for e in [
        driver.plan(&req).await.unwrap_err(),
        driver.put(&req).await.unwrap_err(),
    ] {
        let m = e.to_string();
        assert!(!m.contains("hunter2"), "{m}");
        assert!(m.contains("resolves from a secret"), "{m}");
    }
}

fn manifest(location: &str, data: Value) -> ResourceManifest {
    ResourceManifest {
        source: "fedcba9876543210fedcba9876543210".into(),
        location: location.into(),
        data,
    }
}

fn service_account(name: &str) -> Vec<ResourceManifest> {
    vec![
        manifest(
            "namespace",
            json!({"apiVersion": "v1", "kind": "ServiceAccount", "metadata": {"name": name}}),
        ),
        manifest("pod", json!({"serviceAccountName": name})),
    ]
}

#[tokio::test]
async fn manifests_from_resources_are_planned_and_merged_into_the_pod() {
    let driver = KubernetesWorkload::new();
    let mut req = offline(web());
    req.manifests = service_account("runner");
    let (actions, _) = names(&driver.plan(&req).await.unwrap());
    assert!(
        actions.contains(&"Create shop-dev/ServiceAccount/runner".to_owned()),
        "{actions:?}"
    );
    let (rendered, _, _) = KubernetesWorkload::render(&req, "shop-dev", b"k").unwrap();
    let d = rendered
        .objects
        .iter()
        .find(|o| o["kind"] == "Deployment")
        .unwrap();
    assert_eq!(
        d["spec"]["template"]["spec"]["serviceAccountName"], "runner",
        "{d}"
    );

    // Once applied, a later plan updates it, and one without it releases
    // it, which may delete it, so it needs a permit.
    let mut inv = inventory("shop-dev", &[("Deployment", "web")]);
    inv.shared.push(shared::Shared {
        api_version: "v1".into(),
        kind: "ServiceAccount".into(),
        name: "runner".into(),
        namespaced: true,
        uid: "sa-uid".into(),
        source: "fedcba9876543210fedcba9876543210".into(),
    });
    let again = with_cookie(req.clone(), &inv);
    let (actions, _) = names(&driver.plan(&again).await.unwrap());
    assert!(
        actions.contains(&"Update shop-dev/ServiceAccount/runner".to_owned()),
        "{actions:?}"
    );
    let mut without = again.clone();
    without.manifests.clear();
    let (actions, _) = names(&driver.plan(&without).await.unwrap());
    assert!(
        actions.contains(&"Delete shop-dev/ServiceAccount/runner".to_owned()),
        "{actions:?}"
    );
    let err = driver.put(&without).await.unwrap_err().to_string();
    assert!(err.contains("needs a permit"), "{err}");
}

#[tokio::test]
async fn manifests_from_resources_are_refused_before_any_call() {
    let driver = KubernetesWorkload::new();
    let sa = json!({"apiVersion": "v1", "kind": "ServiceAccount", "metadata": {"name": "a"}});
    let role = json!({"apiVersion": "rbac.authorization.k8s.io/v1", "kind": "ClusterRole",
        "metadata": {"name": "reader"}});
    let cases = [
        (
            vec![manifest(
                "namespace",
                json!({"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": "x"}}),
            )],
            "is a Namespace",
        ),
        (
            vec![manifest(
                "namespace",
                json!({"apiVersion": "v1", "kind": "Secret", "metadata": {"name": "x"}}),
            )],
            "is a Secret",
        ),
        (
            vec![manifest("cluster", role.clone())],
            "does not permit `rbac.authorization.k8s.io/v1/ClusterRole`",
        ),
        (
            vec![manifest(
                "namespace",
                json!({"apiVersion": "v1", "kind": "ServiceAccount",
                    "metadata": {"name": "a", "namespace": "kube-system"}}),
            )],
            "names namespace `kube-system`",
        ),
        (
            vec![manifest(
                "namespace",
                json!({"apiVersion": "v1", "kind": "Service", "metadata": {"name": "web"}}),
            )],
            "which the workload itself renders",
        ),
        (
            vec![manifest("namespace", sa.clone()), manifest("namespace", sa)],
            "another manifest",
        ),
        (
            vec![manifest(
                "namespace",
                json!({"apiVersion": "v1", "kind": "ServiceAccount",
                    "metadata": {"name": "../../x"}}),
            )],
            "needs a `metadata.name`",
        ),
        (
            vec![manifest(
                "namespace",
                json!({"apiVersion": "v1", "kind": "ServiceAccount",
                    "metadata": {"name": "a", "annotations": []}}),
            )],
            "`metadata.annotations` must be a map",
        ),
        (vec![manifest("pod", json!("runner"))], "must be a map"),
    ];
    for (manifests, expected) in cases {
        let mut req = offline(web());
        req.manifests = manifests;
        let err = driver.plan(&req).await.unwrap_err().to_string();
        assert!(err.contains(expected), "{expected}: {err}");
        let err = driver.put(&req).await.unwrap_err().to_string();
        assert!(err.contains(expected), "{expected}: {err}");
    }
    // The definition permits a cluster-scoped kind by name.
    let mut req = request(
        "web",
        web(),
        json!({"server": "https://127.0.0.1:1", "namespace": "shop-dev",
            "cluster_kinds": ["rbac.authorization.k8s.io/v1/ClusterRole"]}),
        json!({"token": "t0ken"}),
    );
    req.manifests = vec![manifest("cluster", role)];
    let (actions, _) = names(&driver.plan(&req).await.unwrap());
    assert!(
        actions.contains(&"Create ClusterRole/reader".to_owned()),
        "{actions:?}"
    );
    assert!(
        check_definition(
            &object(json!({"server": "https://k", "namespace": "a", "cluster_kinds": "all"})),
            &Map::new()
        )
        .unwrap_err()
        .contains("`cluster_kinds` must be a list")
    );
}

async fn get(c: &Cluster, path: &str) -> (u16, Value) {
    let res = c.client.get(path).await.unwrap();
    (res.status, res.body)
}

fn consumer_marks(object: &Value) -> usize {
    object["metadata"]["annotations"]
        .as_object()
        .map_or(0, |a| {
            a.keys()
                .filter(|k| k.starts_with("consumers.openporch.dev/"))
                .count()
        })
}

#[tokio::test]
#[ignore = "needs a Kubernetes cluster; run with `just test-k8s`"]
async fn real_shared_service_account() {
    let ns = unique("porch-shared");
    let c = cluster(&ns);
    let driver = KubernetesWorkload::new();
    let role = unique("porch-reader");
    let mut values = c.values.clone();
    values["cluster_kinds"] = json!(["ClusterRole"]);
    let mut spec = web();
    if c.pods {
        spec["deploy"] = json!({"status": "available", "timeout": "120s"});
    }
    let mut manifests = service_account("runner");
    manifests.push(manifest(
        "cluster",
        json!({"apiVersion": "rbac.authorization.k8s.io/v1", "kind": "ClusterRole",
            "metadata": {"name": role},
            "rules": [{"apiGroups": [""], "resources": ["pods"], "verbs": ["get"]}]}),
    ));
    let mut a = request("web", spec.clone(), values.clone(), c.secrets.clone());
    a.manifests = manifests.clone();
    let mut b = request("worker", spec.clone(), values.clone(), c.secrets.clone());
    b.guresid = Guresid::new("11111111111111111111111111111111").unwrap();
    b.values.insert("adopt_namespace".into(), true.into());
    b.manifests = manifests;

    // The first workload creates the ServiceAccount, and its pods use it.
    deploy(&driver, &mut a).await.unwrap();
    let sa_path = format!("/api/v1/namespaces/{ns}/serviceaccounts/runner");
    let role_path = format!("/apis/rbac.authorization.k8s.io/v1/clusterroles/{role}");
    let (st, sa) = get(&c, &sa_path).await;
    assert_eq!(st, 200, "{sa}");
    assert_eq!(sa["metadata"]["labels"][MANAGED_BY], "openporch");
    assert_eq!(consumer_marks(&sa), 1, "{sa}");
    let (_, d) = get(
        &c,
        &format!("/apis/apps/v1/namespaces/{ns}/deployments/web"),
    )
    .await;
    assert_eq!(
        d["spec"]["template"]["spec"]["serviceAccountName"],
        "runner"
    );
    let (st, cr) = get(&c, &role_path).await;
    assert_eq!(st, 200, "{cr}");

    // The second uses the same object, and applying again changes nothing.
    deploy(&driver, &mut b).await.unwrap();
    let (_, sa2) = get(&c, &sa_path).await;
    assert_eq!(sa2["metadata"]["uid"], sa["metadata"]["uid"]);
    assert_eq!(consumer_marks(&sa2), 2, "{sa2}");
    deploy(&driver, &mut a).await.unwrap();
    let (_, sa3) = get(&c, &sa_path).await;
    assert_eq!(consumer_marks(&sa3), 2, "{sa3}");

    // Removing one workload keeps what the other still uses.
    remove_keeping(&driver, &mut a, &c, &ns).await;
    assert_eq!(
        status(
            &c,
            &format!("/apis/apps/v1/namespaces/{ns}/deployments/web")
        )
        .await,
        404
    );
    let (st, sa4) = get(&c, &sa_path).await;
    assert_eq!(st, 200);
    assert_eq!(consumer_marks(&sa4), 1, "{sa4}");
    assert_eq!(status(&c, &role_path).await, 200);

    // A redeploy of the other without the resource releases it, which
    // deletes it once nothing uses it: a plan naming it needs a permit.
    let mut without = b.clone();
    without.manifests.clear();
    let Plan::Actions { fingerprint, .. } = driver.plan(&without).await.unwrap() else {
        panic!("no actions")
    };
    without.permit = Some(fingerprint);
    deploy(&driver, &mut without).await.unwrap();
    assert_eq!(status(&c, &sa_path).await, 404);
    assert_eq!(status(&c, &role_path).await, 404);
    let (_, d) = get(
        &c,
        &format!("/apis/apps/v1/namespaces/{ns}/deployments/worker"),
    )
    .await;
    assert!(
        d["spec"]["template"]["spec"]["serviceAccountName"].is_null(),
        "{d}"
    );

    // An object of the same name that no resource of openporch's made is
    // not taken over.
    let foreign = json!({"apiVersion": "v1", "kind": "ServiceAccount",
        "metadata": {"name": "runner", "namespace": ns}});
    let res = c
        .client
        .create(
            &format!("/api/v1/namespaces/{ns}/serviceaccounts"),
            &foreign,
        )
        .await
        .unwrap();
    assert_eq!(res.status, 201, "{}", res.body);
    let mut again = without.clone();
    again.manifests = service_account("runner");
    again.permit = None;
    let err = deploy(&driver, &mut again).await.unwrap_err().to_string();
    assert!(err.contains("not as an object of resource"), "{err}");
    let (_, f) = get(&c, &sa_path).await;
    assert_eq!(consumer_marks(&f), 0, "{f}");

    assert!(matches!(
        driver.delete(&again).await.unwrap(),
        DeleteOutcome::Deleted
    ));
    assert_eq!(status(&c, &sa_path).await, 200, "the foreign object stays");
    c.client
        .delete(&format!("/api/v1/namespaces/{ns}"), None)
        .await
        .unwrap();
}

#[test]
fn runtime_status_reports_replicas_and_pod_phases() {
    let d = json!({"metadata": {"name": "web"}, "spec": {"replicas": 3},
        "status": {"replicas": 3, "updatedReplicas": 3, "readyReplicas": 2,
            "availableReplicas": 2}});
    let ready = |name: &str| {
        json!({"metadata": {"name": name}, "status": {"phase": "Running",
            "conditions": [{"type": "Ready", "status": "True"}],
            "containerStatuses": [{"name": "main", "restartCount": 0}]}})
    };
    let pods = json!({"items": [ready("web-a"), ready("web-b"),
        {"metadata": {"name": "web-c"}, "status": {"phase": "Running",
            "conditions": [{"type": "Ready", "status": "False"}],
            "containerStatuses": [{"name": "main", "restartCount": 4,
                "state": {"waiting": {"reason": "CrashLoopBackOff"}}}]}}]});
    let s = status::deployment_status("shop-dev", &d, &pods);
    assert_eq!(s["replicas"], 3);
    assert_eq!(s["available"], 2);
    assert_eq!(s["ready"], 2);
    let phases: Vec<(&str, bool)> = s["pods"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["phase"].as_str().unwrap(), p["ready"].as_bool().unwrap()))
        .collect();
    assert_eq!(
        phases,
        [("Running", true), ("Running", true), ("Running", false)]
    );
    assert_eq!(s["pods"][2]["restarts"], 4);
    assert!(
        s["pods"][2]["message"]
            .as_str()
            .unwrap()
            .contains("CrashLoopBackOff")
    );
}

#[test]
fn runtime_status_reports_a_cron_jobs_recent_runs() {
    let c = json!({"metadata": {"name": "nightly", "uid": "cj"},
        "spec": {"schedule": "0 3 * * *"},
        "status": {"lastScheduleTime": "2026-12-24T03:00:00Z",
            "lastSuccessfulTime": "2026-12-23T03:01:00Z"}});
    let job = |name: &str, owner: &str, start: &str, condition: Option<&str>| {
        let mut j = json!({"metadata": {"name": name, "ownerReferences": [{"uid": owner}]},
            "status": {"startTime": start}});
        if let Some(t) = condition {
            j["status"]["conditions"] = json!([{"type": t, "status": "True"}]);
        }
        j
    };
    let jobs = json!({"items": [
        job("nightly-1", "cj", "2026-12-23T03:00:00Z", Some("Complete")),
        job("other-1", "x", "2026-12-24T05:00:00Z", None),
        job("nightly-2", "cj", "2026-12-24T03:00:00Z", Some("Failed")),
    ]});
    let s = status::cron_job_status("shop-dev", &c, &jobs);
    assert_eq!(s["schedule"], "0 3 * * *");
    assert_eq!(s["last_schedule"], "2026-12-24T03:00:00Z");
    let runs: Vec<(&str, &str)> = s["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|j| (j["name"].as_str().unwrap(), j["outcome"].as_str().unwrap()))
        .collect();
    assert_eq!(runs, [("nightly-2", "failed"), ("nightly-1", "succeeded")]);
}

#[tokio::test]
#[ignore = "needs a Kubernetes cluster; run with `just test-k8s`"]
async fn real_runtime_status() {
    let ns = unique("porch-status");
    let c = cluster(&ns);
    let driver = KubernetesWorkload::new();
    let mut spec = web();
    if c.pods {
        spec["deploy"] = json!({"status": "available", "timeout": "120s"});
    }
    let mut req = request("web", spec, c.values.clone(), c.secrets.clone());
    let err = driver.status(&req).await.unwrap_err().to_string();
    assert!(err.contains("has not been applied"), "{err}");
    deploy(&driver, &mut req).await.unwrap();
    let s = driver.status(&req).await.unwrap();
    assert_eq!(s["kind"], "Deployment");
    assert_eq!(s["found"], true);
    assert_eq!(s["replicas"], 1);
    if c.pods {
        assert_eq!(s["available"], 1, "{s}");
        assert_eq!(s["pods"][0]["phase"], "Running", "{s}");
    } else {
        // An API server without nodes runs no pods.
        assert_eq!(s["available"], 0, "{s}");
        assert_eq!(s["pods"], json!([]));
    }
    c.client
        .delete(
            &format!("/apis/apps/v1/namespaces/{ns}/deployments/web"),
            None,
        )
        .await
        .unwrap();
    let s = driver.status(&req).await.unwrap();
    assert_eq!(s["found"], false, "{s}");
    remove_keeping(&driver, &mut req, &c, &ns).await;
    c.client
        .delete(&format!("/api/v1/namespaces/{ns}"), None)
        .await
        .unwrap();
}
