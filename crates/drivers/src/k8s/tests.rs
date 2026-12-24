use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use openporch_core::ids::Guresid;
use serde_json::{Map, Value, json};

use super::*;
use crate::{
    DeleteOutcome, Driver, DriverContext, DriverRequest, LogSink, Observation, Operation, Plan,
    PutOutcome, SecretMap,
};

const CA: &str = include_str!("testdata/ca.pem");

fn object(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        other => panic!("not an object: {other}"),
    }
}

fn request(values: Value, secrets: Value) -> DriverRequest {
    DriverRequest {
        guresid: Guresid::new("0123456789abcdef0123456789abcdef").unwrap(),
        operation: Operation {
            id: "op-1".into(),
            fingerprint: "f1".into(),
        },
        resource_type: "k8s-cluster".into(),
        resource: Map::new(),
        resource_secrets: SecretMap::default(),
        resource_secret_paths: Vec::new(),
        values: object(values),
        secrets: SecretMap::new(object(secrets)),
        credentials: None,
        context: DriverContext::default(),
        cookie: None,
        permit: None,
        pin: None,
        log: LogSink::default(),
        manifests: Vec::new(),
    }
}

/// 2026-12-24T10:00:00Z.
fn at_ten() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_798_106_400)
}

// Known-good tokens, made by botocore's SigV4 query signer for the same
// request `aws eks get-token` presigns, at 2026-12-24T10:00:00Z.
const TOKEN_STATIC_KEYS: &str = "k8s-aws-v1.aHR0cHM6Ly9zdHMuZXUtbm9ydGgtMS5hbWF6b25hd3MuY29tLz9BY3Rpb249R2V0Q2FsbGVySWRlbnRpdHkmVmVyc2lvbj0yMDExLTA2LTE1JlgtQW16LUFsZ29yaXRobT1BV1M0LUhNQUMtU0hBMjU2JlgtQW16LUNyZWRlbnRpYWw9QUtJREVYQU1QTEUlMkYyMDI2MTIyNCUyRmV1LW5vcnRoLTElMkZzdHMlMkZhd3M0X3JlcXVlc3QmWC1BbXotRGF0ZT0yMDI2MTIyNFQxMDAwMDBaJlgtQW16LUV4cGlyZXM9NjAmWC1BbXotU2lnbmVkSGVhZGVycz1ob3N0JTNCeC1rOHMtYXdzLWlkJlgtQW16LVNpZ25hdHVyZT01YzYzNzQ5MGRlYzc0YTI5NTQyNDMzZTM4NzRkZmQ2NDBhNWRkMTY1Zjc4ZTI3ZGUyNTcyOTRmNWU1OTg1MTcy";
const TOKEN_SESSION: &str = "k8s-aws-v1.aHR0cHM6Ly9zdHMudXMtZWFzdC0xLmFtYXpvbmF3cy5jb20vP0FjdGlvbj1HZXRDYWxsZXJJZGVudGl0eSZWZXJzaW9uPTIwMTEtMDYtMTUmWC1BbXotQWxnb3JpdGhtPUFXUzQtSE1BQy1TSEEyNTYmWC1BbXotQ3JlZGVudGlhbD1BU0lBRVhBTVBMRSUyRjIwMjYxMjI0JTJGdXMtZWFzdC0xJTJGc3RzJTJGYXdzNF9yZXF1ZXN0JlgtQW16LURhdGU9MjAyNjEyMjRUMTAwMDAwWiZYLUFtei1FeHBpcmVzPTYwJlgtQW16LVNpZ25lZEhlYWRlcnM9aG9zdCUzQngtazhzLWF3cy1pZCZYLUFtei1TZWN1cml0eS1Ub2tlbj1Gd29HWlhJdllYZHpFWEFNUExFJTJGdG9rZW4lMkJ3aXRoJTNEY2hhcnMmWC1BbXotU2lnbmF0dXJlPTY3NDA5MWY3OTc1MjI0OGEzMGU2ZmFlNjFjYzEyZDMyMTljZDA2ZjllZGY2MzZiNTA0ZWJjZjUzZjlmZmU2Yjk";

#[test]
fn eks_tokens_match_known_vectors() {
    let secret = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";
    let token = eks_token("AKIDEXAMPLE", secret, None, "shop", "eu-north-1", at_ten()).unwrap();
    assert_eq!(token, TOKEN_STATIC_KEYS);
    let token = eks_token(
        "ASIAEXAMPLE",
        secret,
        Some("FwoGZXIvYXdzEXAMPLE/token+with=chars"),
        "shop-prod",
        "us-east-1",
        at_ten(),
    )
    .unwrap();
    assert_eq!(token, TOKEN_SESSION);

    // The token is a presigned GetCallerIdentity URL with the cluster header
    // signed and a 60 second expiry.
    let url = URL_SAFE_NO_PAD
        .decode(token.strip_prefix("k8s-aws-v1.").unwrap())
        .unwrap();
    let url = String::from_utf8(url).unwrap();
    assert!(url.starts_with("https://sts.us-east-1.amazonaws.com/?Action=GetCallerIdentity&"));
    assert!(url.contains("X-Amz-SignedHeaders=host%3Bx-k8s-aws-id"));
    assert!(url.contains("X-Amz-Expires=60"));
}

#[test]
fn china_tokens_presign_the_china_partition() {
    let token = eks_token("AKID", "secret", None, "c", "cn-north-1", at_ten()).unwrap();
    let url = URL_SAFE_NO_PAD
        .decode(token.strip_prefix("k8s-aws-v1.").unwrap())
        .unwrap();
    assert!(
        String::from_utf8(url)
            .unwrap()
            .starts_with("https://sts.cn-north-1.amazonaws.com.cn/?")
    );
}

#[tokio::test]
async fn static_inputs_are_checked_before_any_call() {
    let driver = StaticCluster::new();
    let cases = [
        (
            json!({"server": "http://cluster.example:6443"}),
            json!({"token": "t"}),
            "must be an https:// URL",
        ),
        (json!({}), json!({"token": "t"}), "needs the input `server`"),
        (
            json!({"server": "https://c.example"}),
            json!({}),
            "needs a secret input `token`",
        ),
        (
            json!({"server": "https://c.example"}),
            json!({"token": "t", "client_cert": CA, "client_key": "k"}),
            "not both",
        ),
        (
            json!({"server": "https://c.example"}),
            json!({"client_cert": CA}),
            "go together",
        ),
        (
            json!({"server": "https://c.example", "ca_data": "bm90IHBlbQ=="}),
            json!({"token": "t"}),
            "does not decode to PEM",
        ),
        (
            json!({"server": "https://c.example", "kubeconfig": "x"}),
            json!({"token": "t"}),
            "unknown `openporch/k8s-cluster-static` input `kubeconfig`",
        ),
        (
            json!({"server": "https://c.example"}),
            json!({"password": "p"}),
            "unknown `openporch/k8s-cluster-static` secret input `password`",
        ),
    ];
    for (values, secrets, expected) in cases {
        let req = request(values.clone(), secrets.clone());
        let e = driver.put(&req).await.unwrap_err();
        assert!(
            matches!(e, DriverError::Invalid { .. }) && e.to_string().contains(expected),
            "{values} {secrets}: {e}"
        );
        assert!(driver.plan(&req).await.is_err());
    }

    let mut req = request(
        json!({"server": "https://c.example"}),
        json!({"token": "t"}),
    );
    req.resource_type = "postgres".into();
    let e = driver.put(&req).await.unwrap_err();
    assert!(e.to_string().contains("only `k8s-cluster`"), "{e}");
}

#[tokio::test]
async fn static_clusters_preview_no_effects_and_delete_leaves_the_cluster() {
    let driver = StaticCluster::new();
    let req = request(
        json!({"server": "https://c.example", "ca_data": STANDARD.encode(CA)}),
        json!({"token": "t"}),
    );
    assert_eq!(driver.plan(&req).await.unwrap(), Plan::NoEffects);
    assert_eq!(driver.plan_delete(&req).await.unwrap(), Plan::NoEffects);
    assert_eq!(driver.delete(&req).await.unwrap(), DeleteOutcome::Deleted);
}

#[tokio::test]
async fn an_unreachable_static_cluster_is_a_temporary_failure() {
    let driver = StaticCluster::new();
    // Nothing listens on port 9 of localhost.
    let req = request(
        json!({"server": "https://127.0.0.1:9", "ca_data": CA}),
        json!({"token": "secret-token"}),
    );
    let e = driver.put(&req).await.unwrap_err();
    assert!(e.is_retryable(), "{e}");
    assert!(!e.to_string().contains("secret-token"), "{e}");
    // Observing retries too, rather than marking the resource failed.
    assert!(driver.get(&req).await.unwrap_err().is_retryable());
}

#[test]
fn definitions_are_checked_without_calls() {
    let check = crate::check_definition_inputs;
    let refs = object(json!({"token": {"store": "builtin", "ref": "k8s/token"}}));
    check(
        "openporch/k8s-cluster-static",
        &object(json!({"server": "https://c.example", "ca_data": CA})),
        &refs,
    )
    .unwrap();
    // Placeholders are checked when the definition runs.
    check(
        "openporch/k8s-cluster-static",
        &object(json!({"server": "${resources.dns.outputs.host}"})),
        &refs,
    )
    .unwrap();
    let e = check(
        "openporch/k8s-cluster-static",
        &object(json!({"server": "http://c.example"})),
        &refs,
    )
    .unwrap_err();
    assert!(e.contains("https://"), "{e}");
    let e = check(
        "openporch/k8s-cluster-static",
        &object(json!({"server": "https://c.example", "ca_data": "-----BEGIN CERTIFICATE-----\nbm90IGEgY2VydA==\n-----END CERTIFICATE-----\n"})),
        &refs,
    )
    .unwrap_err();
    assert!(e.contains("ca_data"), "{e}");
    let e = check(
        "openporch/k8s-cluster-static",
        &object(json!({"server": "https://c"})),
        &Map::new(),
    )
    .unwrap_err();
    assert!(e.contains("token"), "{e}");

    check(
        "openporch/k8s-cluster-eks",
        &object(json!({"name": "shop", "region": "eu-north-1", "loadbalancer": "lb.example"})),
        &Map::new(),
    )
    .unwrap();
    for (values, expected) in [
        (json!({"region": "eu-north-1"}), "needs the input `name`"),
        (json!({"name": ""}), "needs the input `name`"),
        (json!({"name": null}), "needs the input `name`"),
        (json!({"name": "../x"}), "not an EKS cluster name"),
        (json!({"name": "shop", "region": "EU"}), "not an AWS region"),
        (json!({"name": "shop", "server": "x"}), "unknown"),
    ] {
        let e = check(
            "openporch/k8s-cluster-eks",
            &object(values.clone()),
            &Map::new(),
        )
        .unwrap_err();
        assert!(e.contains(expected), "{values}: {e}");
    }
    let e = check(
        "openporch/k8s-cluster-eks",
        &object(json!({"name": "shop"})),
        &refs,
    )
    .unwrap_err();
    assert!(e.contains("no secret inputs"), "{e}");
}

/// What the fake EKS API saw and answers.
#[derive(Default)]
struct FakeEks {
    seen: Mutex<Vec<(String, String)>>,
    status: Mutex<String>,
}

async fn describe(
    State(fake): State<Arc<FakeEks>>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    fake.seen.lock().unwrap().push((name.clone(), auth));
    if name != "shop" {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(
                json!({"message": "No cluster found for name: missing.", "__type": "ResourceNotFoundException"}),
            ),
        );
    }
    let status = fake.status.lock().unwrap().clone();
    (
        StatusCode::OK,
        axum::Json(json!({"cluster": {
            "name": "shop",
            "arn": "arn:aws:eks:eu-north-1:123456789012:cluster/shop",
            "endpoint": "https://ABCDEF.gr7.eu-north-1.eks.amazonaws.com",
            "status": status,
            "certificateAuthority": {"data": STANDARD.encode(CA)},
        }})),
    )
}

async fn fake_eks() -> (Arc<FakeEks>, String) {
    let fake = Arc::new(FakeEks::default());
    *fake.status.lock().unwrap() = "ACTIVE".into();
    let app = Router::new()
        .route("/clusters/{name}", get(describe))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (fake, format!("http://{addr}"))
}

fn credentials() -> SecretMap {
    SecretMap::new(object(json!({
        "AccessKeyId": "ASIAEXAMPLE",
        "SecretAccessKey": "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
        "SessionToken": "session",
        "Region": "eu-north-1",
    })))
}

#[tokio::test]
async fn eks_clusters_are_described_with_the_account_and_get_a_token() {
    let (fake, endpoint) = fake_eks().await;
    let driver = Eks::new(EksConfig {
        endpoint: Some(endpoint),
    });
    let mut req = request(
        json!({"name": "shop", "loadbalancer": "lb.example.com"}),
        json!({}),
    );
    req.credentials = Some(credentials());
    let PutOutcome::Ready { outputs, .. } = driver.put(&req).await.unwrap() else {
        panic!("not ready")
    };
    assert_eq!(
        Value::Object(outputs.values.clone()),
        json!({
            "name": "shop",
            "server": "https://ABCDEF.gr7.eu-north-1.eks.amazonaws.com",
            "ca_data": STANDARD.encode(CA),
            "region": "eu-north-1",
            "loadbalancer": "lb.example.com",
        })
    );
    let token = outputs.secrets.expose()["token"].as_str().unwrap();
    assert!(token.starts_with("k8s-aws-v1."), "{token}");
    assert_eq!(outputs.secrets.keys().collect::<Vec<_>>(), ["token"]);
    assert_eq!(
        outputs.footprint.external_ids,
        ["arn:aws:eks:eu-north-1:123456789012:cluster/shop"]
    );
    // Signed for EKS in the account's region with its keys.
    let (name, auth) = fake.seen.lock().unwrap()[0].clone();
    assert_eq!(name, "shop");
    assert!(auth.contains("Credential=ASIAEXAMPLE/"), "{auth}");
    assert!(auth.contains("/eu-north-1/eks/aws4_request"), "{auth}");

    // Observing mints a fresh token for later readers.
    assert!(matches!(
        driver.get(&req).await.unwrap(),
        Observation::Ready { .. }
    ));
    assert_eq!(driver.plan(&req).await.unwrap(), Plan::NoEffects);
    assert_eq!(driver.delete(&req).await.unwrap(), DeleteOutcome::Deleted);
    assert_eq!(
        fake.seen.lock().unwrap().len(),
        2,
        "plan and delete call nothing"
    );
}

#[tokio::test]
async fn eks_failures_say_what_is_wrong() {
    let (fake, endpoint) = fake_eks().await;
    let driver = Eks::new(EksConfig {
        endpoint: Some(endpoint),
    });

    let req = request(json!({"name": "shop"}), json!({}));
    let e = driver.put(&req).await.unwrap_err();
    assert!(e.to_string().contains("needs a `driver_account`"), "{e}");

    let mut req = request(
        json!({"name": "missing", "region": "eu-north-1"}),
        json!({}),
    );
    req.credentials = Some(credentials());
    let e = driver.put(&req).await.unwrap_err();
    assert!(
        matches!(e, DriverError::Invalid { .. })
            && e.to_string().contains("HTTP 404 ResourceNotFoundException"),
        "{e}"
    );
    assert!(matches!(
        driver.get(&req).await.unwrap(),
        Observation::Failed { .. }
    ));

    let mut req = request(json!({"name": "shop"}), json!({}));
    req.credentials = Some(credentials());
    *fake.status.lock().unwrap() = "CREATING".into();
    assert!(driver.put(&req).await.unwrap_err().is_retryable());
    *fake.status.lock().unwrap() = "FAILED".into();
    let e = driver.put(&req).await.unwrap_err();
    assert!(e.to_string().contains("is FAILED"), "{e}");
    // No credential appears in any error.
    let e = e.to_string();
    assert!(!e.contains("wJalr") && !e.contains("session"), "{e}");
}

#[test]
fn cluster_outputs_read_back_as_access() {
    let access = ClusterAccess::from_outputs(
        &object(json!({"name": "c", "server": "https://c.example", "ca_data": CA})),
        &object(json!({"token": "t"})),
    )
    .unwrap();
    assert_eq!(access.auth, ClusterAuth::Token("t".into()));
    assert_eq!(format!("{:?}", access.auth), "Token([REDACTED])");
    KubeClient::new(&access).unwrap();
}

#[test]
fn builtins_include_the_cluster_drivers() {
    let registry = crate::DriverRegistry::with_builtins();
    for id in ["openporch/k8s-cluster-static", "openporch/k8s-cluster-eks"] {
        let d = registry.get(id).unwrap();
        assert!(d.info().capabilities.targets.resources);
        assert!(!d.info().capabilities.targets.workloads);
        assert!(openporch_core::catalog::BUILTIN_DRIVERS.contains(&id));
    }
}

/// A static cluster against a real API server, such as kind. Set
/// `OPENPORCH_TEST_K8S_SERVER`, `OPENPORCH_TEST_K8S_CA_DATA` (base64 PEM, as in
/// a kubeconfig) and `OPENPORCH_TEST_K8S_TOKEN` (a service account token), and
/// optionally `OPENPORCH_TEST_K8S_CLIENT_CERT` and `OPENPORCH_TEST_K8S_CLIENT_KEY`.
/// `docs/drivers/k8s-cluster.md` shows how CI sets them up with kind.
#[tokio::test]
#[ignore = "needs a Kubernetes API server"]
async fn real_static_cluster() {
    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
    let server = env("OPENPORCH_TEST_K8S_SERVER");
    let ca = env("OPENPORCH_TEST_K8S_CA_DATA");
    let token = env("OPENPORCH_TEST_K8S_TOKEN");
    let driver = StaticCluster::new();

    let req = request(
        json!({"name": "kind", "server": server, "ca_data": ca}),
        json!({"token": token}),
    );
    let PutOutcome::Ready { outputs, .. } = driver.put(&req).await.unwrap() else {
        panic!("not ready")
    };
    assert_eq!(outputs.values["name"], "kind");
    assert_eq!(outputs.values["server"], server.as_str());
    assert_eq!(outputs.secrets.expose()["token"], token.as_str());
    assert!(matches!(
        driver.get(&req).await.unwrap(),
        Observation::Ready { .. }
    ));

    // A wrong token is refused for good, and the error does not show it.
    let req = request(
        json!({"server": server, "ca_data": ca}),
        json!({"token": "not-a-valid-token"}),
    );
    let e = driver.put(&req).await.unwrap_err();
    assert!(
        matches!(e, DriverError::Invalid { .. }) && e.to_string().contains("HTTP 401"),
        "{e}"
    );
    assert!(!e.to_string().contains("not-a-valid-token"));
    assert!(matches!(
        driver.get(&req).await.unwrap(),
        Observation::Failed { .. }
    ));

    // The server's certificate must chain to the given CA.
    let req = request(
        json!({"server": server, "ca_data": CA}),
        json!({"token": token}),
    );
    let e = driver.put(&req).await.unwrap_err();
    assert!(e.to_string().contains("could not be reached"), "{e}");

    if let (Ok(cert), Ok(key)) = (
        std::env::var("OPENPORCH_TEST_K8S_CLIENT_CERT"),
        std::env::var("OPENPORCH_TEST_K8S_CLIENT_KEY"),
    ) {
        let req = request(
            json!({"server": server, "ca_data": ca}),
            json!({"client_cert": cert, "client_key": key}),
        );
        let PutOutcome::Ready { outputs, .. } = driver.put(&req).await.unwrap() else {
            panic!("not ready")
        };
        assert!(outputs.secrets.expose().contains_key("client_key"));
    }
}

#[test]
fn cluster_messages_never_echo_the_token() {
    let access = ClusterAccess {
        server: "https://c.example".into(),
        ca_data: Some(CA.into()),
        auth: ClusterAuth::Token("secret-token".into()),
    };
    let client = KubeClient::new(&access).unwrap();
    let message = client.status_message(&json!({"message": "bad header: Bearer secret-token"}));
    assert_eq!(message, "bad header: Bearer [REDACTED]");
}
