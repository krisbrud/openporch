use serde_json::{Value, json};

use super::*;

fn input<'a>(spec: &'a Value, secret_paths: &'a [Vec<String>]) -> Input<'a> {
    Input {
        app: "shop",
        env: "dev",
        workload: "web",
        namespace: "shop-dev",
        deployment: None,
        spec,
        secret_paths,
        patches: &[],
        hash_key: b"test-key",
    }
}

fn web(extra: Value) -> Value {
    let mut spec = json!({"containers": {"main": {"image": "nginx"}}});
    for (k, v) in extra.as_object().unwrap() {
        spec[k] = v.clone();
    }
    spec
}

fn refused_in_preflight(spec: Value, expected: &str) {
    let e = preflight(&spec).unwrap_err();
    assert!(e.0.contains(expected), "{spec}: {e}");
    let e = render(&input(&spec, &[])).unwrap_err();
    assert!(e.0.contains(expected), "{spec}: {e}");
}

#[test]
fn function_workloads_fail_preflight() {
    let spec = json!({"function": {"package": {"type": "zip", "artifact": "s3://b/k", "runtime": "python3.12", "handler": "app.handler"}}});
    refused_in_preflight(spec, "supports container workloads only");
}

#[test]
fn unsupported_triggers_fail_preflight() {
    refused_in_preflight(
        web(json!({"triggers": {"orders": {"queue": {"resource": "orders"}}}})),
        "`orders` is a queue trigger",
    );
    refused_in_preflight(
        web(json!({"triggers": {"events": {"topic": {"resource": "events"}}}})),
        "topic trigger",
    );
    refused_in_preflight(
        web(
            json!({"triggers": {"a": {"schedule": {"cron": "0 1 * * *"}}, "b": {"schedule": {"cron": "0 2 * * *"}}}}),
        ),
        "2 schedules",
    );
    refused_in_preflight(
        web(json!({
            "triggers": {"nightly": {"schedule": {"cron": "0 1 * * *"}}},
            "service": {"ports": {"http": {"port": 80}}},
        })),
        "also serves HTTP",
    );
    refused_in_preflight(
        web(
            json!({"triggers": {"nightly": {"schedule": {"cron": "0 1 * * *", "input": {"a": 1}}}}}),
        ),
        "has an `input`",
    );
}

#[test]
fn cron_expressions_follow_kubernetes() {
    for ok in [
        "0 3 * * *",
        "*/15 * * * *",
        "0 9-17/2 * * MON-FRI",
        "30 0 1,15 jan,Jul ?",
        "@daily",
        "@hourly",
    ] {
        cron_schedule(ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
    }
    for (bad, why) in [
        ("99 * * * *", "minute `99` is not from 0 to 59"),
        ("0 24 * * *", "hour `24`"),
        ("0 0 0 * *", "day of month `0`"),
        ("0 0 * 13 *", "month `13`"),
        ("0 0 * * 7", "day of week `7`"),
        ("0 0 * * FUNDAY", "`FUNDAY` is not a day of week"),
        ("*/0 * * * *", "not a step"),
        ("0 5-2 * * *", "runs backwards"),
        ("0 0 * *", "4 fields"),
        ("@reboot", "not a supported macro"),
        ("? * * * *", "not the minute"),
        ("0 0 * ? *", "not the month"),
        ("TZ=UTC 0 0 * * *", "`timezone`"),
    ] {
        let e = cron_schedule(bad).unwrap_err();
        assert!(e.contains(why), "{bad}: {e}");
    }
    refused_in_preflight(
        web(json!({"triggers": {"nightly": {"schedule": {"cron": "99 * * * *"}}}})),
        "which Kubernetes does not accept",
    );
}

#[test]
fn shapes() {
    assert_eq!(preflight(&web(json!({}))).unwrap(), Shape::Deployment);
    assert_eq!(
        preflight(&web(
            json!({"triggers": {"nightly": {"schedule": {"cron": "0 3 * * *"}}}})
        ))
        .unwrap(),
        Shape::CronJob {
            cron: "0 3 * * *".into(),
            timezone: None
        }
    );
}

#[test]
fn target_fragments_are_validated() {
    for (target, expected) in [
        (json!({"privileged": true}), "unknown field `privileged`"),
        (
            json!({"pod": {"hostPath": "/"}}),
            "unknown field `hostPath`",
        ),
        (
            json!({"pod": {"serviceAccountName": "admin"}}),
            "unknown field `serviceAccountName`",
        ),
        (
            json!({"pod": {"labels": {"openporch.dev/app": "x"}}}),
            "may not set `openporch.dev/app`",
        ),
        (
            json!({"pod": {"annotations": {"kubernetes.io/x": "y"}}}),
            "own that prefix",
        ),
        (
            json!({"pod": {"labels": {"tier": "not valid!"}}}),
            "not a valid label value",
        ),
        (
            json!({"pod": {"annotations": {"bad key!": "x"}}}),
            "not a valid Kubernetes key",
        ),
        (
            json!({"service": {"type": "ExternalName"}}),
            "not supported",
        ),
        (json!({"replicas": -1}), "not valid"),
        (
            json!({"pod": {"nodeSelector": {"bad key!": "x"}}}),
            "not a valid Kubernetes label key",
        ),
        (
            json!({"pod": {"nodeSelector": {"kubernetes.io/arch": "not valid!"}}}),
            "not a valid label value",
        ),
    ] {
        refused_in_preflight(web(json!({"target": {"kubernetes": target}})), expected);
    }
    preflight(&web(
        json!({"target": {"kubernetes": {"pod": {"nodeSelector": {"kubernetes.io/arch": "arm64"}}}}}),
    ))
    .unwrap();
    // Other drivers' fragments are theirs.
    preflight(&web(json!({"target": {"lambda": {"anything": true}}}))).unwrap();
}

#[test]
fn rendering_refuses_what_kubernetes_cannot_hold() {
    for (spec, expected) in [
        (
            json!({"containers": {"Main": {"image": "nginx"}}}),
            "container `Main`",
        ),
        (
            json!({"containers": {"main": {"image": "."}}}),
            "has no image",
        ),
        (json!({"containers": {}}), "has no containers"),
        (
            json!({"containers": {"main": {"image": "nginx", "variables": {"1BAD": "x"}}}}),
            "not a valid environment variable name",
        ),
        (
            json!({"containers": {"main": {"image": "nginx", "variables": {"OPENPORCH_POD_0": "x"}}}}),
            "reserves for `${pod.*}` references",
        ),
        (
            json!({"containers": {"main": {"image": "nginx", "variables": {"IP": "${pod.spec.containers}"}}}}),
            "not a pod field",
        ),
        (
            json!({"containers": {"main": {"image": "nginx:${pod.metadata.name}"}}}),
            "`containers.main.image` uses a `${pod.*}` reference",
        ),
        (
            json!({"containers": {"main": {"image": "nginx", "livenessProbe": {"httpGet": {"path": "/", "port": 0}}}}}),
            "port must be from 1 to 65535",
        ),
        (
            json!({"containers": {"main": {"image": "nginx"}}, "service": {"ports": {"http": {"port": 0}}}}),
            "from 1 to 65535",
        ),
        (
            json!({"containers": {"main": {"image": "nginx"}}, "service": {"ports": {"http": {"port": 80, "targetPort": 0}}}}),
            "from 1 to 65535",
        ),
        (
            json!({"containers": {"main": {"image": "nginx", "variables": {"L": "${pod.metadata.labels.bad?}"}}}}),
            "not a pod field",
        ),
        (
            json!({"containers": {"main": {"image": "nginx", "files": {"/etc/x": {"content": "ip=${pod.status.podIP}"}}}}}),
            "cannot expand inside a file",
        ),
        (
            json!({"containers": {"main": {"image": "nginx", "files": {"etc/x": {"content": "a"}}}}}),
            "absolute path",
        ),
        (
            json!({"containers": {"main": {"image": "nginx", "files": {"/x": {"source": "x.txt"}}}}}),
            "has no content",
        ),
        (
            json!({"containers": {"main": {"image": "nginx", "files": {"/x": {"content": "a", "mode": "9"}}}}}),
            "not octal",
        ),
        (
            json!({"containers": {"main": {"image": "nginx", "resources": {"limits": {"cpu": "lots"}}}}}),
            "not a Kubernetes quantity",
        ),
        (
            json!({"containers": {"main": {"image": "nginx", "livenessProbe": {}}}}),
            "exactly one of `httpGet` and `exec`",
        ),
        (
            json!({"containers": {"main": {"image": "nginx"}}, "service": {"ports": {"HTTP": {"port": 80}, "b": {"port": 81}}}}),
            "not a valid Kubernetes port name",
        ),
    ] {
        let e = render(&input(&spec, &[])).unwrap_err();
        assert!(e.0.contains(expected), "{spec}: {e}");
    }
    // Text kept as written may hold anything.
    let spec = json!({"containers": {"main": {"image": "nginx", "files": {"/etc/x":
        {"content": "ip=${pod.status.podIP}", "noExpand": true}}}}});
    render(&input(&spec, &[])).unwrap();
    let spec = web(json!({}));
    let mut i = input(&spec, &[]);
    i.workload = "Web";
    assert!(
        render(&i)
            .unwrap_err()
            .0
            .contains("not a valid Kubernetes name")
    );
}

#[test]
fn secrets_stay_out_of_arguments_errors_and_debug() {
    let spec =
        json!({"containers": {"main": {"image": "nginx", "args": ["--password", "hunter2"]}}});
    let paths = [vec![
        "containers".into(),
        "main".into(),
        "args".into(),
        "1".into(),
    ]];
    let e = render(&input(&spec, &paths)).unwrap_err();
    assert!(
        e.0.contains("pass secrets as variables") && !e.0.contains("hunter2"),
        "{e}"
    );

    let spec = json!({"containers": {"main": {"image": "nginx", "variables": {"P": "hunter2"}}}});
    let paths = [vec![
        "containers".into(),
        "main".into(),
        "variables".into(),
        "P".into(),
    ]];
    let mixed = json!({"containers": {"main": {"image": "nginx", "variables": {"P": "hunter2-${pod.metadata.name}"}}}});
    let e = render(&input(&mixed, &paths)).unwrap_err();
    assert!(
        e.0.contains("combines a secret") && !e.0.contains("hunter2"),
        "{e}"
    );

    let i = input(&spec, &paths);
    let debug = format!("{i:?}");
    assert!(
        !debug.contains("hunter2") && debug.contains("web"),
        "{debug}"
    );
    let r = render(&i).unwrap();
    assert_eq!(r.objects[0]["kind"], "Secret");
    // `aHVudGVyMg==` is `hunter2`.
    assert_eq!(r.objects[0]["data"]["main.env.P"], "aHVudGVyMg==");
    let deployment = r.objects[1].to_string();
    assert!(!deployment.contains("hunter2"), "{deployment}");
    let debug = format!("{r:?}");
    assert_eq!(debug, r#"["Secret/web", "Deployment/web"]"#);
}

#[test]
fn rendering_is_deterministic_and_restarts_pods_only_for_changed_configuration() {
    let spec = json!({"containers": {"main": {"image": "nginx", "variables": {"P": "a"}}}});
    let paths = [vec![
        "containers".into(),
        "main".into(),
        "variables".into(),
        "P".into(),
    ]];
    let hash = |spec: &Value, deployment| {
        let mut i = input(spec, &paths);
        i.deployment = deployment;
        render(&i).unwrap().objects[1]["spec"]["template"].clone()
    };
    assert_eq!(hash(&spec, Some("d1")), hash(&spec, Some("d2")));
    let changed = json!({"containers": {"main": {"image": "nginx", "variables": {"P": "b"}}}});
    assert_ne!(hash(&spec, None), hash(&changed, None));
    // The hash is keyed: without the key, it is no plain digest of the secret.
    let mut other_key = input(&spec, &paths);
    other_key.hash_key = b"other-key";
    assert_ne!(
        render(&other_key).unwrap().objects[1]["spec"]["template"],
        hash(&spec, None)
    );
}

#[test]
fn long_or_odd_ids_get_hashed_label_values() {
    assert_eq!(label("shop"), json!("shop"));
    let long = "a".repeat(64);
    assert!(label(&long).as_str().unwrap().starts_with("h-"));
    assert!(label_value(label(&long).as_str().unwrap()));
}

#[test]
fn secrets_outside_variables_and_files_are_refused() {
    let spec =
        web(json!({"target": {"kubernetes": {"pod": {"annotations": {"token": "hunter2"}}}}}));
    let paths = [["target", "kubernetes", "pod", "annotations", "token"]
        .map(String::from)
        .to_vec()];
    let e = render(&input(&spec, &paths)).unwrap_err();
    assert!(
        e.0.contains("`target.kubernetes.pod.annotations.token` resolves from a secret")
            && !e.0.contains("hunter2"),
        "{e}"
    );
}

#[test]
fn pod_patches_merge_into_the_pod_spec() {
    let spec = web(json!({}));
    let patches = [PodPatch {
        location: "pod".into(),
        data: json!({"serviceAccountName": "shop-dev-web"}),
    }];
    let mut i = input(&spec, &[]);
    i.patches = &patches;
    let r = render(&i).unwrap();
    let d = r
        .objects
        .iter()
        .find(|o| o["kind"] == "Deployment")
        .unwrap();
    assert_eq!(
        d["spec"]["template"]["spec"]["serviceAccountName"],
        "shop-dev-web"
    );
    assert_eq!(
        d["spec"]["template"]["spec"]["containers"][0]["name"],
        "main"
    );
}

#[test]
fn scheduled_workloads_have_short_names() {
    let spec = json!({"containers": {"main": {"image": "busybox"}},
        "triggers": {"nightly": {"schedule": {"cron": "0 3 * * *"}}}});
    let long = "a".repeat(53);
    let mut i = input(&spec, &[]);
    i.workload = &long;
    assert!(render(&i).unwrap_err().0.contains("at most 52 characters"));
    let ok = "a".repeat(52);
    i.workload = &ok;
    render(&i).unwrap();
    // A Deployment may use the whole 63.
    let web = web(json!({}));
    let mut i = input(&web, &[]);
    i.workload = &long;
    render(&i).unwrap();
}

#[test]
fn schedule_time_zones_are_iana_names() {
    let nightly = |tz: &str| {
        json!({"containers": {"main": {"image": "busybox"}},
            "triggers": {"nightly": {"schedule": {"cron": "0 3 * * *", "timezone": tz}}}})
    };
    for ok in [
        "UTC",
        "Europe/Oslo",
        "America/Argentina/Buenos_Aires",
        "Etc/GMT+2",
    ] {
        let spec = nightly(ok);
        let r = render(&input(&spec, &[])).unwrap();
        assert_eq!(r.objects[0]["spec"]["timeZone"], ok);
    }
    // Without one, the schedule is UTC, not the controller manager's zone.
    let spec = json!({"containers": {"main": {"image": "busybox"}},
        "triggers": {"nightly": {"schedule": {"cron": "0 3 * * *"}}}});
    let r = render(&input(&spec, &[])).unwrap();
    assert_eq!(r.objects[0]["spec"]["timeZone"], "Etc/UTC");
    for bad in ["", "Europe//Oslo", "../etc/passwd", "Oslo time", "/UTC"] {
        let spec = nightly(bad);
        let e = render(&input(&spec, &[])).unwrap_err();
        assert!(e.0.contains("not an IANA time zone"), "{bad}: {e}");
    }
}

#[test]
fn unresolved_placeholders_are_checked_once_resolved() {
    let nightly = |cron: &str, tz: &str| {
        web(json!({"triggers": {"nightly": {"schedule": {"cron": cron, "timezone": tz}}}}))
    };
    // Values that come from placeholders cannot be judged yet.
    preflight_unresolved(&nightly("${values.cron}", "${values.tz}")).unwrap();
    preflight_unresolved(&web(json!({"target": {"kubernetes": {
        "pod": {"nodeSelector": {"zone": "${values.zone}"}}}}})))
    .unwrap();
    preflight_unresolved(&web(
        json!({"service": {"ports": {"http": {"port": "${values.port}"}}}}),
    ))
    .unwrap();
    assert!(preflight(&nightly("${values.cron}", "UTC")).is_err());
    // What holds whatever they resolve to is still refused early.
    let e = preflight_unresolved(&nightly("0 3 * *", "${values.tz}")).unwrap_err();
    assert!(e.0.contains("Kubernetes does not accept"), "{e}");
    let mut two = nightly("${values.cron}", "UTC");
    two["triggers"]["weekly"] = json!({"schedule": {"cron": "0 3 * * 0"}});
    let e = preflight_unresolved(&two).unwrap_err();
    assert!(e.0.contains("2 schedules"), "{e}");
    // A schema error elsewhere than at a placeholder is not deferred.
    let mut broken = web(json!({"service": {"ports": {"http": {"port": "${values.port}"}}}}));
    broken["containers"]["main"]["command"] = json!("not a list");
    let e = preflight_unresolved(&broken).unwrap_err();
    assert!(e.0.contains("not valid"), "{e}");
    let e = preflight_unresolved(&web(json!({"target": {"kubernetes": {
        "pod": {"labels": {"zone": "${values.zone}"}}, "replica": 2}}})))
    .unwrap_err();
    assert!(e.0.contains("`target.kubernetes` is not valid"), "{e}");
    let mut function = web(json!({"variables": {"A": "${values.a}"}}));
    function["function"] = json!({"runtime": "nodejs22.x"});
    let e = preflight_unresolved(&function).unwrap_err();
    assert!(e.0.contains("container workloads only"), "{e}");
}

#[test]
fn checks_go_on_past_a_value_a_placeholder_stands_for() {
    // The port waits on its placeholder; the queue trigger after it is
    // still refused.
    let e = preflight_unresolved(&web(json!({
        "service": {"ports": {"http": {"port": "${values.port}"}}},
        "triggers": {"jobs": {"queue": {"resource": "orders"}}}})))
    .unwrap_err();
    assert!(e.0.contains("queue trigger"), "{e}");
    // So is a reserved target key next to a placeholder value.
    let e = preflight_unresolved(&web(json!({"target": {"kubernetes": {"pod": {
        "labels": {"zone": "${values.zone}", "openporch.dev/app": "x"}}}}})))
    .unwrap_err();
    assert!(e.0.contains("may not set"), "{e}");
}

#[test]
fn render_checks_run_before_placeholders_resolve() {
    let e = preflight_unresolved(&web(json!({
        "variables": {"A": "${values.a}"},
        "service": {"ports": {"http": {"port": 0}}}})))
    .unwrap_err();
    assert!(e.0.contains("port"), "{e}");
    // A check that fails on a placeholder's text waits for its value.
    preflight_unresolved(&web(json!({"target": {"kubernetes": {"pod": {
        "nodeSelector": {"zone": "${values.zone}"}}}}})))
    .unwrap();
    // A check that stops at a placeholder does not hide the ones after it.
    let cron = json!({"triggers": {"nightly": {"schedule": {"cron": "${values.cron}"}}}});
    preflight_unresolved(&web(cron.clone())).unwrap();
    let mut bad = web(cron);
    bad["containers"]["main"]["image"] = ".".into();
    let e = preflight_unresolved(&bad).unwrap_err();
    assert!(e.0.contains("has no image"), "{e}");
    let mut bad = web(json!({"target": {"kubernetes": {"pod": {
        "nodeSelector": {"zone": "${values.zone}"}}}}}));
    bad["containers"]["main"]["image"] = ".".into();
    let e = preflight_unresolved(&bad).unwrap_err();
    assert!(e.0.contains("has no image"), "{e}");
    // A placeholder file mode stands in as a mode.
    let mut bad = web(json!({}));
    bad["containers"]["main"]["files"] = json!({"/x": {"content": "a", "mode": "${values.mode}"}});
    preflight_unresolved(&bad).unwrap();
    bad["containers"]["second"] = json!({"image": "."});
    let e = preflight_unresolved(&bad).unwrap_err();
    assert!(e.0.contains("has no image"), "{e}");
    // Only the placeholder stands in; the text around it is still checked.
    let mut bad = web(json!({}));
    bad["containers"]["main"]["files"] = json!({"/x": {"content": "a", "mode": "a${values.mode}"}});
    let e = preflight_unresolved(&bad).unwrap_err();
    assert!(e.0.contains("mode"), "{e}");
    // A placeholder number stands in too, so the fields beside it are checked.
    let e = preflight_unresolved(&web(json!({"service": {"ports": {"http": {
        "port": "${values.port}", "protocol": "SCTP"}}}})))
    .unwrap_err();
    assert!(e.0.contains("SCTP"), "{e}");
    preflight_unresolved(&web(json!({"service": {"ports": {"http": {
        "port": "${values.port}"}}}})))
    .unwrap();
    // A placeholder in the Kubernetes fragment does not stop the checks of
    // the containers.
    let mut bad = web(json!({"target": {"kubernetes": {"service": {
        "type": "${values.service_type}"}}}}));
    preflight_unresolved(&bad).unwrap();
    bad["containers"]["second"] = json!({"image": "."});
    let e = preflight_unresolved(&bad).unwrap_err();
    assert!(e.0.contains("has no image"), "{e}");
    // An enumerated value stands in as one of its values.
    let e = preflight_unresolved(&web(json!({"service": {"ports": {
        "a": {"port": 80, "protocol": "${values.protocol}"},
        "b": {"port": 81, "protocol": "SCTP"}}}})))
    .unwrap_err();
    assert!(e.0.contains("SCTP"), "{e}");
    // A placeholder in a key is never resolved, so its error stands.
    let e = preflight_unresolved(&json!({"containers": {"${values.name}": {"image": "nginx"}}}))
        .unwrap_err();
    assert!(e.0.contains("${values.name}"), "{e}");
    // Without placeholders, render checks run too.
    let e = preflight_unresolved(&web(json!({
        "service": {"ports": {"http": {"port": 0}}}})))
    .unwrap_err();
    assert!(e.0.contains("port"), "{e}");
}

/// `examples/web-container` as either form, with its file read in as porch
/// reads it.
fn web_container(doc: &str, overlay: Option<&str>) -> openporch_core::workload::Workload {
    let mut v: Value = serde_yaml_ng::from_str(doc).unwrap();
    let file = &mut v["containers"]["web"]["files"]["/app/server.py"];
    assert_eq!(file["source"], "app/server.py");
    file.as_object_mut().unwrap().remove("source");
    file["content"] = json!(include_str!(
        "../../../examples/web-container/app/server.py"
    ));
    openporch_core::workload::Workload::parse(&v.to_string(), overlay).unwrap()
}

#[test]
fn the_web_container_example_renders_from_either_form() {
    let workload = web_container(
        include_str!("../../../examples/web-container/workload.yaml"),
        None,
    );
    let score = web_container(
        include_str!("../../../examples/web-container/score.yaml"),
        Some(include_str!("../../../examples/web-container/overlay.yaml")),
    );
    assert_eq!(score, workload);
    assert_eq!(workload.class().as_str(), "kubernetes");

    // The spec the driver gets: placeholders resolved, the password a secret.
    let mut spec = serde_json::to_value(&workload).unwrap();
    let variables = &mut spec["containers"]["web"]["variables"];
    for (key, value) in [
        ("BUCKET", "openporch-0123"),
        ("PGHOST", "db.internal"),
        ("PGPORT", "5432"),
        ("PGDATABASE", "shop"),
        ("PGUSER", "shop"),
        ("PGPASSWORD", "pg-password-1"),
    ] {
        assert!(variables[key].as_str().unwrap().starts_with("${resources."));
        variables[key] = json!(value);
    }
    preflight(&spec).unwrap();
    let secret = vec![vec![
        "containers".to_owned(),
        "web".to_owned(),
        "variables".to_owned(),
        "PGPASSWORD".to_owned(),
    ]];
    let mut input = input(&spec, &secret);
    input.workload = "web-container";
    let rendered = render(&input).unwrap();
    let kinds: Vec<&str> = rendered
        .objects
        .iter()
        .map(|o| o["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["Secret", "ConfigMap", "Deployment", "Service"]);
    let text = serde_json::to_string(&rendered.objects).unwrap();
    let config = &rendered.objects[1]["data"];
    assert!(
        config
            .as_object()
            .unwrap()
            .values()
            .any(|v| v.as_str().unwrap().contains("def sign_in")),
        "{config}"
    );
    let deployment = &rendered.objects[2];
    let container = &deployment["spec"]["template"]["spec"]["containers"][0];
    assert_eq!(container["command"], json!(["python", "/app/server.py"]));
    assert_eq!(container["readinessProbe"]["httpGet"]["path"], "/health");
    // The password only in the Secret, base64-encoded.
    assert!(!text.contains("pg-password-1"), "{text}");
}
