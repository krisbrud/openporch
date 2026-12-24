use std::time::Duration;

use openporch_core::ids::Guresid;
use serde_json::{Map, Value, json};

use super::*;
use crate::{DriverContext, LogSink, Operation, SecretMap};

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

    // Moving to another namespace deletes what the old one holds, and the
    // old namespace openporch created.
    let mut req = with_cookie(offline(web()), &all);
    req.values.insert("namespace".into(), "shop-dev2".into());
    let (moved, _) = names(&driver.plan(&req).await.unwrap());
    assert!(
        moved.contains(&"Create Namespace/shop-dev2".to_owned()),
        "{moved:?}"
    );
    assert!(moved.contains(&"Delete shop-dev/Deployment/web".to_owned()));
    assert!(moved.contains(&"Delete Namespace/shop-dev".to_owned()));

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
    let e = check_definition(&object(json!({"server": "x"})), &token).unwrap_err();
    assert!(e.contains("`namespace`"), "{e}");
    let e = check_definition(
        &object(json!({"server": "x", "namespace": "a", "image": "b"})),
        &token,
    )
    .unwrap_err();
    assert!(e.contains("unknown"), "{e}");
    // Values that are not placeholders are checked as provisioning would.
    for (values, expected) in [
        (json!({"server": null, "namespace": "a"}), "`server`"),
        (json!({"server": "x", "namespace": 5}), "`namespace`"),
        (
            json!({"server": "x", "namespace": "Not_A_Name"}),
            "`namespace`",
        ),
        (
            json!({"server": "x", "namespace": "a", "adopt_namespace": "yes"}),
            "true or false",
        ),
        (
            json!({"server": "x", "namespace": "a", "ca_data": 1}),
            "`ca_data`",
        ),
    ] {
        let e = check_definition(&object(values.clone()), &token).unwrap_err();
        assert!(e.contains(expected), "{values}: {e}");
    }
    check_definition(
        &object(
            json!({"server": "https://k", "namespace": "shop-${context.env.id}",
            "adopt_namespace": true}),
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
    deploy(&driver, &mut req).await.unwrap();
    let d = c
        .client
        .get(&format!("/apis/apps/v1/namespaces/{ns}/deployments/web"))
        .await
        .unwrap()
        .body;
    assert_eq!(d["metadata"]["generation"], generation);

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

    // A namespace holding an object openporch did not create is kept, also
    // when it is of a kind openporch knows nothing about.
    let crd = json!({"apiVersion": "apiextensions.k8s.io/v1",
        "kind": "CustomResourceDefinition",
        "metadata": {"name": "widgets.test.openporch.dev"},
        "spec": {"group": "test.openporch.dev", "scope": "Namespaced",
            "names": {"plural": "widgets", "singular": "widget", "kind": "Widget"},
            "versions": [{"name": "v1", "served": true, "storage": true,
                "schema": {"openAPIV3Schema": {"type": "object",
                    "x-kubernetes-preserve-unknown-fields": true}}}]}});
    let created = c
        .client
        .create(
            "/apis/apiextensions.k8s.io/v1/customresourcedefinitions",
            &crd,
        )
        .await
        .unwrap();
    assert!(matches!(created.status, 201 | 409), "{}", created.body);
    let widgets = format!("/apis/test.openporch.dev/v1/namespaces/{ns}/widgets");
    let foreign = json!({"apiVersion": "test.openporch.dev/v1", "kind": "Widget",
        "metadata": {"name": "someone-elses"}});
    let mut made = 0;
    for _ in 0..50 {
        made = c.client.create(&widgets, &foreign).await.unwrap().status;
        if made == 201 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(made, 201);
    // Removing the workload that created the namespace deletes its objects;
    // the namespace stays while the foreign object is in it.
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
        404
    );
    assert_eq!(status(&c, &format!("{base}/secrets/web")).await, 404);
    let kept = c.client.get(&base).await.unwrap().body;
    assert!(kept["metadata"]["deletionTimestamp"].is_null(), "{kept}");

    // Once only openporch's objects were in it, the last removal deletes
    // the namespace openporch created.
    c.client
        .delete(&format!("{widgets}/someone-elses"), None)
        .await
        .unwrap();
    // Its cookie still records the namespace's UID, so it is still owned.
    deploy(&driver, &mut req).await.unwrap();
    assert!(matches!(
        driver.delete(&req).await.unwrap(),
        DeleteOutcome::Deleted
    ));
    let gone = c.client.get(&base).await.unwrap();
    assert!(
        gone.status == 404 || gone.body["metadata"]["deletionTimestamp"].is_string(),
        "{}",
        gone.body
    );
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
fn every_namespaced_kind_that_can_be_listed_and_deleted_is_checked() {
    let discovery = json!({"resources": [
        {"name": "widgets", "namespaced": true, "verbs": ["list", "delete", "get"]},
        {"name": "widgets/status", "namespaced": true, "verbs": ["list", "delete"]},
        {"name": "clusterwidgets", "namespaced": false, "verbs": ["list", "delete"]},
        {"name": "pods", "namespaced": true, "verbs": ["get", "list"]},
        {"name": "events", "namespaced": true, "verbs": ["list", "delete"]},
    ]});
    let kinds = super::api::listable("example.com/v1", &discovery).unwrap();
    let names: Vec<_> = kinds.iter().map(|k| k.plural.as_str()).collect();
    assert_eq!(names, ["widgets", "events"]);
    assert_eq!(
        kinds[0].collection("team"),
        "/apis/example.com/v1/namespaces/team/widgets"
    );
    let core = super::api::listable("v1", &discovery).unwrap();
    assert!(core.iter().all(|k| k.plural != "events"));
    // What can be deleted but not listed cannot be seen, so emptiness
    // cannot be shown.
    let hidden = json!({"resources": [
        {"name": "secrets2", "namespaced": true, "verbs": ["get", "delete"]}]});
    let e = super::api::listable("example.com/v1", &hidden).unwrap_err();
    assert!(e.contains("not listed"), "{e}");
}

#[test]
fn only_objects_nobody_in_the_namespace_owns_keep_it() {
    let inventory = Inventory {
        namespace: "team".into(),
        objects: vec![Owned {
            api_version: "v1".into(),
            kind: "Service".into(),
            name: "api".into(),
            uid: "svc".into(),
        }],
        ..Default::default()
    };
    let obj = |name: &str, uid: &str, owner: Option<&str>| {
        let mut meta = json!({"name": name, "uid": uid});
        if let Some(o) = owner {
            meta["ownerReferences"] = json!([{"uid": o}]);
        }
        json!({"metadata": meta})
    };
    let items = vec![
        ("services".to_owned(), obj("api", "svc", None)),
        ("endpoints".to_owned(), obj("api", "ep", None)),
        ("endpointslices".to_owned(), obj("api-x", "es", Some("svc"))),
        ("configmaps".to_owned(), obj("kube-root-ca.crt", "ca", None)),
        ("secrets".to_owned(), {
            let mut token = obj("long-lived", "t1", None);
            token["type"] = "kubernetes.io/service-account-token".into();
            token
        }),
        ("widgets".to_owned(), obj("mine", "w1", None)),
        ("pods".to_owned(), obj("mine-0", "p1", Some("w1"))),
        ("pods".to_owned(), obj("orphan", "p2", Some("gone"))),
    ];
    assert_eq!(
        super::foreign(&inventory, &items),
        ["secrets `long-lived`", "widgets `mine`", "pods `orphan`"]
    );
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
    remove_until_gone(&driver, &mut req, &c, &ns).await;

    // Removed before any retry, the namespace goes too.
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
    remove_until_gone(&driver, &mut req, &c, &ns2).await;
}

/// Removes the workload until its namespace is deleted. Discovery can fail
/// for a moment while another test adds a custom resource, which keeps the
/// namespace; removal is repeatable.
async fn remove_until_gone(
    driver: &KubernetesWorkload,
    req: &mut DriverRequest,
    c: &Cluster,
    ns: &str,
) {
    let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = lines.clone();
    req.log = LogSink::new(move |l| sink.lock().unwrap().push(l.to_owned()));
    for _ in 0..10 {
        assert!(matches!(
            driver.delete(req).await.unwrap(),
            DeleteOutcome::Deleted
        ));
        let now = c
            .client
            .get(&format!("/api/v1/namespaces/{ns}"))
            .await
            .unwrap();
        if now.status == 404 || now.body["metadata"]["deletionTimestamp"].is_string() {
            return;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    panic!("namespace `{ns}` was kept: {:?}", lines.lock().unwrap());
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
