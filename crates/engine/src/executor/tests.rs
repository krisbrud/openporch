//! The local executor behind the planner, with fake drivers, a fake STS and the
//! built-in secret store: secret-use checks before every read, secret outputs
//! as references, credentials and their target, permits for destructive or
//! unknown plans, cookies and redaction.

use std::sync::Mutex;

use base64::Engine as _;
use openporch_core::catalog::{ClassRegistry, builtin_types};
use openporch_core::graph::{GraphInput, build_graph};
use openporch_core::ids::{Descriptor, Guresid};
use openporch_core::model::{CloudAccount, ResourceDefinition};
use openporch_core::placeholder::SharedValue;
use openporch_core::sets::DeploymentSet;
use openporch_core::workload::Workload;
use openporch_drivers::{
    Capabilities, DeleteOutcome, DriverFuture, DriverInfo, DriverOutputs, Observation, PutOutcome,
    Targets,
};
use openporch_store::secrets::{BuiltinSecretStore, MasterKey};
use openporch_store::{
    AuditIntent, DeploymentKind, DeploymentRequest, NewGrant, Ownership, SqliteStore, Store,
};
use serde_json::json;

use super::*;
use crate::cloud::{
    AssumeRole, AwsCredentials, CallerIdentity, EcrDigest, EcrImage, Latest, S3Object, S3Version,
    Sts,
};
use crate::cloud::{SecretService, external_secret};
use crate::planner::{
    Deployment, JobInputs, JobLog, Limits, NoPermits, Observed, Outcome, Planner,
};
use openporch_store::secrets::BoxFuture;

const ORG: &str = "acme";
const DB: &str = "postgres.default#modules.web.externals.db";
const WORKLOAD: &str = "workload.default#modules.web";

/// Plaintexts: the definition's master password, the shared API token, the
/// cloud account's secret key and the password the driver generates.
const MASTER: &str = "master-plaintext-31";
const TOKEN: &str = "token-plaintext-59";
const ACCOUNT_KEY: &str = "account-key-plaintext-73";
const PASSWORD: &str = "password-plaintext-47";
/// The password the driver reports when observed anew.
const FRESH: &str = "fresh-plaintext-61";
/// The plaintext of `prod/db-password` in the AWS store.
const EXTERNAL: &str = "external-plaintext-89";

const WEB: &str = r#"
apiVersion: openporch.dev/v1
kind: Workload
metadata: {name: web}
containers:
  web:
    image: nginx
    variables:
      DB_HOST: "${resources.db.host}"
      DB_PASSWORD: "${resources.db.password}"
      AUTH: "Bearer ${values.API_TOKEN}"
resources:
  db: {type: postgres}
"#;

/// A driver that records its calls and answers as told. It generates a
/// password, returns it as a secret output and counts its cookie up.
#[derive(Debug)]
struct FakeDriver {
    info: DriverInfo,
    plan: Mutex<Plan>,
    plan_delete: Mutex<Plan>,
    /// Fails `put` with this error, after logging the secrets it received.
    fail: Mutex<Option<String>>,
    puts: Mutex<Vec<DriverRequest>>,
    deletes: Mutex<Vec<DriverRequest>>,
    /// `get` cannot tell, and says so with the secrets it received.
    unsure: Mutex<bool>,
    /// The cookie `get` returns.
    observed_cookie: Mutex<Option<Cookie>>,
    /// `get` fails, returning that cookie all the same.
    get_fails: Mutex<bool>,
    /// The pins checked; a pin naming commit `lost` is refused.
    pin_checks: Mutex<Vec<DriverRequest>>,
    /// `put` and `delete` answer as a conflicting operation, with the next
    /// cookie, as an HTTP driver's 409 does.
    conflict: Mutex<bool>,
    gets: Mutex<Vec<DriverRequest>>,
    /// The manifests `put` returns for resources other than workloads.
    manifests: Mutex<Vec<openporch_drivers::Manifest>>,
    /// The password `get` reports, when it differs from the one `put` made,
    /// as a short-lived credential does.
    observed_password: Mutex<Option<String>>,
    /// Whether its secret outputs count as short-lived, so that resources
    /// using them observe it first.
    short_lived: Mutex<bool>,
}

impl FakeDriver {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            info: DriverInfo {
                id: "test/fake".into(),
                protocol_version: "builtin".into(),
                cookie_version: 1,
                input_schema: json!({"type": "object"}),
                output_schema: json!({"type": "object"}),
                capabilities: Capabilities {
                    targets: Targets {
                        resources: true,
                        workloads: true,
                        triggers: false,
                    },
                    observe: true,
                    recover: true,
                    preview: true,
                    cancel: false,
                },
            },
            plan: Mutex::new(Plan::NoEffects),
            plan_delete: Mutex::new(Plan::NoEffects),
            fail: Mutex::new(None),
            puts: Mutex::new(Vec::new()),
            deletes: Mutex::new(Vec::new()),
            unsure: Mutex::new(false),
            observed_cookie: Mutex::default(),
            get_fails: Mutex::default(),
            pin_checks: Mutex::new(Vec::new()),
            conflict: Mutex::new(false),
            gets: Mutex::new(Vec::new()),
            manifests: Mutex::new(Vec::new()),
            observed_password: Mutex::new(None),
            short_lived: Mutex::new(false),
        })
    }

    /// The cookie after `req`'s: `n=1`, `n=2` and so on.
    fn next_cookie(req: &DriverRequest) -> Result<Cookie, DriverError> {
        let n = req
            .cookie
            .as_ref()
            .and_then(|c| c.data.strip_prefix("n=")?.parse::<u32>().ok())
            .unwrap_or(0);
        Cookie::new(1, format!("n={}", n + 1))
    }

    /// The conflict `put` and `delete` answer with when told to.
    fn conflict(&self, req: &DriverRequest) -> Option<DriverError> {
        if !*self.conflict.lock().unwrap() {
            return None;
        }
        let cookie = Self::next_cookie(req).ok();
        Some(
            DriverError::Uncertain(
                "the driver reports a conflicting operation (409), so the resource is \
                 observed before it is changed again"
                    .into(),
            )
            .with_cookie(cookie),
        )
    }

    fn puts(&self) -> Vec<DriverRequest> {
        self.puts.lock().unwrap().clone()
    }

    fn outputs(req: &DriverRequest) -> DriverOutputs {
        let mut values = Map::new();
        values.insert("host".into(), json!("db.internal"));
        let mut secrets = Map::new();
        secrets.insert("password".into(), json!(PASSWORD));
        DriverOutputs {
            values,
            secrets: SecretMap::new(secrets),
            manifests: Vec::new(),
            footprint: Box::new(openporch_drivers::Footprint {
                backend: Some(format!("fake://{}", req.guresid)),
                external_ids: vec![format!("arn:fake:{}", req.guresid)],
                // The version it ran: the one it was given, or its own.
                pin: Some(req.pin.clone().unwrap_or_else(|| json!({"commit": "tip"}))),
            }),
        }
    }
}

/// Every secret value a request carries.
fn secret_values(req: &DriverRequest) -> Vec<String> {
    let mut out = Vec::new();
    for map in [&req.secrets, &req.resource_secrets] {
        for v in map.expose().values() {
            out.push(v.as_str().map_or_else(|| v.to_string(), str::to_owned));
        }
    }
    out
}

impl Driver for FakeDriver {
    fn info(&self) -> &DriverInfo {
        &self.info
    }

    fn short_lived_secrets(&self) -> bool {
        *self.short_lived.lock().unwrap()
    }

    fn plan<'a>(&'a self, _req: &'a DriverRequest) -> DriverFuture<'a, Plan> {
        let plan = self.plan.lock().unwrap().clone();
        Box::pin(async move { Ok(plan) })
    }

    fn plan_delete<'a>(&'a self, _req: &'a DriverRequest) -> DriverFuture<'a, Plan> {
        let plan = self.plan_delete.lock().unwrap().clone();
        Box::pin(async move { Ok(plan) })
    }

    fn check_pin<'a>(&'a self, req: &'a DriverRequest) -> DriverFuture<'a, ()> {
        self.pin_checks.lock().unwrap().push(req.clone());
        Box::pin(async move {
            if req.pin == Some(json!({"commit": "lost"})) {
                return Err(DriverError::Invalid {
                    code: Some("FAKE-2".into()),
                    message: format!(
                        "commit `lost` can no longer be fetched with {}",
                        secret_values(req).join(", ")
                    ),
                });
            }
            Ok(())
        })
    }

    fn put<'a>(&'a self, req: &'a DriverRequest) -> DriverFuture<'a, PutOutcome> {
        self.puts.lock().unwrap().push(req.clone());
        let fail = self.fail.lock().unwrap().clone();
        let conflict = self.conflict(req);
        let manifests = if req.resource_type == "workload" {
            Vec::new()
        } else {
            self.manifests.lock().unwrap().clone()
        };
        Box::pin(async move {
            if let Some(conflict) = conflict {
                return Err(conflict);
            }
            let secrets = secret_values(req).join(", ");
            if let Some(fail) = fail {
                // As a careless driver does: the secrets in its log and error.
                req.log.line(&format!("connecting with {secrets}"));
                return Err(DriverError::Invalid {
                    code: Some("FAKE-1".into()),
                    message: format!("{fail}: {secrets}"),
                });
            }
            Ok(PutOutcome::Ready {
                outputs: DriverOutputs {
                    manifests,
                    ..Self::outputs(req)
                },
                cookie: Some(Self::next_cookie(req)?),
            })
        })
    }

    fn get<'a>(&'a self, req: &'a DriverRequest) -> DriverFuture<'a, Observation> {
        self.gets.lock().unwrap().push(req.clone());
        let unsure = *self.unsure.lock().unwrap();
        let cookie = self.observed_cookie.lock().unwrap().clone();
        let fails = *self.get_fails.lock().unwrap();
        let observed_password = self.observed_password.lock().unwrap().clone();
        Box::pin(async move {
            if fails {
                return Err(DriverError::Transient {
                    message: "unavailable".into(),
                    retry_after: None,
                }
                .with_cookie(cookie));
            }
            if unsure {
                return Ok(Observation::Unknown {
                    reason: format!("cannot tell with {}", secret_values(req).join(", ")),
                    cookie,
                });
            }
            // Everything the `postgres` type requires, so that a creation
            // found finished can be recorded.
            let mut outputs = Self::outputs(req);
            outputs.values.insert("name".into(), json!("shop"));
            outputs.values.insert("port".into(), json!(5432));
            let mut secrets = outputs.secrets.expose().clone();
            secrets.insert("username".into(), json!("shop"));
            if let Some(p) = observed_password {
                secrets.insert("password".into(), json!(p));
            }
            outputs.secrets = SecretMap::new(secrets);
            Ok(Observation::Ready { outputs, cookie })
        })
    }

    /// Which of the passwords the workload received, and, as a careless
    /// driver might, the secret itself.
    fn status<'a>(&'a self, req: &'a DriverRequest) -> DriverFuture<'a, Value> {
        Box::pin(async move {
            let secrets = secret_values(req).join(", ");
            Ok(json!({
                "fresh": secrets.contains(FRESH),
                "stored": secrets.contains(PASSWORD),
                "echo": secrets,
            }))
        })
    }

    fn delete<'a>(&'a self, req: &'a DriverRequest) -> DriverFuture<'a, DeleteOutcome> {
        self.deletes.lock().unwrap().push(req.clone());
        let conflict = self.conflict(req);
        Box::pin(async move {
            match conflict {
                Some(conflict) => Err(conflict),
                None => Ok(DeleteOutcome::Deleted),
            }
        })
    }
}

/// An STS whose caller identity reports `account`.
struct FakeSts {
    account: Mutex<String>,
    /// The objects checked, with the access key they were checked with. A
    /// version named `gone` does not exist.
    objects: Mutex<Vec<(Option<String>, String)>>,
    /// Secrets written to AWS stores, by name.
    written: Mutex<BTreeMap<String, String>>,
    /// The create ID tag of secrets in AWS stores, by name.
    tags: Mutex<BTreeMap<String, String>>,
    /// When set, a read forgets every record of external secrets first, as a
    /// store repointed between authorization and the read would.
    repoint_on_read: Mutex<Option<sqlx::SqlitePool>>,
}

impl Sts for FakeSts {
    fn write_secret<'a>(
        &'a self,
        credentials: &'a AwsCredentials,
        secret: &'a crate::cloud::AwsSecret,
        value: &'a SecretValue,
        _org: &'a str,
        create_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<String>, CloudError>> {
        self.objects.lock().unwrap().push((
            Some(credentials.access_key_id.clone()),
            format!(
                "{} {secret}",
                if create_id.is_some() {
                    "create"
                } else {
                    "write"
                }
            ),
        ));
        let mut written = self.written.lock().unwrap();
        // Creating a secret that exists leaves it as it is.
        let version = match create_id {
            Some(_) if written.contains_key(&secret.name) => None,
            Some(id) => {
                written.insert(secret.name.clone(), value.expose().to_owned());
                self.tags
                    .lock()
                    .unwrap()
                    .insert(secret.name.clone(), id.to_owned());
                Some("v1".to_owned())
            }
            None => {
                written.insert(secret.name.clone(), value.expose().to_owned());
                Some("v2".to_owned())
            }
        };
        Box::pin(async move { Ok(version) })
    }

    fn secret_tag<'a>(
        &'a self,
        _credentials: &'a AwsCredentials,
        secret: &'a crate::cloud::AwsSecret,
        key: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, CloudError>> {
        assert_eq!(key, crate::cloud::CREATE_ID_TAG);
        let tag = self.tags.lock().unwrap().get(&secret.name).cloned();
        Box::pin(async move { Ok(tag) })
    }

    fn assume_role(
        &self,
        _request: AssumeRole,
    ) -> BoxFuture<'_, Result<AwsCredentials, CloudError>> {
        Box::pin(async { Err(CloudError::Unavailable("no roles in tests".into())) })
    }

    fn caller_identity<'a>(
        &'a self,
        _credentials: &'a AwsCredentials,
    ) -> BoxFuture<'a, Result<CallerIdentity, CloudError>> {
        let account = self.account.lock().unwrap().clone();
        Box::pin(async move {
            if account == "revoked" {
                return Err(CloudError::Rejected(
                    "STS GetCallerIdentity failed: InvalidClientTokenId".into(),
                ));
            }
            Ok(CallerIdentity {
                arn: format!("arn:aws:iam::{account}:user/openporch"),
                account,
                user_id: "AIDATEST".into(),
            })
        })
    }

    fn object_exists<'a>(
        &'a self,
        credentials: Option<&'a AwsCredentials>,
        object: &'a S3Version,
    ) -> BoxFuture<'a, Result<bool, CloudError>> {
        self.objects.lock().unwrap().push((
            credentials.map(|c| c.access_key_id.clone()),
            object.to_string(),
        ));
        let exists = object.version != "gone";
        Box::pin(async move { Ok(exists) })
    }

    /// Bucket `artifacts` keeps versions (`v7`), `plain` does not, and
    /// nothing else exists.
    fn latest_version<'a>(
        &'a self,
        credentials: Option<&'a AwsCredentials>,
        object: &'a S3Object,
    ) -> BoxFuture<'a, Result<Latest, CloudError>> {
        self.objects.lock().unwrap().push((
            credentials.map(|c| c.access_key_id.clone()),
            object.to_string(),
        ));
        let latest = match object.bucket.as_str() {
            "artifacts" => Latest::Version("v7".into()),
            "plain" => Latest::Unversioned,
            _ => Latest::Missing,
        };
        Box::pin(async move { Ok(latest) })
    }
    /// Repository `web` has tag `1`; nothing else exists.
    fn image_digest<'a>(
        &'a self,
        credentials: &'a AwsCredentials,
        image: &'a EcrImage,
    ) -> BoxFuture<'a, Result<Option<String>, CloudError>> {
        self.objects
            .lock()
            .unwrap()
            .push((Some(credentials.access_key_id.clone()), image.to_string()));
        let digest = (image.repository == "web" && image.tag == "1")
            .then(|| format!("sha256:{}", "ab".repeat(32)));
        Box::pin(async move { Ok(digest) })
    }
    /// Secrets Manager holds `prod/db-password`; reading `down/...` fails as an
    /// unreachable service, and nothing else exists.
    fn read_secret<'a>(
        &'a self,
        credentials: &'a AwsCredentials,
        secret: &'a crate::cloud::AwsSecret,
    ) -> BoxFuture<'a, Result<Option<SecretValue>, CloudError>> {
        self.objects
            .lock()
            .unwrap()
            .push((Some(credentials.access_key_id.clone()), secret.to_string()));
        let written = self.written.lock().unwrap().get(&secret.name).cloned();
        let found = if let Some(value) = written {
            Ok(Some(SecretValue::new(value)))
        } else if secret.name.starts_with("down/") {
            Err(CloudError::Unavailable(
                "secretsmanager.GetSecretValue could not reach the service".into(),
            ))
        } else {
            Ok((secret.name == "prod/db-password").then(|| SecretValue::new(EXTERNAL)))
        };
        let repoint = self.repoint_on_read.lock().unwrap().clone();
        Box::pin(async move {
            if let Some(pool) = repoint {
                sqlx::query("DELETE FROM external_secrets")
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            found
        })
    }
    /// Every digest exists except one of zeros.
    fn image_exists<'a>(
        &'a self,
        credentials: &'a AwsCredentials,
        image: &'a EcrDigest,
    ) -> BoxFuture<'a, Result<bool, CloudError>> {
        self.objects
            .lock()
            .unwrap()
            .push((Some(credentials.access_key_id.clone()), image.to_string()));
        let exists = image.digest != format!("sha256:{}", "0".repeat(64));
        Box::pin(async move { Ok(exists) })
    }
}

/// Records each permit check and answers it.
#[derive(Debug, Default)]
struct Permits {
    allow: bool,
    asked: Mutex<Vec<(DestructiveAction, Option<String>)>>,
}

impl PermitCheck for Permits {
    fn check<'a>(
        &'a self,
        req: PermitRequest<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        self.asked
            .lock()
            .unwrap()
            .push((req.action, req.plan.map(str::to_owned)));
        let allow = self.allow;
        Box::pin(async move {
            if allow {
                Ok(())
            } else {
                Err("no permit covers this action".into())
            }
        })
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    store: Arc<SqliteStore>,
    keyring: Arc<Keyring>,
    secrets: Arc<BuiltinSecretStore>,
    driver: Arc<FakeDriver>,
    sts: Arc<FakeSts>,
    cloud: Arc<CredentialResolver>,
    drivers: Arc<DriverRegistry>,
    /// Where the shared value `API_TOKEN` points.
    token: Mutex<String>,
}

fn audit(method: &str, path: &str) -> AuditIntent {
    AuditIntent::accepted(ORG, "root", method, path, "test")
}

fn def(id: &str, ty: &str, driver: &str, inputs: Value) -> ResourceDefinition {
    serde_json::from_value(json!({
        "id": id, "type": ty, "driver_type": driver,
        "driver_inputs": inputs, "criteria": [{}],
    }))
    .unwrap()
}

impl Fixture {
    async fn new() -> Self {
        Self::with_drivers(DriverRegistry::with_builtins()).await
    }

    async fn with_drivers(mut drivers: DriverRegistry) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ownership = Ownership::acquire(dir.path()).unwrap();
        let store = SqliteStore::open(ownership, ORG).await.unwrap();
        for (id, role) in [("alice", "manager"), ("root", "administrator")] {
            sqlx::query(
                "INSERT INTO principals (org_id, id, type, name, org_role, created_at) \
                 VALUES (?, ?, 'user', ?, ?, 0)",
            )
            .bind(ORG)
            .bind(id)
            .bind(id)
            .bind(role)
            .execute(store.pool())
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO drivers (org_id, id, body, created_at) VALUES (?, 'test/fake', \
             '{\"capabilities\": {\"targets\": {\"workloads\": true}}}', 0)",
        )
        .bind(ORG)
        .execute(store.pool())
        .await
        .unwrap();
        store
            .create_app(
                ORG,
                "shop",
                "Shop",
                "alice",
                audit("POST", "/orgs/acme/apps"),
            )
            .await
            .unwrap();
        let keyring = Arc::new(Keyring::new(MasterKey::from_bytes([7; 32]), []));
        let secrets = Arc::new(BuiltinSecretStore::new(&store, keyring.clone(), ORG));
        for (name, value) in [
            ("defs/pg/master", MASTER),
            ("apps/shop/values/API_TOKEN", TOKEN),
            ("accounts/aws-main/secret_access_key", ACCOUNT_KEY),
            ("shared/pg-master", MASTER),
        ] {
            secrets.write(name, &SecretValue::new(value)).await.unwrap();
        }
        let driver = FakeDriver::new();
        drivers.register(driver.clone()).unwrap();
        let sts = Arc::new(FakeSts {
            account: Mutex::new("111122223333".into()),
            objects: Mutex::new(Vec::new()),
            written: Mutex::new(BTreeMap::new()),
            tags: Mutex::new(BTreeMap::new()),
            repoint_on_read: Mutex::new(None),
        });
        let cloud = Arc::new(CredentialResolver::new(sts.clone()));
        Self {
            _dir: dir,
            store: Arc::new(store),
            keyring,
            secrets,
            driver,
            sts,
            cloud,
            drivers: Arc::new(drivers),
            token: Mutex::new("apps/shop/values/API_TOKEN".into()),
        }
    }

    /// The definitions: the database on the fake driver with `pg_inputs`, the
    /// workload on `workload_driver`.
    async fn define(
        &self,
        pg: ResourceDefinition,
        workload_driver: &str,
    ) -> Vec<ResourceDefinition> {
        let defs = vec![
            def("workloads", "workload", workload_driver, json!({})),
            def("base-env", "base-env", "openporch/echo", json!({})),
            pg,
        ];
        for d in &defs {
            self.store
                .create_definition(ORG, d, audit("POST", "/orgs/acme/resources/defs"))
                .await
                .unwrap();
        }
        defs
    }

    fn executor(&self, checks: Arc<dyn PermitCheck>) -> LocalExecutor<SqliteStore> {
        LocalExecutor::new(
            self.store.clone(),
            self.drivers.clone(),
            self.secrets.clone(),
            self.keyring.clone(),
            self.cloud.clone(),
            checks,
        )
    }

    /// Accepts and runs a deployment of `web` with `defs`, checking permits
    /// with `checks`. Returns each resource's outcome.
    async fn deploy(
        &self,
        defs: &[ResourceDefinition],
        checks: Arc<dyn PermitCheck>,
    ) -> (Deployment, BTreeMap<Descriptor, Outcome>) {
        self.deploy_workloads(defs, checks, &[WEB]).await
    }

    /// [`Self::deploy`] of the workloads `docs`: none deletes everything.
    async fn deploy_workloads(
        &self,
        defs: &[ResourceDefinition],
        checks: Arc<dyn PermitCheck>,
        docs: &[&str],
    ) -> (Deployment, BTreeMap<Descriptor, Outcome>) {
        let mut set = DeploymentSet::default();
        for doc in docs {
            let c = Workload::parse(doc, None)
                .unwrap()
                .to_module(&builtin_types())
                .unwrap();
            set.modules.insert(c.id, c.module);
        }
        let (org, app, env, env_type) = (
            ORG.parse().unwrap(),
            "shop".parse().unwrap(),
            "development".parse().unwrap(),
            "development".parse().unwrap(),
        );
        let graph = build_graph(GraphInput {
            org: &org,
            app: &app,
            env: &env,
            env_type: &env_type,
            set: &set,
            definitions: defs,
            types: &builtin_types(),
            classes: &ClassRegistry::new([]),
        })
        .unwrap();
        let snapshot = json!({
            "version": 2,
            "mode": "full",
            "permits": ["permit-1"],
            "graph": graph,
            "definitions": defs
                .iter()
                .map(|d| (d.id.to_string(), json!({"version": 1, "definition": d})))
                .collect::<Map<_, _>>(),
        });
        let set_id = self.store.put_set(ORG, "shop", &set).await.unwrap();
        let generation = self
            .store
            .env(ORG, "shop", "development")
            .await
            .unwrap()
            .unwrap()
            .generation;
        let accepted = self
            .store
            .accept_deployment(DeploymentRequest {
                permits: Default::default(),
                org: ORG.into(),
                app: "shop".into(),
                env: "development".into(),
                actor: "root".into(),
                expected_generation: generation,
                idempotency_key: None,
                fingerprint: format!("body-{generation}"),
                kind: DeploymentKind::Deploy,
                set_id: Some(set_id.clone()),
                delta_id: None,
                delta_content: None,
                comment: String::new(),
                snapshot: snapshot.clone(),
                audit: audit("POST", "/orgs/acme/apps/shop/envs/development/deploys"),
            })
            .await
            .unwrap();
        let mut deployment = Deployment::from_snapshot(
            org,
            app,
            env,
            env_type,
            accepted.deployment().id.clone(),
            set_id,
            &snapshot,
        )
        .unwrap();
        deployment.values.insert(
            "API_TOKEN".into(),
            SharedValue::Secret(SecretRef {
                store: "openporch".into(),
                reference: self.token.lock().unwrap().clone(),
                version: None,
            }),
        );
        let limits = Limits {
            attempts: 1,
            ..Limits::default()
        };
        let planner = Planner::new(
            self.store.clone(),
            Arc::new(self.executor(checks.clone())),
            limits,
        )
        .with_permit_check(checks);
        let outcomes = planner.run(deployment.clone()).await;
        (deployment, outcomes)
    }

    async fn active(&self, descriptor: &str) -> openporch_store::ActiveResource {
        self.store
            .active_resource(ORG, "shop", "development", descriptor)
            .await
            .unwrap()
            .unwrap()
    }

    /// The deployment's log and every recorded error, as one text.
    async fn recorded(&self, deployment: &Deployment) -> String {
        let lines = self
            .store
            .deployment_logs(ORG, "shop", "development", &deployment.id, None, 1000)
            .await
            .unwrap();
        let mut text: String = lines.iter().map(|l| format!("{}\n", l.message)).collect();
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT COALESCE(outputs, '') || COALESCE(error, '') FROM deployment_resources",
        )
        .fetch_all(self.store.pool())
        .await
        .unwrap();
        text.extend(rows.into_iter().map(|(r,)| r));
        text
    }
}

fn plain_pg() -> ResourceDefinition {
    def("pg", "postgres", "test/fake", json!({}))
}

fn allow() -> Arc<Permits> {
    Arc::new(Permits {
        allow: true,
        ..Permits::default()
    })
}

fn failed(outcomes: &BTreeMap<Descriptor, Outcome>, descriptor: &str) -> String {
    match &outcomes[&Descriptor::parse(descriptor).unwrap()] {
        Outcome::Failed(e) => e.clone(),
        other => panic!("{descriptor} did not fail: {other:?}"),
    }
}

fn all_provisioned(outcomes: &BTreeMap<Descriptor, Outcome>) {
    assert!(
        outcomes.values().all(|o| *o == Outcome::Provisioned),
        "{outcomes:?}"
    );
}

#[tokio::test]
async fn a_secret_output_is_stored_and_returned_as_a_reference() {
    let f = Fixture::new().await;
    let defs = f.define(plain_pg(), "openporch/none").await;
    let (deployment, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    all_provisioned(&outcomes);

    // The driver's password is in the primary store; the resource records a
    // pinned reference under its own GUResID, and only non-secret outputs.
    let db = f.active(DB).await;
    let password = &db.secret_outputs["password"];
    assert_eq!(password.store, "openporch");
    assert_eq!(
        password.reference,
        format!("resources/{}/outputs/password", db.guresid)
    );
    assert!(password.version.is_some());
    assert_eq!(f.secrets.read(password).await.unwrap().expose(), PASSWORD);
    assert_eq!(db.outputs, json!({"host": "db.internal"}));
    let (backend,): (Option<String>,) =
        sqlx::query_as("SELECT backend FROM active_resources WHERE guresid = ?")
            .bind(&db.guresid)
            .fetch_one(f.store.pool())
            .await
            .unwrap();
    assert_eq!(backend, Some(format!("fake://{}", db.guresid)));

    // The workload used it as the database's output: `openporch/none`
    // received the rendered spec, and its secret outputs became references
    // under the workload's own GUResID.
    let workload = f.active(WORKLOAD).await;
    let spec = &workload.secret_outputs["spec"];
    assert_eq!(
        spec.reference,
        format!("resources/{}/outputs/spec", workload.guresid)
    );
    let rendered: Value =
        serde_json::from_str(f.secrets.read(spec).await.unwrap().expose()).unwrap();
    let variables = &rendered["containers"]["web"]["variables"];
    assert_eq!(variables["DB_PASSWORD"], PASSWORD);
    assert_eq!(variables["DB_HOST"], "db.internal");

    let recorded = f.recorded(&deployment).await;
    for plaintext in [PASSWORD, TOKEN] {
        assert!(!recorded.contains(plaintext), "{plaintext}: {recorded}");
    }
}

fn manifest(location: &str, data: Value) -> openporch_drivers::Manifest {
    openporch_drivers::Manifest {
        location: location.into(),
        data,
    }
}

/// Manifests a resource returns reach the workloads that depend on it,
/// naming the resource, and are recorded with the workload's inputs.
#[tokio::test]
async fn a_workload_receives_its_dependencies_manifests() {
    let f = Fixture::new().await;
    *f.driver.manifests.lock().unwrap() = vec![
        manifest(
            "namespace",
            json!({"apiVersion": "v1", "kind": "ServiceAccount", "metadata": {"name": "db"}}),
        ),
        manifest("pod", json!({"serviceAccountName": "db"})),
    ];
    let defs = f.define(plain_pg(), "test/fake").await;
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    all_provisioned(&outcomes);
    let db = f.active(DB).await;
    let puts = f.driver.puts();
    let db_put = puts.iter().find(|r| r.resource_type == "postgres").unwrap();
    assert!(db_put.manifests.is_empty());
    let workload = puts.iter().find(|r| r.resource_type == "workload").unwrap();
    let got: Vec<(&str, &str)> = workload
        .manifests
        .iter()
        .map(|m| (m.source.as_str(), m.location.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            (db.guresid.as_str(), "namespace"),
            (db.guresid.as_str(), "pod")
        ]
    );
    let recorded = f.active(WORKLOAD).await;
    assert_eq!(
        recorded.inputs["manifests"][1]["data"]["serviceAccountName"], "db",
        "{}",
        recorded.inputs
    );
}

/// Manifests are kept like plain outputs, so one that is a Secret or holds
/// a secret value fails the resource without the value in the error.
#[tokio::test]
async fn a_manifest_with_a_secret_fails_its_resource() {
    for (data, expected) in [
        (
            json!({"apiVersion": "v1", "kind": "Secret", "metadata": {"name": "db"}}),
            "is a `Secret`",
        ),
        (
            json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "db"},
                "data": {"url": format!("postgres://shop:{PASSWORD}@db")}}),
            "holds a secret value",
        ),
        (
            json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "db"},
                "data": {MASTER: "x"}}),
            "holds a secret value",
        ),
        (
            json!({"kind": "ConfigMap"}),
            "needs an `apiVersion` and a `kind`",
        ),
        (
            json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "db"},
                "binaryData": {"pw": base64::engine::general_purpose::STANDARD.encode(PASSWORD)}}),
            "holds a secret value",
        ),
        (
            json!({"apiVersion": "v1", "kind": "ConfigMap",
                "metadata": {"name": "db", "labels": "x"}}),
            "`metadata.labels` must be a map",
        ),
    ] {
        let f = Fixture::new().await;
        *f.driver.manifests.lock().unwrap() = vec![manifest("namespace", data)];
        let defs = f
            .define(
                def(
                    "pg",
                    "postgres",
                    "test/fake",
                    json!({"secret_refs": {"master": {"store": "openporch", "ref": "defs/pg/master"}}}),
                ),
                "test/fake",
            )
            .await;
        let (deployment, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
        // The driver may have changed something, so the outcome is unknown.
        let Outcome::Unknown(error) = &outcomes[&Descriptor::parse(DB).unwrap()] else {
            panic!("{outcomes:?}");
        };
        assert!(error.contains(expected), "{expected}: {error}");
        let recorded = f.recorded(&deployment).await;
        for plaintext in [PASSWORD, MASTER] {
            assert!(!error.contains(plaintext), "{error}");
            assert!(!recorded.contains(plaintext), "{plaintext}: {recorded}");
        }
    }
    let f = Fixture::new().await;
    *f.driver.manifests.lock().unwrap() = vec![manifest("elsewhere", json!({}))];
    let defs = f.define(plain_pg(), "test/fake").await;
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    let Outcome::Unknown(error) = &outcomes[&Descriptor::parse(DB).unwrap()] else {
        panic!("{outcomes:?}");
    };
    assert!(error.contains("location `elsewhere`"), "{error}");
}

/// Runtime status reads the workload with the secret outputs its
/// dependencies have now, observed without storing them, and redacts them
/// from what the driver reports.
#[tokio::test]
async fn runtime_status_uses_current_secret_outputs() {
    let f = Fixture::new().await;
    let defs = f.define(plain_pg(), "test/fake").await;
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    all_provisioned(&outcomes);
    *f.driver.observed_password.lock().unwrap() = Some(FRESH.into());
    *f.driver.short_lived.lock().unwrap() = true;
    let planner = Planner::new(
        f.store.clone(),
        Arc::new(f.executor(allow())),
        Limits::default(),
    );
    let runtime = planner.runtime(ORG, "shop", "development").await.unwrap();
    assert_eq!(runtime.len(), 1, "{runtime:?}");
    assert_eq!(runtime[0].descriptor, WORKLOAD);
    let status = runtime[0].status.as_ref().unwrap();
    assert_eq!(status["fresh"], true, "{status}");
    assert_eq!(status["stored"], false, "{status}");
    let echo = status["echo"].as_str().unwrap();
    assert!(!echo.contains(FRESH) && !echo.contains(TOKEN), "{echo}");
    // Nothing was stored: the database keeps the password it provisioned.
    let db = f.active(DB).await;
    let password = &db.secret_outputs["password"];
    assert_eq!(f.secrets.read(password).await.unwrap().expose(), PASSWORD);

    // When the dependency cannot be observed, the stored outputs are used.
    *f.driver.get_fails.lock().unwrap() = true;
    let runtime = planner.runtime(ORG, "shop", "development").await.unwrap();
    let status = runtime[0].status.as_ref().unwrap();
    assert_eq!(status["stored"], true, "{status}");
}

/// Whether `req` is the workload's: the only resource with the API token.
fn is_workload(req: &DriverRequest) -> bool {
    secret_values(req).iter().any(|v| v.contains(TOKEN))
}

/// A workload changed, or deleted, after the secret outputs it uses were
/// stored gets current ones from a dependency whose driver returns
/// short-lived secrets, such as a cluster's token; nothing is stored.
#[tokio::test]
async fn changes_and_deletions_use_current_short_lived_secrets() {
    let f = Fixture::new().await;
    let defs = f.define(plain_pg(), "test/fake").await;
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    all_provisioned(&outcomes);
    let workload_put = || {
        let puts = f.driver.puts();
        let put = puts.iter().rev().find(|r| is_workload(r)).cloned().unwrap();
        secret_values(&put).join(", ")
    };
    // Secrets that last: the stored ones, without observing anything.
    *f.driver.observed_password.lock().unwrap() = Some(FRESH.into());
    let gets = f.driver.gets.lock().unwrap().len();
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    all_provisioned(&outcomes);
    assert!(workload_put().contains(PASSWORD));
    assert_eq!(f.driver.gets.lock().unwrap().len(), gets);

    // Short-lived ones are observed anew before the change.
    *f.driver.short_lived.lock().unwrap() = true;
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    all_provisioned(&outcomes);
    let secrets = workload_put();
    assert!(
        secrets.contains(FRESH) && !secrets.contains(PASSWORD),
        "{secrets}"
    );
    let db = f.active(DB).await;
    let password = &db.secret_outputs["password"];
    assert_eq!(f.secrets.read(password).await.unwrap().expose(), PASSWORD);

    // One that cannot be observed leaves the stored ones in use.
    *f.driver.get_fails.lock().unwrap() = true;
    let (deployment, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    all_provisioned(&outcomes);
    assert!(workload_put().contains(PASSWORD));
    assert!(
        f.recorded(&deployment)
            .await
            .contains("could not be observed"),
        "no warning"
    );
    *f.driver.get_fails.lock().unwrap() = false;

    // And before the deletion, while the dependency is still there.
    let (_, outcomes) = f.deploy_workloads(&defs, allow(), &[]).await;
    assert!(
        matches!(
            outcomes[&Descriptor::parse(WORKLOAD).unwrap()],
            Outcome::Deleted
        ),
        "{outcomes:?}"
    );
    let deletes = f.driver.deletes.lock().unwrap().clone();
    let workload = deletes
        .iter()
        .find(|r| is_workload(r))
        .expect("the workload was deleted");
    let secrets = secret_values(workload).join(", ");
    assert!(
        secrets.contains(FRESH) && !secrets.contains(PASSWORD),
        "{secrets}"
    );
}

/// Recovery observes a workload with current short-lived secrets too: the
/// operation it recovers may have outlasted them.
#[tokio::test]
async fn recovery_observes_with_current_short_lived_secrets() {
    let f = Fixture::new().await;
    let defs = f.define(plain_pg(), "test/fake").await;
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    all_provisioned(&outcomes);
    let db = f.active(DB).await;
    let web = f.active(WORKLOAD).await;
    let mut job = provision_job(&web, web.guresid.parse().unwrap());
    job.descriptor = Descriptor::parse(WORKLOAD).unwrap();
    job.definition_id = "workloads".parse().unwrap();
    job.observe = vec![provision_job(&db, db.guresid.parse().unwrap())];
    *f.driver.observed_password.lock().unwrap() = Some(FRESH.into());
    *f.driver.short_lived.lock().unwrap() = true;
    f.executor(allow())
        .observe(job, false)
        .await
        .result
        .unwrap();
    let gets = f.driver.gets.lock().unwrap().clone();
    let observed = gets.iter().rev().find(|r| is_workload(r)).unwrap();
    let secrets = secret_values(observed).join(", ");
    assert!(
        secrets.contains(FRESH) && !secrets.contains(PASSWORD),
        "{secrets}"
    );
}

/// A dependency whose definition no longer matches is not observed with
/// the definition's secrets: the stored outputs are used instead.
#[tokio::test]
async fn runtime_status_observes_only_dependencies_whose_definition_matches() {
    let f = Fixture::new().await;
    let pg = def(
        "pg",
        "postgres",
        "test/fake",
        json!({"secret_refs": {"master": {"store": "openporch", "ref": "defs/pg/master"}}}),
    );
    let defs = f.define(pg, "test/fake").await;
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    all_provisioned(&outcomes);
    *f.driver.observed_password.lock().unwrap() = Some(FRESH.into());
    *f.driver.short_lived.lock().unwrap() = true;
    sqlx::query("UPDATE criteria SET app_id = 'billing' WHERE definition_id = 'pg'")
        .execute(f.store.pool())
        .await
        .unwrap();
    let gets = f.driver.gets.lock().unwrap().len();
    let planner = Planner::new(
        f.store.clone(),
        Arc::new(f.executor(allow())),
        Limits::default(),
    );
    let runtime = planner.runtime(ORG, "shop", "development").await.unwrap();
    let status = runtime[0].status.as_ref().unwrap();
    assert_eq!(status["stored"], true, "{status}");
    assert_eq!(status["fresh"], false, "{status}");
    assert_eq!(f.driver.gets.lock().unwrap().len(), gets, "observed anyway");
}

#[tokio::test]
async fn a_secret_in_a_composite_string_is_rendered_only_for_the_driver() {
    let f = Fixture::new().await;
    let defs = f.define(plain_pg(), "test/fake").await;
    let (deployment, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    all_provisioned(&outcomes);

    // The planner kept `Bearer ${values.API_TOKEN}` as an expression; the
    // workload's driver got the complete value, among its secret inputs only.
    let puts = f.driver.puts();
    let workload = puts.iter().find(|r| r.resource_type == "workload").unwrap();
    let spec = &workload.resource_secrets.expose()["spec"];
    assert_eq!(
        spec["containers"]["web"]["variables"]["AUTH"],
        format!("Bearer {TOKEN}")
    );
    assert!(!workload.resource.contains_key("spec"));
    assert_eq!(workload.resource["id"], "web");
    // The driver learns where each secret is.
    let at = |p: &[&str]| p.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        workload.resource_secret_paths,
        [
            at(&["spec", "containers", "web", "variables", "DB_PASSWORD"]),
            at(&["spec", "containers", "web", "variables", "AUTH"]),
            at(&["dependencies", "db", "password"]),
        ]
    );
    let recorded = f.recorded(&deployment).await;
    assert!(!recorded.contains(TOKEN), "{recorded}");
}

#[tokio::test]
async fn a_reference_whose_grant_was_removed_fails_before_any_driver_call() {
    let f = Fixture::new().await;
    let grant = f
        .store
        .create_grant(
            ORG,
            &NewGrant {
                store: "openporch".into(),
                reference: "shared/pg-master".into(),
                app_id: Some("shop".into()),
                env_id: None,
                org_wide: false,
            },
            audit("POST", "/orgs/acme/secretstores/openporch/grants"),
        )
        .await
        .unwrap();
    let pg = def(
        "pg",
        "postgres",
        "test/fake",
        json!({"secret_refs": {"master": {"store": "openporch", "ref": "shared/pg-master"}}}),
    );
    let defs = f.define(pg, "openporch/none").await;
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    all_provisioned(&outcomes);
    assert_eq!(f.driver.puts()[0].secrets.expose()["master"], MASTER);

    f.store
        .delete_grant(
            ORG,
            "openporch",
            &grant.id,
            audit("DELETE", "/orgs/acme/secretstores/openporch/grants"),
        )
        .await
        .unwrap();
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    let error = failed(&outcomes, DB);
    assert!(error.contains("no grant"), "{error}");
    assert_eq!(f.driver.puts().len(), 1, "the driver was called again");
}

/// The Store unreachable scenario: a referenced store cannot be read during a
/// deployment, so the resource fails with an error that names the store and
/// the reference, not the value, and its driver is not called.
#[tokio::test]
async fn an_unreadable_store_fails_the_resource_naming_store_and_reference() {
    let f = Fixture::new().await;
    let pg = def(
        "pg",
        "postgres",
        "test/fake",
        json!({"secret_refs": {"master": {"store": "openporch", "ref": "defs/pg/master"}}}),
    );
    let defs = f.define(pg, "openporch/none").await;
    // The built-in store's versions can no longer be read.
    sqlx::query("ALTER TABLE secret_versions RENAME TO secret_versions_away")
        .execute(f.store.pool())
        .await
        .unwrap();
    let (deployment, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    let error = failed(&outcomes, DB);
    assert!(
        error.contains("secret `defs/pg/master` in store `openporch` could not be read"),
        "{error}"
    );
    assert!(!error.contains(MASTER), "{error}");
    assert!(f.driver.puts().is_empty(), "the driver was called");
    let recorded = f.recorded(&deployment).await;
    assert!(recorded.contains("defs/pg/master"), "{recorded}");
    assert!(!recorded.contains(MASTER), "{recorded}");
}

#[tokio::test]
async fn a_definition_that_no_longer_matches_does_not_get_its_secrets() {
    let f = Fixture::new().await;
    let pg = def(
        "pg",
        "postgres",
        "test/fake",
        json!({"secret_refs": {"master": {"store": "openporch", "ref": "defs/pg/master"}}}),
    );
    let defs = f.define(pg, "openporch/none").await;
    // The deployment's snapshot still selects `pg`, but its criteria now
    // name another application.
    sqlx::query("UPDATE criteria SET app_id = 'billing' WHERE definition_id = 'pg'")
        .execute(f.store.pool())
        .await
        .unwrap();
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    let error = failed(&outcomes, DB);
    assert!(error.contains("no longer matches"), "{error}");
    assert!(f.driver.puts().is_empty());
}

impl Fixture {
    /// Creates the `aws-main` account with static keys.
    async fn account(&self) {
        let account: CloudAccount = serde_json::from_value(json!({
            "id": "aws-main", "type": "aws",
            "config": {"access_key_id": "AKIATEST", "region": "eu-north-1"},
            "secret_refs": {"secret_access_key": {"store": "openporch", "ref": "accounts/aws-main/secret_access_key", "version": "1"}},
        }))
        .unwrap();
        self.store
            .create_account(ORG, &account, audit("POST", "/orgs/acme/accounts"))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_definition_that_no_longer_matches_does_not_get_its_cloud_account() {
    let f = Fixture::new().await;
    f.account().await;
    let mut pg = plain_pg();
    pg.driver_account = Some("aws-main".into());
    let defs = f.define(pg, "openporch/none").await;
    sqlx::query("UPDATE criteria SET app_id = 'billing' WHERE definition_id = 'pg'")
        .execute(f.store.pool())
        .await
        .unwrap();
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    let error = failed(&outcomes, DB);
    assert!(error.contains("no longer matches"), "{error}");
    assert!(f.driver.puts().is_empty());
}

#[tokio::test]
async fn a_shared_value_without_a_grant_is_not_read() {
    let f = Fixture::new().await;
    // `API_TOKEN` points at a secret written for no value of `shop`.
    *f.token.lock().unwrap() = "shared/pg-master".into();
    let defs = f.define(plain_pg(), "test/fake").await;
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    let error = failed(&outcomes, WORKLOAD);
    assert!(error.contains("no grant"), "{error}");
    assert!(
        f.driver
            .puts()
            .iter()
            .all(|r| r.resource_type != "workload"),
        "the workload's driver was called"
    );
}

#[tokio::test]
async fn a_resource_is_not_provisioned_in_another_aws_account() {
    let f = Fixture::new().await;
    f.account().await;
    let mut pg = plain_pg();
    pg.driver_account = Some("aws-main".into());
    let defs = f.define(pg, "openporch/none").await;
    let (deployment, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    all_provisioned(&outcomes);

    // The driver got fresh credentials, and the resource records its target.
    let credentials = f.driver.puts()[0].credentials.clone().unwrap();
    assert_eq!(credentials.expose()["AccessKeyId"], "AKIATEST");
    assert_eq!(credentials.expose()["SecretAccessKey"], ACCOUNT_KEY);
    assert_eq!(credentials.expose()["Region"], "eu-north-1");
    assert_eq!(f.active(DB).await.target.as_deref(), Some("111122223333"));
    assert!(!f.recorded(&deployment).await.contains(ACCOUNT_KEY));

    // The same account now resolves elsewhere: refused before the driver runs.
    *f.sts.account.lock().unwrap() = "444455556666".into();
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    let error = failed(&outcomes, DB);
    assert!(error.contains("explicit migration"), "{error}");
    assert!(error.contains("444455556666"), "{error}");
    assert_eq!(f.driver.puts().len(), 1);
}

#[tokio::test]
async fn a_replacement_needs_a_permit_for_its_plan() {
    let f = Fixture::new().await;
    let defs = f.define(plain_pg(), "openporch/none").await;
    *f.driver.plan.lock().unwrap() = Plan::Actions {
        actions: vec![(Action::Replace, "db".into())],
        fingerprint: "plan-1".into(),
    };

    // Without a permit, nothing is applied.
    let refuse = Arc::new(Permits::default());
    let (_, outcomes) = f.deploy(&defs, refuse.clone()).await;
    let error = failed(&outcomes, DB);
    assert!(error.starts_with("approval_required"), "{error}");
    assert!(f.driver.puts().is_empty());
    assert_eq!(
        refuse.asked.lock().unwrap()[..],
        [(DestructiveAction::Replace, Some("plan-1".into()))]
    );

    // A permit for that plan reaches the driver with it.
    let (_, outcomes) = f.deploy(&defs, allow()).await;
    all_provisioned(&outcomes);
    assert_eq!(f.driver.puts()[0].permit.as_deref(), Some("plan-1"));
}

#[tokio::test]
async fn an_unknown_change_to_an_existing_resource_needs_a_permit() {
    let f = Fixture::new().await;
    let defs = f.define(plain_pg(), "openporch/none").await;
    *f.driver.plan.lock().unwrap() = Plan::Unknown;

    // A first creation destroys nothing.
    let refuse = Arc::new(Permits::default());
    let (_, outcomes) = f.deploy(&defs, refuse.clone()).await;
    all_provisioned(&outcomes);
    assert!(refuse.asked.lock().unwrap().is_empty());

    // Changing it with unknown impact needs a permit.
    let (_, outcomes) = f.deploy(&defs, refuse.clone()).await;
    let error = failed(&outcomes, DB);
    assert!(error.starts_with("approval_required"), "{error}");
    assert_eq!(
        refuse.asked.lock().unwrap()[..],
        [(DestructiveAction::Unknown, None)]
    );
    assert_eq!(f.driver.puts().len(), 1);
}

#[tokio::test]
async fn the_driver_cookie_survives_between_deployments_sealed() {
    let f = Fixture::new().await;
    let defs = f.define(plain_pg(), "openporch/none").await;
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    all_provisioned(&outcomes);
    assert_eq!(f.driver.puts()[0].cookie, None);
    let sealed = f.active(DB).await.cookie.unwrap();
    assert!(
        !String::from_utf8_lossy(&sealed.ciphertext).contains("n=1"),
        "the cookie is stored in the clear"
    );

    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    all_provisioned(&outcomes);
    assert_eq!(
        f.driver.puts()[1].cookie,
        Some(Cookie::new(1, "n=1").unwrap())
    );

    // A cookie sealed for another resource does not open for this one.
    let db = f.active(DB).await;
    let other = Guresid::new("0123456789abcdef0123456789abcdef").unwrap();
    let mut job = provision_job(&db, other);
    job.cookie = db.cookie.clone();
    let failure = f
        .executor(Arc::new(NoPermits))
        .provision(job)
        .await
        .unwrap_err();
    assert!(
        matches!(&failure, ExecFailure::Permanent(e) if e.contains("could not be decrypted")),
        "{failure:?}"
    );
}

impl Fixture {
    /// Recovers `descriptor` with a planner on this fixture's executor.
    async fn recover(&self, descriptor: &str) -> crate::planner::Recovered {
        let planner = Planner::new(
            self.store.clone(),
            Arc::new(self.executor(Arc::new(NoPermits))),
            Limits::default(),
        );
        planner
            .recover(
                ORG,
                "shop",
                "development",
                descriptor,
                audit(
                    "POST",
                    "/orgs/acme/apps/shop/envs/development/resources/recover",
                ),
            )
            .await
            .unwrap()
    }

    /// The resource's stored cookie, opened.
    fn opened_cookie(&self, db: &openporch_store::ActiveResource) -> Option<Cookie> {
        // The cookie is sealed for the organization and GUResID.
        let mut job = provision_job_empty();
        job.guresid = db.guresid.parse().unwrap();
        job.cookie = db.cookie.clone();
        self.executor(Arc::new(NoPermits))
            .open_cookie(&job)
            .unwrap()
    }
}

#[tokio::test]
async fn an_uncertain_update_keeps_the_new_cookie_for_recovery() {
    let f = Fixture::new().await;
    let defs = f.define(plain_pg(), "openporch/none").await;
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    all_provisioned(&outcomes);

    // The driver answers the update with a conflict and a new cookie.
    *f.driver.conflict.lock().unwrap() = true;
    let (deployment, outcomes) = f.deploy(&defs, allow()).await;
    assert!(
        matches!(
            &outcomes[&Descriptor::parse(DB).unwrap()],
            Outcome::Unknown(_)
        ),
        "{outcomes:?}"
    );
    assert_eq!(
        f.driver.puts()[1].cookie,
        Some(Cookie::new(1, "n=1").unwrap())
    );
    let db = f.active(DB).await;
    assert_eq!(db.status, "unknown");
    let sealed = db.cookie.clone().unwrap();
    assert!(!String::from_utf8_lossy(&sealed.ciphertext).contains("n=2"));
    assert_eq!(f.opened_cookie(&db), Some(Cookie::new(1, "n=2").unwrap()));
    // The cookie's data is never logged or recorded.
    let recorded = f.recorded(&deployment).await;
    assert!(!recorded.contains("n=2"), "{recorded}");

    // Recovery observes with the new cookie. The resource existed before, so
    // finding it says nothing about the update, which the next deployment
    // repeats.
    *f.driver.conflict.lock().unwrap() = false;
    // The observation returns newer state still, which is kept.
    *f.driver.observed_cookie.lock().unwrap() = Some(Cookie::new(1, "n=3").unwrap());
    let recovered = f.recover(DB).await;
    assert!(
        matches!(recovered, crate::planner::Recovered::Repeatable(_)),
        "{recovered:?}"
    );
    let gets = f.driver.gets.lock().unwrap().clone();
    assert_eq!(gets.len(), 1);
    assert_eq!(gets[0].cookie, Some(Cookie::new(1, "n=2").unwrap()));
    let db = f.active(DB).await;
    assert_eq!(f.opened_cookie(&db), Some(Cookie::new(1, "n=3").unwrap()));
    // The next deployment's update carries it too.
    *f.driver.observed_cookie.lock().unwrap() = None;
    let (_, outcomes) = f.deploy(&defs, allow()).await;
    all_provisioned(&outcomes);
    assert_eq!(
        f.driver.puts().last().unwrap().cookie,
        Some(Cookie::new(1, "n=3").unwrap())
    );
}

#[tokio::test]
async fn an_uncertain_creation_keeps_its_cookie_and_is_still_a_creation() {
    let f = Fixture::new().await;
    let defs = f.define(plain_pg(), "openporch/none").await;
    *f.driver.conflict.lock().unwrap() = true;
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    assert!(
        matches!(
            &outcomes[&Descriptor::parse(DB).unwrap()],
            Outcome::Unknown(_)
        ),
        "{outcomes:?}"
    );
    let db = f.active(DB).await;
    assert_eq!(f.opened_cookie(&db), Some(Cookie::new(1, "n=1").unwrap()));

    // Recovery observes with the cookie, and the cookie the creation left
    // does not make it an update: the resource found is provisioned.
    *f.driver.conflict.lock().unwrap() = false;
    let recovered = f.recover(DB).await;
    assert_eq!(recovered, crate::planner::Recovered::Provisioned);
    let gets = f.driver.gets.lock().unwrap().clone();
    assert_eq!(gets[0].cookie, Some(Cookie::new(1, "n=1").unwrap()));
    let db = f.active(DB).await;
    assert_eq!(db.status, "provisioned");
    assert_eq!(db.outputs["host"], "db.internal");
    assert_eq!(f.opened_cookie(&db), Some(Cookie::new(1, "n=1").unwrap()));
}

/// A driver that plans no changes but returns a new cookie accepted a
/// mutation, so outputs its type does not allow leave the outcome uncertain,
/// with the new cookie for recovery.
#[tokio::test]
async fn a_new_cookie_with_invalid_outputs_is_uncertain_even_without_planned_changes() {
    let f = Fixture::new().await;
    let defs = f.define(plain_pg(), "openporch/none").await;
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    all_provisioned(&outcomes);
    let db = f.active(DB).await;
    let mut job = provision_job(&db, db.guresid.parse().unwrap());
    job.cookie = db.cookie.clone();
    // The fake returns only `host` and `password`; postgres needs more.
    job.output_schema = crate::planner::builtin_type(&"postgres".parse().unwrap());
    let executor = f.executor(allow());
    let failure = executor.provision(job.clone()).await.unwrap_err();
    let ExecFailure::Uncertain {
        error,
        cookie: Some(sealed),
    } = failure
    else {
        panic!("{failure:?}");
    };
    assert!(error.contains("is missing"), "{error}");
    job.cookie = Some(sealed);
    assert_eq!(
        executor.open_cookie(&job).unwrap(),
        Some(Cookie::new(1, "n=2").unwrap())
    );
}

#[tokio::test]
async fn an_uncertain_deletion_returns_the_new_cookie_sealed() {
    let f = Fixture::new().await;
    let defs = f.define(plain_pg(), "openporch/none").await;
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    all_provisioned(&outcomes);
    let db = f.active(DB).await;
    let mut job = provision_job(&db, db.guresid.parse().unwrap());
    job.cookie = db.cookie.clone();
    let deprovision = DeprovisionJob {
        job: job.clone(),
        snapshot: db.snapshot.clone(),
        recovery: db.recovery.clone(),
    };
    *f.driver.conflict.lock().unwrap() = true;
    let executor = f.executor(allow());
    let failure = executor.deprovision(deprovision).await.unwrap_err();
    let ExecFailure::Uncertain {
        error,
        cookie: Some(sealed),
    } = failure
    else {
        panic!("{failure:?}");
    };
    assert!(error.contains("conflicting operation"), "{error}");
    assert!(!error.contains("n=2"), "{error}");
    job.cookie = Some(sealed);
    assert_eq!(
        executor.open_cookie(&job).unwrap(),
        Some(Cookie::new(1, "n=2").unwrap())
    );

    // A failure that returned no new cookie carries none, so the stored one
    // stays.
    *f.driver.conflict.lock().unwrap() = false;
    *f.driver.fail.lock().unwrap() = Some("rejected".into());
    let mut job = provision_job(&db, db.guresid.parse().unwrap());
    job.cookie = db.cookie.clone();
    let failure = executor.provision(job).await.unwrap_err();
    assert!(matches!(failure, ExecFailure::Permanent(_)), "{failure:?}");
}

#[tokio::test]
async fn a_driver_failure_is_redacted() {
    let f = Fixture::new().await;
    let pg = def(
        "pg",
        "postgres",
        "test/fake",
        json!({"secret_refs": {"master": {"store": "openporch", "ref": "defs/pg/master"}}}),
    );
    let defs = f.define(pg, "openporch/none").await;
    *f.driver.fail.lock().unwrap() = Some("authentication failed".into());
    let (deployment, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    let error = failed(&outcomes, DB);
    assert!(error.contains("FAKE-1: authentication failed"), "{error}");
    assert!(error.contains("[REDACTED]"), "{error}");

    let recorded = f.recorded(&deployment).await;
    assert!(
        recorded.contains("connecting with [REDACTED]"),
        "{recorded}"
    );
    assert!(!recorded.contains(MASTER), "{recorded}");
}

#[tokio::test]
async fn an_observation_is_redacted_and_keeps_nothing_for_an_existing_resource() {
    let f = Fixture::new().await;
    let pg = def(
        "pg",
        "postgres",
        "test/fake",
        json!({"secret_refs": {"master": {"store": "openporch", "ref": "defs/pg/master"}}}),
    );
    let defs = f.define(pg, "openporch/none").await;
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    all_provisioned(&outcomes);
    let db = f.active(DB).await;
    let job = provision_job(&db, db.guresid.parse().unwrap());
    let executor = f.executor(allow());

    // The resource existed before, so its state proves nothing about an
    // update and nothing is stored for it.
    match executor.observe(job.clone(), false).await.result.unwrap() {
        Observed::Ready { result, repeatable } => {
            assert!(repeatable);
            assert!(result.secret_outputs.is_empty(), "{result:?}");
            assert!(result.outputs.is_empty(), "{result:?}");
        }
        other => panic!("{other:?}"),
    }
    // What a driver says while observing is redacted like any failure.
    *f.driver.unsure.lock().unwrap() = true;
    match executor.observe(job, false).await.result.unwrap() {
        Observed::Unknown(reason) => {
            assert!(reason.contains("[REDACTED]"), "{reason}");
            assert!(!reason.contains(MASTER), "{reason}");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_driver_that_cannot_observe_is_reported_before_its_token_is_read() {
    let f = Fixture::new().await;
    // Registrations whose token does not exist, so reading it fails.
    for (id, observe) in [("acme/blind", false), ("acme/seeing", true)] {
        let body = json!({
            "id": id, "target": "https://driver.internal/pg",
            "token": {"store": "openporch", "ref": format!("drivers/{id}/token")},
            "protocol_version": "openporch-http/1", "cookie_version": 1,
            "capabilities": {"observe": observe},
        });
        sqlx::query("INSERT INTO drivers (org_id, id, body, created_at) VALUES (?, ?, ?, 0)")
            .bind(ORG)
            .bind(id)
            .bind(body.to_string())
            .execute(f.store.pool())
            .await
            .unwrap();
    }
    let executor = f.executor(allow());
    let mut job = provision_job_empty();
    job.driver_type = "acme/blind".into();
    match executor.observe(job.clone(), false).await.result {
        Ok(Observed::Unknown(reason)) => assert!(reason.contains("cannot observe"), "{reason}"),
        other => panic!("{other:?}"),
    }
    // A driver that can observe needs its token, and the failure names the
    // driver and the reference.
    job.driver_type = "acme/seeing".into();
    let error = format!(
        "{:?}",
        executor.observe(job, false).await.result.unwrap_err()
    );
    assert!(error.contains("driver `acme/seeing`"), "{error}");
    assert!(error.contains("drivers/acme/seeing/token"), "{error}");
}

/// A job for `db`'s inputs under another identity, outside a deployment.
fn provision_job(db: &openporch_store::ActiveResource, guresid: Guresid) -> ProvisionJob {
    ProvisionJob {
        operation_id: "op-test".into(),
        attempt: 1,
        descriptor: Descriptor::parse(DB).unwrap(),
        guresid,
        context: crate::planner::JobContext {
            org: ORG.parse().unwrap(),
            app: "shop".parse().unwrap(),
            env: "development".parse().unwrap(),
            env_type: "development".parse().unwrap(),
            deployment_id: "d-test".into(),
            permits: Vec::new(),
        },
        definition_id: "pg".parse().unwrap(),
        definition_version: 1,
        driver_type: "test/fake".into(),
        driver_account: None,
        inputs: serde_json::from_value(db.inputs.clone()).unwrap(),
        input_fingerprint: "f".into(),
        cookie: None,
        target: None,
        pin: None,
        existing: true,
        output_schema: None,
        deadline: Instant::now() + Duration::from_secs(60),
        log: JobLog::discard(),
        observe: Vec::new(),
    }
}

#[tokio::test]
async fn a_deletion_runs_with_the_permit_for_its_destroy_plan() {
    let f = Fixture::new().await;
    let defs = f.define(plain_pg(), "openporch/none").await;
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    all_provisioned(&outcomes);
    let db = f.active(DB).await;
    *f.driver.plan_delete.lock().unwrap() = Plan::Actions {
        actions: vec![(Action::Delete, "db".into())],
        fingerprint: "destroy-1".into(),
    };
    let mut job = provision_job(&db, db.guresid.parse().unwrap());
    job.cookie = db.cookie.clone();
    let deprovision = DeprovisionJob {
        job,
        snapshot: db.snapshot.clone(),
        recovery: db.recovery.clone(),
    };

    let refuse = f.executor(Arc::new(Permits::default()));
    let failure = refuse.deprovision(deprovision.clone()).await.unwrap_err();
    assert!(
        matches!(&failure, ExecFailure::Permanent(e) if e.starts_with("approval_required")),
        "{failure:?}"
    );
    assert!(f.driver.deletes.lock().unwrap().is_empty());

    let permits = allow();
    f.executor(permits.clone())
        .deprovision(deprovision)
        .await
        .unwrap();
    let deletes = f.driver.deletes.lock().unwrap().clone();
    assert_eq!(deletes.len(), 1);
    assert_eq!(deletes[0].permit.as_deref(), Some("destroy-1"));
    assert_eq!(deletes[0].cookie, Some(Cookie::new(1, "n=1").unwrap()));
    assert_eq!(
        permits.asked.lock().unwrap()[..],
        [(DestructiveAction::Delete, Some("destroy-1".into()))]
    );
}

#[test]
fn inputs_recorded_without_sources_get_them_from_their_references() {
    let output = SecretRef {
        store: "openporch".into(),
        reference: "resources/0123456789abcdef0123456789abcdef/outputs/password".into(),
        version: Some("1".into()),
    };
    let value = SecretRef {
        store: "openporch".into(),
        reference: "apps/shop/values/API_TOKEN".into(),
        version: None,
    };
    let inputs: JobInputs = serde_json::from_value(json!({
        "values": {},
        "secrets": {"object": [["auth", {"secret": {"parts": [{"secret": value}]}}]]},
        "secret_refs": {"value": {}},
        "resource": {"object": [["password", {"secret": {"parts": [{"secret": output}]}}]]},
    }))
    .unwrap();
    assert!(inputs.sources.is_empty());
    let job = ProvisionJob {
        inputs,
        ..provision_job_empty()
    };
    let sources = inferred_sources(&job);
    assert_eq!(
        sources,
        [
            (value, SecretSource::Values),
            (
                output,
                SecretSource::Output {
                    guresid: "0123456789abcdef0123456789abcdef".parse().unwrap()
                }
            ),
        ]
    );
}

fn provision_job_empty() -> ProvisionJob {
    ProvisionJob {
        operation_id: String::new(),
        attempt: 1,
        descriptor: Descriptor::parse(DB).unwrap(),
        guresid: Guresid::new("0123456789abcdef0123456789abcdef").unwrap(),
        context: crate::planner::JobContext {
            org: ORG.parse().unwrap(),
            app: "shop".parse().unwrap(),
            env: "development".parse().unwrap(),
            env_type: "development".parse().unwrap(),
            deployment_id: String::new(),
            permits: Vec::new(),
        },
        definition_id: "pg".parse().unwrap(),
        definition_version: 1,
        driver_type: "test/fake".into(),
        driver_account: None,
        inputs: JobInputs {
            values: json!({}),
            secrets: Resolved::Value(json!({})),
            secret_refs: Resolved::Value(json!({})),
            resource: Resolved::Value(json!({})),
            sources: Vec::new(),
            manifests: Vec::new(),
        },
        input_fingerprint: String::new(),
        cookie: None,
        target: None,
        pin: None,
        existing: false,
        output_schema: None,
        deadline: Instant::now(),
        log: JobLog::discard(),
        observe: Vec::new(),
    }
}

/// The `Redacted failure` scenario with the real OpenTofu: a failing plan
/// prints a secret variable, which shows as `[REDACTED]` in the deployment's
/// log and the resource's error.
#[tokio::test]
#[ignore = "needs OpenTofu"]
async fn opentofu_failure_is_redacted_in_the_deployment_log() {
    let root = tempfile::tempdir().unwrap();
    let mut config = openporch_drivers::OpenTofuConfig::new(root.path());
    if let Ok(tofu) = std::env::var("OPENPORCH_TEST_TOFU") {
        config.tofu = tofu.into();
    }
    let f = Fixture::with_drivers(DriverRegistry::with_builtins().with_opentofu(config)).await;
    let script = r#"
variable "token" {
  type      = string
  sensitive = true
}
output "n" { value = tonumber(nonsensitive(var.token)) }
"#;
    f.secrets
        .write("defs/pg/token", &SecretValue::new("hunter2-not-a-number"))
        .await
        .unwrap();
    let pg = def(
        "pg",
        "postgres",
        "openporch/opentofu",
        json!({
            "values": {"script": script, "append_logs_to_error": true},
            "secret_refs": {"variables": {"token": {"store": "openporch", "ref": "defs/pg/token"}}},
        }),
    );
    let defs = f.define(pg, "openporch/none").await;
    let (deployment, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    let error = failed(&outcomes, DB);
    assert!(error.contains("TOFU-001"), "{error}");
    let recorded = f.recorded(&deployment).await;
    assert!(recorded.contains("$ tofu plan"), "{recorded}");
    assert!(recorded.contains("[REDACTED]"), "{recorded}");
    assert!(!recorded.contains("hunter2-not-a-number"), "{recorded}");
}

/// The `Apply fails` scenario behind the executor: an apply refused for a
/// missing IAM permission (printed as the AWS provider prints it, since no
/// AWS is used) is the resource's error, and the deployment's log is the
/// whole run.
#[tokio::test]
#[ignore = "needs OpenTofu"]
async fn opentofu_an_access_denied_apply_is_the_resource_error_with_the_run_log() {
    let root = tempfile::tempdir().unwrap();
    let mut config = openporch_drivers::OpenTofuConfig::new(root.path());
    if let Ok(tofu) = std::env::var("OPENPORCH_TEST_TOFU") {
        config.tofu = tofu.into();
    }
    let f = Fixture::with_drivers(DriverRegistry::with_builtins().with_opentofu(config)).await;
    let script = r#"
variable "token" {
  type      = string
  sensitive = true
}
resource "terraform_data" "queue" {
  input = "orders"
  provisioner "local-exec" {
    command = <<-EOT
      echo "creating SQS Queue (orders): operation error SQS: CreateQueue, https response error StatusCode: 403, api error AccessDenied: User: arn:aws:sts::123456789012:assumed-role/openporch-deployer/session is not authorized to perform: sqs:createqueue on resource: arn:aws:sqs:us-east-1:123456789012:orders because no identity-based policy allows the sqs:createqueue action" >&2
      exit 1
    EOT
  }
}
output "token_length" { value = length(nonsensitive(var.token)) }
"#;
    f.secrets
        .write("defs/pg/token", &SecretValue::new("hunter2-denied-token"))
        .await
        .unwrap();
    let pg = def(
        "pg",
        "postgres",
        "openporch/opentofu",
        json!({
            "values": {"script": script},
            "secret_refs": {"variables": {"token": {"store": "openporch", "ref": "defs/pg/token"}}},
        }),
    );
    let defs = f.define(pg, "openporch/none").await;
    let (deployment, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    // The apply started, so the outcome is unknown, with the AWS error.
    let error = match &outcomes[&Descriptor::parse(DB).unwrap()] {
        Outcome::Unknown(e) | Outcome::Failed(e) => e.clone(),
        other => panic!("{DB} did not fail: {other:?}"),
    };
    let words = error.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(words.contains("api error AccessDenied"), "{error}");
    assert!(
        words.contains("is not authorized to perform: sqs:createqueue"),
        "{error}"
    );
    let recorded = f.recorded(&deployment).await;
    for want in [
        "$ tofu init",
        "$ tofu plan",
        "$ tofu apply",
        "api error AccessDenied",
    ] {
        assert!(recorded.contains(want), "{want}: {recorded}");
    }
    assert!(!recorded.contains("hunter2-denied-token"), "{recorded}");
}

#[test]
fn a_failure_after_the_driver_accepted_a_change_is_uncertain() {
    let transient = || DriverError::Transient {
        message: "503 while polling".into(),
        retry_after: None,
    };
    assert!(matches!(
        mutation_failure(transient(), false),
        ExecFailure::Retryable { .. }
    ));
    assert!(matches!(
        mutation_failure(transient(), true),
        ExecFailure::Uncertain { error: e, .. } if e.contains("503 while polling")
    ));
    assert!(matches!(
        mutation_failure(DriverError::Conflict("state is locked".into()), false),
        ExecFailure::Permanent(_)
    ));
}

#[tokio::test]
async fn a_pin_reaches_the_driver_and_the_version_it_ran_comes_back() {
    let f = Fixture::new().await;
    let defs = f.define(plain_pg(), "openporch/none").await;
    let (deployment, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    all_provisioned(&outcomes);
    // Unpinned, the driver ran its own version, which the deployment records.
    assert_eq!(f.driver.puts()[0].pin, None);
    let snapshot = f
        .store
        .deployment_snapshot(ORG, "shop", "development", &deployment.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot["pins"][DB], json!({"commit": "tip"}));

    let db = f.active(DB).await;
    let other = Guresid::new("0123456789abcdef0123456789abcdef").unwrap();
    let mut job = provision_job(&db, other);
    job.pin = Some(json!({"commit": "recorded"}));
    let result = f
        .executor(Arc::new(NoPermits))
        .provision(job)
        .await
        .unwrap();
    assert_eq!(
        f.driver.puts().last().unwrap().pin,
        Some(json!({"commit": "recorded"}))
    );
    assert_eq!(result.pin, Some(json!({"commit": "recorded"})));
}

#[tokio::test]
async fn a_pin_is_checked_with_the_definitions_secrets_and_changes_nothing() {
    let f = Fixture::new().await;
    let pg = def(
        "pg",
        "postgres",
        "test/fake",
        json!({"secret_refs": {"master": {"store": "openporch", "ref": "defs/pg/master"}}}),
    );
    let defs = f.define(pg, "openporch/none").await;
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    all_provisioned(&outcomes);
    let db = f.active(DB).await;
    let puts = f.driver.puts().len();
    let executor = f.executor(Arc::new(NoPermits));
    let check = |commit: &str| {
        let mut job = provision_job(&db, db.guresid.parse().unwrap());
        job.pin = Some(json!({"commit": commit}));
        executor.check_pin(job)
    };

    check("recorded").await.unwrap();
    let checked = f.driver.pin_checks.lock().unwrap().last().cloned().unwrap();
    assert_eq!(checked.pin, Some(json!({"commit": "recorded"})));
    assert_eq!(secret_values(&checked), [MASTER]);
    // A version that is gone is refused, redacted, and nothing ran.
    let Err(ExecFailure::Permanent(error)) = check("lost").await else {
        panic!("not refused");
    };
    assert!(error.contains("can no longer be fetched"), "{error}");
    assert!(!error.contains(MASTER), "{error}");
    assert_eq!(f.driver.puts().len(), puts);

    // A definition that no longer matches does not get its secrets read.
    sqlx::query("UPDATE criteria SET app_id = 'billing' WHERE definition_id = 'pg'")
        .execute(f.store.pool())
        .await
        .unwrap();
    let checks = f.driver.pin_checks.lock().unwrap().len();
    let Err(ExecFailure::Permanent(error)) = check("recorded").await else {
        panic!("not refused");
    };
    assert!(error.contains("no longer matches"), "{error}");
    assert_eq!(f.driver.pin_checks.lock().unwrap().len(), checks);
}

#[tokio::test]
async fn pinned_artifacts_are_checked_with_the_workloads_account() {
    let f = Fixture::new().await;
    f.account().await;
    let mut pg = plain_pg();
    pg.driver_account = Some("aws-main".into());
    f.define(pg, "openporch/none").await;
    let executor = f.executor(Arc::new(NoPermits));
    let check = |artifacts: &[&str]| crate::planner::ArtifactCheck {
        context: crate::planner::JobContext {
            org: ORG.parse().unwrap(),
            app: "shop".parse().unwrap(),
            env: "development".parse().unwrap(),
            env_type: "development".parse().unwrap(),
            deployment_id: "d-test".into(),
            permits: Vec::new(),
        },
        descriptor: Descriptor::parse(DB).unwrap(),
        definition_id: "pg".parse().unwrap(),
        account: "aws-main".parse().unwrap(),
        artifacts: artifacts.iter().map(|a| (*a).to_owned()).collect(),
    };
    let checked = || f.sts.objects.lock().unwrap().clone();

    // An object named without a version is not checked.
    executor
        .check_artifacts(check(&["s3://artifacts/latest.zip", "."]))
        .await
        .unwrap();
    assert!(checked().is_empty());

    // A version is read with the account's credentials.
    executor
        .check_artifacts(check(&["s3://artifacts/w.zip?versionId=v1"]))
        .await
        .unwrap();
    assert_eq!(
        checked(),
        [(
            Some("AKIATEST".to_owned()),
            "s3://artifacts/w.zip?versionId=v1".to_owned()
        )]
    );

    // A version that is gone is named, and nothing is checked after it.
    let failure = executor
        .check_artifacts(check(&[
            "s3://artifacts/w.zip?versionId=gone",
            "s3://artifacts/x.zip?versionId=v2",
        ]))
        .await
        .unwrap_err();
    assert!(
        matches!(&failure, ExecFailure::Permanent(e)
            if e.contains("artifact `s3://artifacts/w.zip?versionId=gone`")
                && e.contains("no longer exists")),
        "{failure:?}"
    );
    assert_eq!(checked().len(), 2);

    // An ECR image pinned to a digest is checked too; one named by tag, or in
    // another registry, is not.
    let ecr = "111122223333.dkr.ecr.eu-west-1.amazonaws.com/web";
    let kept = format!("{ecr}@sha256:{}", "ab".repeat(32));
    executor
        .check_artifacts(check(&[
            &kept,
            &format!("{ecr}:1"),
            &format!("docker.io/library/nginx@sha256:{}", "0".repeat(64)),
        ]))
        .await
        .unwrap();
    assert_eq!(checked()[2..], [(Some("AKIATEST".to_owned()), kept)]);
    let deleted = format!("{ecr}@sha256:{}", "0".repeat(64));
    let failure = executor
        .check_artifacts(check(&[&deleted]))
        .await
        .unwrap_err();
    assert!(
        matches!(&failure, ExecFailure::Permanent(e)
            if e.contains(&format!("image `{deleted}`")) && e.contains("no longer exists")),
        "{failure:?}"
    );

    // A definition that no longer matches does not get its account.
    sqlx::query("UPDATE criteria SET app_id = 'billing' WHERE definition_id = 'pg'")
        .execute(f.store.pool())
        .await
        .unwrap();
    let failure = executor
        .check_artifacts(check(&["s3://artifacts/w.zip?versionId=v1"]))
        .await
        .unwrap_err();
    assert!(
        matches!(&failure, ExecFailure::Permanent(e) if e.contains("no longer matches")),
        "{failure:?}"
    );
    assert_eq!(checked().len(), 4);
}

#[tokio::test]
async fn artifacts_are_pinned_to_their_current_version_with_the_workloads_account() {
    let f = Fixture::new().await;
    f.account().await;
    let mut pg = plain_pg();
    pg.driver_account = Some("aws-main".into());
    f.define(pg, "openporch/none").await;
    let executor = f.executor(Arc::new(NoPermits));
    let pin = |artifact: &str| crate::planner::ArtifactPin {
        context: crate::planner::JobContext {
            org: ORG.parse().unwrap(),
            app: "shop".parse().unwrap(),
            env: "development".parse().unwrap(),
            env_type: "development".parse().unwrap(),
            deployment_id: "acceptance".into(),
            permits: Vec::new(),
        },
        descriptor: Descriptor::parse(DB).unwrap(),
        definition_id: "pg".parse().unwrap(),
        account: "aws-main".parse().unwrap(),
        artifact: artifact.to_owned(),
    };
    let read = || f.sts.objects.lock().unwrap().clone();

    let pinned = executor
        .pin_artifact(pin("s3://artifacts/w%20x.zip"))
        .await
        .unwrap();
    assert_eq!(pinned, "s3://artifacts/w x.zip?versionId=v7");
    assert_eq!(
        read(),
        [(
            Some("AKIATEST".to_owned()),
            "s3://artifacts/w x.zip".to_owned()
        )]
    );

    for (artifact, expected) in [
        ("s3://plain/w.zip", "enable versioning"),
        ("s3://other/w.zip", "does not exist"),
        ("https://example.com/w.zip", "not an S3 object"),
    ] {
        let failure = executor.pin_artifact(pin(artifact)).await.unwrap_err();
        assert!(
            matches!(&failure, ExecFailure::Permanent(e) if e.contains(expected)),
            "{artifact}: {failure:?}"
        );
    }

    // A definition that no longer matches does not lend its account.
    sqlx::query("UPDATE criteria SET app_id = 'billing' WHERE definition_id = 'pg'")
        .execute(f.store.pool())
        .await
        .unwrap();
    let failure = executor
        .pin_artifact(pin("s3://artifacts/w.zip"))
        .await
        .unwrap_err();
    assert!(
        matches!(&failure, ExecFailure::Permanent(e) if e.contains("no longer matches")),
        "{failure:?}"
    );
    assert_eq!(read().len(), 3);
}

#[tokio::test]
async fn ecr_images_are_pinned_to_their_digest_with_the_workloads_account() {
    let f = Fixture::new().await;
    f.account().await;
    let mut pg = plain_pg();
    pg.driver_account = Some("aws-main".into());
    f.define(pg, "openporch/none").await;
    let executor = f.executor(Arc::new(NoPermits));
    let pin = |image: &str| crate::planner::ImagePin {
        context: crate::planner::JobContext {
            org: ORG.parse().unwrap(),
            app: "shop".parse().unwrap(),
            env: "development".parse().unwrap(),
            env_type: "development".parse().unwrap(),
            deployment_id: "acceptance".into(),
            permits: Vec::new(),
        },
        descriptor: Descriptor::parse(DB).unwrap(),
        definition_id: "pg".parse().unwrap(),
        account: "aws-main".parse().unwrap(),
        image: image.to_owned(),
    };
    let registry = "111122223333.dkr.ecr.eu-west-1.amazonaws.com";

    let pinned = executor
        .pin_image(pin(&format!("{registry}/web:1")))
        .await
        .unwrap();
    assert_eq!(pinned, format!("{registry}/web@sha256:{}", "ab".repeat(32)));
    assert_eq!(
        f.sts.objects.lock().unwrap().clone(),
        [(Some("AKIATEST".to_owned()), format!("{registry}/web:1"))]
    );

    for (image, expected) in [
        (format!("{registry}/web:2"), "does not exist"),
        ("nginx:1".to_owned(), "not an ECR image"),
    ] {
        let failure = executor.pin_image(pin(&image)).await.unwrap_err();
        assert!(
            matches!(&failure, ExecFailure::Permanent(e) if e.contains(expected)),
            "{image}: {failure:?}"
        );
    }
}

#[tokio::test]
async fn an_observation_keeps_only_a_cookie_the_driver_can_read() {
    let f = Fixture::new().await;
    let defs = f.define(plain_pg(), "openporch/none").await;
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    all_provisioned(&outcomes);
    let db = f.active(DB).await;
    let job = provision_job(&db, db.guresid.parse().unwrap());
    let executor = f.executor(allow());
    let opened = |sealed: Option<Sealed>| {
        let mut job = job.clone();
        job.cookie = sealed;
        executor.open_cookie(&job).unwrap()
    };

    // A failed observation keeps the cookie that came with it.
    *f.driver.get_fails.lock().unwrap() = true;
    *f.driver.observed_cookie.lock().unwrap() = Some(Cookie::new(1, "n=7").unwrap());
    let observed = executor.observe(job.clone(), false).await;
    assert!(
        matches!(observed.result, Err(ExecFailure::Retryable { .. })),
        "{observed:?}"
    );
    assert_eq!(
        opened(observed.cookie),
        Some(Cookie::new(1, "n=7").unwrap())
    );

    // A cookie in a version the driver does not declare is not kept.
    *f.driver.get_fails.lock().unwrap() = false;
    *f.driver.observed_cookie.lock().unwrap() = Some(Cookie::new(2, "n=8").unwrap());
    let observed = executor.observe(job.clone(), false).await;
    assert!(observed.result.is_ok(), "{observed:?}");
    assert!(observed.cookie.is_none());

    // A creation found finished with one cannot be recorded: the resource
    // could not be changed again, so the outcome stays unknown.
    let mut creation = job;
    creation.existing = false;
    let observed = executor.observe(creation, false).await;
    match observed.result {
        Err(ExecFailure::Uncertain { error, .. }) => {
            assert!(error.contains("version 2"), "{error}");
        }
        other => panic!("{other:?}"),
    }
    assert!(observed.cookie.is_none());
}

impl Fixture {
    /// Registers `sm`, a Secrets Manager store read with `aws-main`, and grants
    /// the organization each of `refs` in it.
    async fn aws_store(&self, refs: &[&str]) {
        self.account().await;
        let store = openporch_store::SecretStoreRecord {
            id: "sm".into(),
            ty: "aws-secrets-manager".into(),
            config: json!({"region": "eu-west-1", "cloud_account": "aws-main"})
                .as_object()
                .unwrap()
                .clone(),
            primary: false,
            created_at: 0,
            generation: 0,
        };
        self.store
            .create_secret_store(ORG, &store, audit("POST", "/orgs/acme/secretstores"))
            .await
            .unwrap();
        for r in refs {
            self.store
                .create_grant(
                    ORG,
                    &NewGrant {
                        store: "sm".into(),
                        reference: (*r).into(),
                        app_id: None,
                        env_id: None,
                        org_wide: true,
                    },
                    audit("POST", "/orgs/acme/secretstores/sm/grants"),
                )
                .await
                .unwrap();
        }
    }
}

/// The Definition with references from two stores scenario: one secret from
/// the built-in store and one from Secrets Manager, read with the store's
/// cloud account, both reach the driver and neither reaches the log.
#[tokio::test]
async fn a_definition_reads_secrets_from_two_stores() {
    let f = Fixture::new().await;
    f.aws_store(&["prod/db-password"]).await;
    let pg = def(
        "pg",
        "postgres",
        "test/fake",
        json!({"secret_refs": {
            "master": {"store": "openporch", "ref": "defs/pg/master"},
            "external": {"store": "sm", "ref": "prod/db-password"},
        }}),
    );
    let defs = f.define(pg, "openporch/none").await;
    let (deployment, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    all_provisioned(&outcomes);
    let secrets = f.driver.puts()[0].secrets.expose().clone();
    assert_eq!(secrets["master"], MASTER);
    assert_eq!(secrets["external"], EXTERNAL);
    assert!(
        f.sts.objects.lock().unwrap().contains(&(
            Some("AKIATEST".into()),
            "Secrets Manager `prod/db-password` in eu-west-1".into()
        )),
        "{:?}",
        f.sts.objects.lock().unwrap()
    );
    let recorded = f.recorded(&deployment).await;
    for plaintext in [MASTER, EXTERNAL, ACCOUNT_KEY] {
        assert!(!recorded.contains(plaintext), "{plaintext}: {recorded}");
    }
}

#[tokio::test]
async fn an_external_secret_needs_a_grant_and_must_exist() {
    let f = Fixture::new().await;
    f.aws_store(&["prod/missing"]).await;
    let with = |r: &str| {
        def(
            "pg",
            "postgres",
            "test/fake",
            json!({"secret_refs": {"external": {"store": "sm", "ref": r}}}),
        )
    };
    let defs = f.define(with("prod/missing"), "openporch/none").await;
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    let error = failed(&outcomes, DB);
    assert!(
        error.contains("secret `prod/missing` not found in store `sm`"),
        "{error}"
    );
    assert!(f.driver.puts().is_empty(), "the driver was called");

    // Without a grant the store is never asked.
    sqlx::query("DELETE FROM secret_grants WHERE store_id = 'sm'")
        .execute(f.store.pool())
        .await
        .unwrap();
    f.sts.objects.lock().unwrap().clear();
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    let error = failed(&outcomes, DB);
    assert!(error.contains("no grant"), "{error}");
    assert!(f.sts.objects.lock().unwrap().is_empty());
}

/// The Store unreachable scenario for an AWS store: the error names the store
/// and the reference, and the driver is not called.
#[tokio::test]
async fn an_unreachable_aws_store_fails_the_resource_naming_store_and_reference() {
    let f = Fixture::new().await;
    f.aws_store(&["down/db-password"]).await;
    let pg = def(
        "pg",
        "postgres",
        "test/fake",
        json!({"secret_refs": {"external": {"store": "sm", "ref": "down/db-password"}}}),
    );
    let defs = f.define(pg, "openporch/none").await;
    let (deployment, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    let error = failed(&outcomes, DB);
    assert!(
        error.contains("secret `down/db-password` in store `sm` could not be read"),
        "{error}"
    );
    assert!(f.driver.puts().is_empty(), "the driver was called");
    assert!(!f.recorded(&deployment).await.contains(ACCOUNT_KEY));
}

#[test]
fn external_references_name_a_secret_in_the_stores_region() {
    let store = |ty: &str, region: &str| openporch_store::SecretStoreRecord {
        id: "s".into(),
        ty: ty.into(),
        config: json!({"region": region, "cloud_account": "a"})
            .as_object()
            .unwrap()
            .clone(),
        primary: false,
        created_at: 0,
        generation: 0,
    };
    let r = |name: &str, version: Option<&str>| SecretRef {
        store: "s".into(),
        reference: name.into(),
        version: version.map(str::to_owned),
    };
    let ssm = external_secret(&store("aws-ssm", "eu-north-1"), &r("/app/db", Some("3"))).unwrap();
    assert_eq!(ssm.service, SecretService::Ssm);
    assert_eq!(ssm.region, "eu-north-1");
    assert_eq!(ssm.version.as_deref(), Some("3"));
    let e = external_secret(&store("aws-ssm", "eu-north-1"), &r("/app/db", Some("x"))).unwrap_err();
    assert!(e.contains("are numbers"), "{e}");
    let e = external_secret(&store("aws-ssm", "evil.example/"), &r("a", None)).unwrap_err();
    assert!(e.contains("config.region"), "{e}");
    let e = external_secret(&store("vault", "eu-north-1"), &r("a", None)).unwrap_err();
    assert!(e.contains("cannot be read"), "{e}");
}

/// With an AWS store primary, a driver's secret output is written there under
/// the resource's own name, and the workload that uses it reads it back.
#[tokio::test]
async fn secret_outputs_go_to_an_external_primary_store() {
    let f = Fixture::new().await;
    f.aws_store(&[]).await;
    f.store
        .set_primary_secret_store(ORG, "sm", audit("PATCH", "/orgs/acme/secretstores/sm"))
        .await
        .unwrap();
    let defs = f.define(plain_pg(), "test/fake").await;
    let (deployment, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    all_provisioned(&outcomes);
    let db = f.active(DB).await;
    let password = &db.secret_outputs["password"];
    assert_eq!(password.store, "sm");
    assert_eq!(
        password.reference,
        format!("openporch/acme/resources/{}/outputs/password", db.guresid)
    );
    assert_eq!(password.version.as_deref(), Some("v1"));
    assert_eq!(
        f.sts
            .written
            .lock()
            .unwrap()
            .get(&password.reference)
            .map(String::as_str),
        Some(PASSWORD)
    );
    // The workload got the password from the store, as its own resource's
    // output, without a grant.
    let puts = f.driver.puts();
    let workload = puts.iter().find(|r| r.resource_type == "workload").unwrap();
    assert_eq!(
        workload.resource_secrets.expose()["spec"]["containers"]["web"]["variables"]["DB_PASSWORD"],
        PASSWORD
    );
    let recorded = f.recorded(&deployment).await;
    for plaintext in [PASSWORD, ACCOUNT_KEY] {
        assert!(!recorded.contains(plaintext), "{plaintext}: {recorded}");
    }

    // The store holds the resource's outputs, so it stays even once it is no
    // longer primary.
    let patch = audit("PATCH", "/orgs/acme/secretstores/openporch");
    f.store
        .set_primary_secret_store(ORG, "openporch", patch)
        .await
        .unwrap();
    let error = f
        .store
        .delete_secret_store(ORG, "sm", audit("DELETE", "/orgs/acme/secretstores/sm"))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("referenced by resources"), "{error}");
    assert!(error.contains(db.guresid.as_str()), "{error}");
}

/// A definition's own name in an external store is its own only once
/// openporch created the secret there: a secret someone else put at that name
/// still needs a grant.
#[tokio::test]
async fn an_external_secret_at_an_owners_name_needs_a_grant_unless_openporch_created_it() {
    let f = Fixture::new().await;
    f.aws_store(&[]).await;
    let name = "openporch/acme/defs/pg/master";
    f.sts
        .written
        .lock()
        .unwrap()
        .insert(name.into(), "planted".into());
    let pg = def(
        "pg",
        "postgres",
        "test/fake",
        json!({"secret_refs": {"master": {"store": "sm", "ref": name}}}),
    );
    let error = f
        .store
        .create_definition(ORG, &pg, audit("POST", "/orgs/acme/resources/defs"))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("no grant covers it"), "{error}");

    // Once openporch created it, it is the definition's own, but only while
    // the account's credentials are pinned: an unpinned key can be replaced,
    // and with it the AWS account, without the account changing.
    f.record(name, true, "id").await;
    let mut account = f
        .store
        .account(ORG, "aws-main")
        .await
        .unwrap()
        .unwrap()
        .account;
    let pinned = account.secret_refs.clone();
    for r in account.secret_refs.values_mut() {
        r.version = None;
    }
    let put = audit("PUT", "/orgs/acme/resources/accounts/aws-main");
    let same = f.sts.account.lock().unwrap().clone();
    f.store
        .update_account(ORG, &account, Some(&same), put.clone())
        .await
        .unwrap();
    assert_eq!(f.state(name).await, Some(true));
    let error = f
        .store
        .create_definition(ORG, &pg, audit("POST", "/orgs/acme/resources/defs"))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("no grant covers it"), "{error}");
    account.secret_refs = pinned;
    f.store
        .update_account(ORG, &account, Some(&same), put)
        .await
        .unwrap();
    f.plant(name, "created", Some("id"));
    let defs = f.define(pg, "openporch/none").await;
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    all_provisioned(&outcomes);
    assert_eq!(f.driver.puts()[0].secrets.expose()["master"], "created");
}

/// A secret openporch created but someone then replaced, without its create
/// ID, is not read as its owner's own: the record is forgotten and the read
/// refused before the driver gets it.
#[tokio::test]
async fn a_replaced_external_secret_is_not_read_as_its_owners() {
    let f = Fixture::new().await;
    f.aws_store(&[]).await;
    let name = "openporch/acme/defs/pg/master";
    f.record(name, true, "id").await;
    f.plant(name, "replacement", Some("someone-else"));
    let pg = def(
        "pg",
        "postgres",
        "test/fake",
        json!({"secret_refs": {"master": {"store": "sm", "ref": name}}}),
    );
    let defs = f.define(pg, "openporch/none").await;
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    let failure = format!("{outcomes:?}");
    assert!(failure.contains("replaced outside openporch"), "{failure}");
    assert!(f.driver.puts().is_empty());
    assert_eq!(f.state(name).await, None);
}

impl Fixture {
    /// `sm`, opened as the executor opens a primary store.
    async fn open_sm(&self) -> ExternalStore {
        let record = self.store.secret_store(ORG, "sm").await.unwrap().unwrap();
        let account = self
            .store
            .account(ORG, "aws-main")
            .await
            .unwrap()
            .unwrap()
            .account;
        let credentials = self
            .cloud
            .resolve(
                &account,
                self.cloud.generation(),
                self.secrets.as_ref(),
                Duration::from_secs(60),
            )
            .await
            .unwrap();
        ExternalStore::open(
            self.cloud.clone(),
            credentials,
            record,
            ORG,
            self.store.clone(),
        )
        .await
        .unwrap()
    }

    /// Whether openporch confirmed (`Some(true)`) or is creating
    /// (`Some(false)`) `name` in `sm`.
    async fn state(&self, name: &str) -> Option<bool> {
        self.store
            .external_secret(ORG, "sm", name)
            .await
            .unwrap()
            .map(|r| r.confirmed)
    }

    /// The current generation of `sm`.
    async fn generation(&self) -> i64 {
        self.store
            .secret_store(ORG, "sm")
            .await
            .unwrap()
            .unwrap()
            .generation
    }

    /// Records a create of `name` in `sm`, in the fake STS's account.
    async fn record(&self, name: &str, confirmed: bool, create_id: &str) {
        let record = openporch_store::ExternalSecretRecord {
            aws_account: self.sts.account.lock().unwrap().clone(),
            region: "eu-west-1".into(),
            create_id: create_id.into(),
            confirmed,
        };
        let prior = self
            .store
            .external_secret(ORG, "sm", name)
            .await
            .unwrap()
            .map(|r| r.create_id);
        assert!(
            self.store
                .record_external_secret(
                    ORG,
                    "sm",
                    name,
                    &record,
                    prior.as_deref(),
                    self.generation().await
                )
                .await
                .unwrap()
        );
    }

    /// Puts a secret at `name`, as if someone created it with `tag`.
    fn plant(&self, name: &str, value: &str, tag: Option<&str>) {
        self.sts
            .written
            .lock()
            .unwrap()
            .insert(name.into(), value.into());
        if let Some(tag) = tag {
            self.sts
                .tags
                .lock()
                .unwrap()
                .insert(name.into(), tag.into());
        }
    }
}

/// The first write to a generated name creates the secret; a later one adds a
/// version. A name someone else took is refused, and a create whose answer
/// was lost is recognized when it is retried.
#[tokio::test]
async fn external_writes_create_once_and_never_write_over_others() {
    let f = Fixture::new().await;
    f.aws_store(&[]).await;
    let store = f.open_sm().await;
    let first = store
        .write("defs/pg/x", &SecretValue::new("one"))
        .await
        .unwrap();
    let second = store
        .write("defs/pg/x", &SecretValue::new("two"))
        .await
        .unwrap();
    assert_eq!(first.reference, "openporch/acme/defs/pg/x");
    assert_eq!(
        (first.version.as_deref(), second.version.as_deref()),
        (Some("v1"), Some("v2"))
    );
    assert_eq!(f.state("openporch/acme/defs/pg/x").await, Some(true));

    // Someone else's secret at a generated name is left as it is, and the
    // record of the attempt is dropped, so a retry is refused too.
    let taken = "openporch/acme/defs/taken/x";
    f.plant(taken, "theirs", None);
    for _ in 0..2 {
        let error = store
            .write("defs/taken/x", &SecretValue::new("three"))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("not created by openporch"), "{error}");
        assert_eq!(f.sts.written.lock().unwrap()[taken], "theirs");
        assert_eq!(f.state(taken).await, None);
    }

    // A create that happened, but whose answer or confirmation was lost,
    // left its pending record and its tag: the retry adds a version and
    // confirms it.
    let lost = "openporch/acme/defs/pg/lost";
    f.record(lost, false, "lost-id").await;
    f.plant(lost, "first try", Some("lost-id"));
    let retried = store
        .write("defs/pg/lost", &SecretValue::new("retry"))
        .await
        .unwrap();
    assert_eq!(retried.version.as_deref(), Some("v2"));
    assert_eq!(f.sts.written.lock().unwrap()[lost], "retry");
    assert_eq!(f.state(lost).await, Some(true));

    // A pending record does not make someone else's secret openporch's: it
    // carries no create ID, or another one.
    for (name, tag) in [("pending-a", None), ("pending-b", Some("theirs"))] {
        let full = format!("openporch/acme/defs/pg/{name}");
        f.record(&full, false, "mine").await;
        f.plant(&full, "theirs", tag);
        let error = store
            .write(&format!("defs/pg/{name}"), &SecretValue::new("mine"))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("not created by openporch"), "{error}");
        assert_eq!(f.sts.written.lock().unwrap()[&full], "theirs");
        assert_eq!(f.state(&full).await, None);
    }

    // Nor does a confirmed record once the secret was replaced by one
    // without its tag.
    let replaced = "openporch/acme/defs/pg/replaced";
    f.record(replaced, true, "mine").await;
    f.plant(replaced, "theirs", Some("other"));
    let error = store
        .write("defs/pg/replaced", &SecretValue::new("mine"))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("not created by openporch"), "{error}");
    assert_eq!(f.sts.written.lock().unwrap()[replaced], "theirs");
}

/// Static keys AWS refuses fail the deployment before the driver changes
/// anything, not when its secret outputs are stored.
#[tokio::test]
async fn a_primary_store_with_refused_credentials_fails_before_the_driver() {
    let f = Fixture::new().await;
    f.aws_store(&[]).await;
    f.store
        .set_primary_secret_store(ORG, "sm", audit("PATCH", "/orgs/acme/secretstores/sm"))
        .await
        .unwrap();
    *f.sts.account.lock().unwrap() = "revoked".into();
    let defs = f.define(plain_pg(), "test/fake").await;
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    let failure = format!("{outcomes:?}");
    assert!(failure.contains("InvalidClientTokenId"), "{failure}");
    assert!(f.driver.puts().is_empty());
}

/// A secret whose ownership is forgotten between its authorization and its
/// read, as when its store is repointed, is authorized again after the read
/// and not handed to the driver.
#[tokio::test]
async fn ownership_lost_during_a_read_is_noticed_before_the_driver() {
    let f = Fixture::new().await;
    f.aws_store(&[]).await;
    let name = "openporch/acme/defs/pg/master";
    f.record(name, true, "id").await;
    f.plant(name, "created", Some("id"));
    let pg = def(
        "pg",
        "postgres",
        "test/fake",
        json!({"secret_refs": {"master": {"store": "sm", "ref": name}}}),
    );
    let defs = f.define(pg, "openporch/none").await;
    *f.sts.repoint_on_read.lock().unwrap() = Some(f.store.pool().clone());
    let (_, outcomes) = f.deploy(&defs, Arc::new(NoPermits)).await;
    let failure = format!("{outcomes:?}");
    assert!(
        failure.contains("no grant lets definition `pg` use"),
        "{failure}"
    );
    assert!(f.driver.puts().is_empty());
}

/// Records change only for the writer that read them: a writer that saw no
/// record cannot replace another's claim, and one whose create lost cannot
/// forget the winner's record.
#[tokio::test]
async fn concurrent_writers_never_replace_each_others_records() {
    let f = Fixture::new().await;
    f.aws_store(&[]).await;
    let name = "openporch/acme/defs/pg/x";
    let record = |id: &str, confirmed| openporch_store::ExternalSecretRecord {
        aws_account: "111122223333".into(),
        region: "eu-west-1".into(),
        create_id: id.into(),
        confirmed,
    };
    let s = &f.store;
    assert!(
        s.record_external_secret(ORG, "sm", name, &record("a", false), None, 0)
            .await
            .unwrap()
    );
    assert!(
        !s.record_external_secret(ORG, "sm", name, &record("b", false), None, 0)
            .await
            .unwrap()
    );
    assert!(
        s.record_external_secret(ORG, "sm", name, &record("a", true), Some("a"), 0)
            .await
            .unwrap()
    );
    assert!(
        !s.record_external_secret(ORG, "sm", name, &record("b", true), Some("b"), 0)
            .await
            .unwrap()
    );
    s.forget_external_secret(ORG, "sm", name, "b")
        .await
        .unwrap();
    let kept = s.external_secret(ORG, "sm", name).await.unwrap().unwrap();
    assert_eq!((kept.create_id.as_str(), kept.confirmed), ("a", true));
    s.forget_external_secret(ORG, "sm", name, "a")
        .await
        .unwrap();
    assert_eq!(f.state(name).await, None);

    // A write that opened the store before it was repointed records nothing.
    let store = f.open_sm().await;
    let config = json!({"region": "us-east-1", "cloud_account": "aws-main"});
    f.store
        .update_secret_store(
            ORG,
            "sm",
            config.as_object().unwrap(),
            audit("PATCH", "/orgs/acme/secretstores/sm"),
        )
        .await
        .unwrap();
    assert!(
        !s.record_external_secret(ORG, "sm", name, &record("c", false), None, 0)
            .await
            .unwrap()
    );
    let error = store
        .write("defs/pg/x", &SecretValue::new("stale"))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("changed during the write"), "{error}");
    assert_eq!(f.state(name).await, None);
    assert!(!f.sts.written.lock().unwrap().contains_key(name));

    // A write to a secret openporch owns returns no reference when the store
    // was repointed while the value was written: the row that survived the
    // read below is checked again against the generation the write opened.
    let config = json!({"region": "eu-west-1", "cloud_account": "aws-main"});
    f.store
        .update_secret_store(
            ORG,
            "sm",
            config.as_object().unwrap(),
            audit("PATCH", "/orgs/acme/secretstores/sm"),
        )
        .await
        .unwrap();
    f.record(name, true, "owned").await;
    f.plant(name, "old", Some("owned"));
    let store = f.open_sm().await;
    sqlx::query("UPDATE secret_stores SET generation = generation + 1")
        .execute(f.store.pool())
        .await
        .unwrap();
    let error = store
        .write("defs/pg/x", &SecretValue::new("late"))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("changed during the write"), "{error}");
}

/// What openporch created is bound to where it was created: the AWS account
/// STS reported and the region. Repointing the store, or account credentials
/// that may reach another AWS account, forget it; a write in another AWS
/// account treats the name as unknown.
#[tokio::test]
async fn external_ownership_is_bound_to_the_aws_account_and_region() {
    let f = Fixture::new().await;
    f.aws_store(&[]).await;
    let name = "openporch/acme/defs/pg/x";
    f.record(name, true, "id").await;
    let config = |region: &str| {
        json!({"region": region, "cloud_account": "aws-main"})
            .as_object()
            .unwrap()
            .clone()
    };
    let update = audit("PATCH", "/orgs/acme/secretstores/sm");
    f.store
        .update_secret_store(ORG, "sm", &config("eu-west-1"), update.clone())
        .await
        .unwrap();
    assert_eq!(f.state(name).await, Some(true));
    f.store
        .update_secret_store(ORG, "sm", &config("us-east-1"), update.clone())
        .await
        .unwrap();
    assert_eq!(f.state(name).await, None);
    f.store
        .update_secret_store(ORG, "sm", &config("eu-west-1"), update)
        .await
        .unwrap();
    assert_eq!(f.state(name).await, None);

    // New credentials keep it only where STS verified they still reach.
    let mut account = f
        .store
        .account(ORG, "aws-main")
        .await
        .unwrap()
        .unwrap()
        .account;
    let put = audit("PUT", "/orgs/acme/resources/accounts/aws-main");
    let same = f.sts.account.lock().unwrap().clone();
    f.store
        .update_account(ORG, &account, None, put.clone())
        .await
        .unwrap();
    for (key, verified, kept) in [
        ("AKIANEW", Some(same.as_str()), true),
        ("AKIANEWER", Some("999999999999"), false),
        ("AKIANEWEST", None, false),
    ] {
        f.record(name, true, "id").await;
        account.config.insert("access_key_id".into(), json!(key));
        f.store
            .update_account(ORG, &account, verified, put.clone())
            .await
            .unwrap();
        assert_eq!(f.state(name).await.is_some(), kept, "{key}");
    }

    // An unchanged account keeps it without a check.
    f.record(name, true, "id").await;
    f.store
        .update_account(ORG, &account, None, put)
        .await
        .unwrap();
    assert_eq!(f.state(name).await, Some(true));

    // A write whose credentials reach another AWS account does not trust the
    // record: the secret there is someone else's.
    f.plant(name, "theirs", Some("id"));
    *f.sts.account.lock().unwrap() = "444455556666".into();
    let error = f
        .open_sm()
        .await
        .write("defs/pg/x", &SecretValue::new("mine"))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("not created by openporch"), "{error}");
    assert_eq!(f.sts.written.lock().unwrap()[name], "theirs");
}
