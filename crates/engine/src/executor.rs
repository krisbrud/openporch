//! The in-process executor: authorizes and reads each secret a job needs,
//! obtains fresh cloud credentials, checks the driver's plan against the
//! deployment's permits, calls the driver and writes its secret outputs to the
//! primary store, returning only references.
//!
//! Secret values live only here and in the driver call. Each one is registered
//! with the job's [`RedactingLog`] as soon as it is read, so neither the log nor a
//! failure handed back to the planner carries it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use openporch_core::criteria::definition_weight;
use openporch_core::ids::{AccountId, DefinitionId, Descriptor, Guresid};
use openporch_core::model::{ResourceContext, SecretRef};
use openporch_core::placeholder::{Resolved, ResourceManifest};
use openporch_drivers::{
    Action, Capabilities, Cookie, Driver, DriverContext, DriverError, DriverInfo, DriverOutputs,
    DriverRegistry, DriverRequest, HttpDriver, HttpDriverError, Observation, Operation, Plan,
    SecretMap, Targets, call_timeout, check_cookie, converge, default_client, remove, with_timeout,
};
use openporch_store::secrets::{Keyring, Sealed, SecretError, SecretStore, SecretValue};
use openporch_store::{
    AccountStore, CatalogStore, DriverRecord, SecretOwner, SecretUseStore, StoreError,
};
use serde_json::{Map, Value};
use tokio::time::Instant;

use crate::cloud::{
    AwsCredentials, AwsSecret, CHECK_WINDOW, CREATE_ID_TAG, CloudError, CredentialResolver,
    EcrDigest, EcrImage, ExternalStore, Latest, S3Object, S3Version, external_secret, pinned_image,
};
use crate::planner::{
    ArtifactCheck, ArtifactPin, DeprovisionJob, DestructiveAction, ExecFailure, Executor, ImagePin,
    JobContext, JobLog, Observation as Observing, Observed, PermitCheck, PermitRequest,
    ProvisionJob, ProvisionResult, RedactingLog, SecretSource,
};
use crate::registry::{Lookup, OciImage, Reference, Registry, pinned_from_tag};

/// The version of the sealed cookie format, bound into its associated data.
const COOKIE_AAD: &str = "openporch-cookie:v1";

/// How long observing a resource for its current secret outputs may take,
/// whatever the resource's own call timeout.
const SOURCE_OBSERVE_TIMEOUT: Duration = Duration::from_secs(60);

/// A driver call ready to run.
struct Call {
    driver: Arc<dyn Driver>,
    req: DriverRequest,
    /// The call's timeout, within the deployment's deadline.
    timeout: Duration,
    /// What the job's cloud account resolved to, if it has one.
    target: Option<String>,
}

/// Runs driver calls in the server process.
pub struct LocalExecutor<S> {
    store: Arc<S>,
    drivers: Arc<DriverRegistry>,
    secrets: Arc<dyn SecretStore>,
    keyring: Arc<Keyring>,
    cloud: Arc<CredentialResolver>,
    checks: Arc<dyn PermitCheck>,
    /// Reads images in registries other than ECR; none when they are not
    /// pinned or checked.
    registry: Option<Arc<dyn Registry>>,
    /// The client external drivers with `https` targets are called with,
    /// built on first use unless one is given, so their connections are kept.
    http_client: std::sync::OnceLock<reqwest::Client>,
}

/// A job's driver, before an external one's token is read.
enum Found {
    /// An in-process driver.
    InProcess(Arc<dyn Driver>),
    /// An external driver's registration, with what it says about the driver.
    Registered(Box<(DriverRecord, DriverInfo)>),
}

impl Found {
    fn info(&self) -> &DriverInfo {
        match self {
            Self::InProcess(driver) => driver.info(),
            Self::Registered(found) => &found.1,
        }
    }
}

impl<S> std::fmt::Debug for LocalExecutor<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalExecutor")
            .field("drivers", &self.drivers.ids().collect::<Vec<_>>())
            .field("secrets", &self.secrets.id())
            .finish_non_exhaustive()
    }
}

impl<S> LocalExecutor<S>
where
    S: SecretUseStore + AccountStore + CatalogStore + 'static,
{
    /// An executor calling `drivers`, reading and writing secrets in `secrets`
    /// (the organization's primary store), sealing cookies with `keyring`,
    /// resolving cloud accounts with `cloud` and checking destructive plans with
    /// `checks`.
    pub fn new(
        store: Arc<S>,
        drivers: Arc<DriverRegistry>,
        secrets: Arc<dyn SecretStore>,
        keyring: Arc<Keyring>,
        cloud: Arc<CredentialResolver>,
        checks: Arc<dyn PermitCheck>,
    ) -> Self {
        Self {
            store,
            drivers,
            secrets,
            keyring,
            cloud,
            checks,
            registry: None,
            http_client: std::sync::OnceLock::new(),
        }
    }

    /// Pins and checks images in registries other than ECR with `registry`.
    pub fn with_registry(mut self, registry: Arc<dyn Registry>) -> Self {
        self.registry = Some(registry);
        self
    }

    /// Calls external drivers with `client`, which decides its own redirect,
    /// HTTPS and timeout settings, instead of the default one.
    pub fn with_http_client(mut self, client: reqwest::Client) -> Self {
        self.http_client = std::sync::OnceLock::from(client);
        self
    }

    /// The driver of `job`, without reading anything secret: an in-process
    /// one, or the external driver's registration as it is now. The
    /// registration is read for every job, so a changed or removed one takes
    /// effect at once.
    async fn find_driver(&self, job: &ProvisionJob) -> Result<Found, ExecFailure> {
        let id = job.driver_type.as_str();
        if let Some(driver) = self.drivers.get(id) {
            return Ok(Found::InProcess(driver));
        }
        let record = self
            .store
            .driver(job.context.org.as_str(), id)
            .await
            .map_err(|e| store_failure(e, &format!("driver `{id}` could not be read")))?
            .ok_or_else(|| {
                ExecFailure::Permanent(format!("driver `{id}` is not registered on this server"))
            })?;
        let info = registered_driver_info(&record);
        Ok(Found::Registered(Box::new((record, info))))
    }

    /// The driver `found` names, ready to call. An external driver's token is
    /// authorized and read here, registered with `log`, and never named by
    /// value in a failure.
    async fn open_driver(
        &self,
        job: &ProvisionJob,
        found: Found,
        log: &mut RedactingLog,
    ) -> Result<Arc<dyn Driver>, ExecFailure> {
        let (record, info) = match found {
            Found::InProcess(driver) => return Ok(driver),
            Found::Registered(found) => *found,
        };
        let id = record.id.as_str();
        let token = match &record.token {
            None => None,
            Some(r) => {
                let failed = |f: ExecFailure| {
                    prefixed(f, &format!("the token of driver `{id}` could not be used"))
                };
                let value = self
                    .authorized_read(&job.context, &[SecretOwner::Driver(id)], r, log)
                    .await
                    .map_err(failed)?;
                log.secret([value.expose()]);
                Some(value.expose().to_owned())
            }
        };
        let cannot = |e: HttpDriverError| {
            ExecFailure::Permanent(format!("driver `{id}` cannot be called: {e}"))
        };
        let client = match self.http_client.get() {
            Some(client) => client.clone(),
            // Registration requires `https`, and the token must never travel in
            // plain text, so a target stored any other way is refused.
            None if record.target.starts_with("https://") => {
                let client = default_client(true).map_err(cannot)?;
                self.http_client.get_or_init(|| client).clone()
            }
            None => {
                return Err(ExecFailure::Permanent(format!(
                    "driver `{id}` cannot be called: its target is not an https URL"
                )));
            }
        };
        let driver =
            HttpDriver::with_client(info, &record.target, token, client).map_err(cannot)?;
        Ok(Arc::new(driver))
    }

    /// The driver of `job`, ready to call: [`Self::find_driver`] and then
    /// [`Self::open_driver`].
    async fn driver(
        &self,
        job: &ProvisionJob,
        log: &mut RedactingLog,
    ) -> Result<Arc<dyn Driver>, ExecFailure> {
        let found = self.find_driver(job).await?;
        self.open_driver(job, found, log).await
    }

    /// Everything a driver call needs, with the secrets the job uses read and
    /// registered with `log`, and the call's timeout.
    async fn request(
        &self,
        job: &ProvisionJob,
        sources: &[(SecretRef, SecretSource)],
        check_criteria: bool,
        log: &mut RedactingLog,
    ) -> Result<Call, ExecFailure> {
        let driver = self.driver(job, log).await?;
        self.request_with(driver, job, sources, check_criteria, &BTreeMap::new(), log)
            .await
    }

    /// [`Self::request`] for `driver`, already found.
    /// `fresh` holds secret outputs read anew from the resources that made
    /// them, used instead of the stored ones once their use is authorized.
    async fn request_with(
        &self,
        driver: Arc<dyn Driver>,
        job: &ProvisionJob,
        sources: &[(SecretRef, SecretSource)],
        check_criteria: bool,
        fresh: &BTreeMap<SecretRef, SecretValue>,
        log: &mut RedactingLog,
    ) -> Result<Call, ExecFailure> {
        let values = match &job.inputs.values {
            Value::Object(values) => values.clone(),
            Value::Null => Map::new(),
            other => {
                return Err(ExecFailure::Permanent(format!(
                    "the driver inputs are not an object: {other}"
                )));
            }
        };
        let remaining = job.deadline.saturating_duration_since(Instant::now());
        let timeout = call_timeout(&values, Some(remaining)).map_err(driver_failure)?;

        let read = self
            .read_secrets(job, sources, check_criteria, fresh, log)
            .await?;
        let (resource, resource_secrets) = split(&job.inputs.resource, &read)?;
        let mut secrets = object(&job.inputs.secrets, &read, "`driver_inputs.secrets`")?;
        secrets.extend(object(
            &job.inputs.secret_refs,
            &read,
            "`driver_inputs.secret_refs`",
        )?);
        let (credentials, target) = match self.credentials(job, timeout, log).await? {
            Some((credentials, target)) => (Some(credentials), Some(target)),
            None => (None, None),
        };
        let cookie = self.open_cookie(job)?;
        let c = &job.context;
        let req = DriverRequest {
            guresid: job.guresid.clone(),
            operation: Operation {
                id: job.operation_id.clone(),
                fingerprint: job.input_fingerprint.clone(),
            },
            resource_type: job.descriptor.ty.to_string(),
            resource,
            resource_secrets: SecretMap::new(resource_secrets),
            resource_secret_paths: secret_paths(&job.inputs.resource),
            values,
            secrets: SecretMap::new(secrets),
            credentials,
            context: DriverContext {
                org: c.org.to_string(),
                app: c.app.to_string(),
                env: c.env.to_string(),
                env_type: c.env_type.to_string(),
                res_id: job.descriptor.id.to_string(),
                class: job.descriptor.class.to_string(),
            },
            cookie,
            permit: None,
            pin: job.pin.clone(),
            log: log.sink(),
            manifests: job.inputs.manifests.clone(),
        };
        Ok(Call {
            driver,
            req,
            timeout,
            target,
        })
    }

    /// Authorizes and reads every secret reference in the job's inputs. Each
    /// reference passes [`SecretUseStore::authorize_secret_use`] for the
    /// deploying application and environment immediately before it is read.
    async fn read_secrets(
        &self,
        job: &ProvisionJob,
        sources: &[(SecretRef, SecretSource)],
        check_criteria: bool,
        fresh: &BTreeMap<SecretRef, SecretValue>,
        log: &mut RedactingLog,
    ) -> Result<BTreeMap<SecretRef, SecretValue>, ExecFailure> {
        let mut definition_refs = BTreeSet::new();
        references(&job.inputs.secret_refs, &mut definition_refs);
        let mut input_refs = BTreeSet::new();
        references(&job.inputs.secrets, &mut input_refs);
        references(&job.inputs.resource, &mut input_refs);

        // The definition's own secrets and its cloud account are the
        // definition's to give, so only to deployments its criteria match.
        if check_criteria && (!definition_refs.is_empty() || job.driver_account.is_some()) {
            self.check_criteria(job).await?;
        }
        let definition = job.definition_id.as_str();
        let mut read = BTreeMap::new();
        for r in &definition_refs {
            let value = self
                .authorized_read(&job.context, &[SecretOwner::Definition(definition)], r, log)
                .await?;
            log.secret([value.expose()]);
            read.insert(r.clone(), value);
        }
        for r in &input_refs {
            if read.contains_key(r) {
                continue;
            }
            let owners: Vec<SecretOwner<'_>> = sources
                .iter()
                .filter(|(s, _)| s == r)
                .map(|(_, source)| match source {
                    SecretSource::Values => SecretOwner::Values,
                    SecretSource::Output { guresid } => SecretOwner::Resource(guresid.as_str()),
                })
                .collect();
            if owners.is_empty() {
                return Err(ExecFailure::Permanent(format!(
                    "secret `{}` in store `{}` has no recorded source, so its use cannot be \
                     authorized",
                    r.reference, r.store
                )));
            }
            let value = match fresh.get(r) {
                Some(value) => {
                    self.authorize(&job.context, &owners, r).await?;
                    value.clone()
                }
                None => self.authorized_read(&job.context, &owners, r, log).await?,
            };
            log.secret([value.expose()]);
            read.insert(r.clone(), value);
        }
        Ok(read)
    }

    /// Refuses a job whose definition no longer matches its resource: a
    /// definition's own secrets are read only for deployments its criteria
    /// match.
    async fn check_criteria(&self, job: &ProvisionJob) -> Result<(), ExecFailure> {
        self.definition_matches(&job.context, &job.definition_id, &job.descriptor)
            .await
    }

    /// Succeeds when definition `definition_id` still matches `descriptor` in
    /// `c`'s application and environment.
    async fn definition_matches(
        &self,
        c: &JobContext,
        definition_id: &DefinitionId,
        descriptor: &Descriptor,
    ) -> Result<(), ExecFailure> {
        let record = self
            .store
            .definition(c.org.as_str(), definition_id.as_str())
            .await
            .map_err(|e| store_failure(e, "the resource definition could not be read"))?
            .ok_or_else(|| {
                ExecFailure::Permanent(format!(
                    "definition `{definition_id}` no longer exists, so its secrets are not read"
                ))
            })?;
        let ctx = ResourceContext {
            org: c.org.clone(),
            app: c.app.clone(),
            env: c.env.clone(),
            env_type: c.env_type.clone(),
            res: descriptor.clone(),
        };
        if definition_weight(&record.definition, &ctx).is_none() {
            return Err(ExecFailure::Permanent(format!(
                "definition `{definition_id}` no longer matches `{descriptor}` in `{}/{}`, so \
                 its secrets are not read",
                c.app, c.env
            )));
        }
        Ok(())
    }

    /// Succeeds when any of `owners` may use `r` in the job's application and
    /// environment.
    async fn authorize(
        &self,
        c: &JobContext,
        owners: &[SecretOwner<'_>],
        r: &SecretRef,
    ) -> Result<(), ExecFailure> {
        let mut refused = None;
        for owner in owners {
            match self
                .store
                .authorize_secret_use(c.org.as_str(), c.app.as_str(), c.env.as_str(), *owner, r)
                .await
            {
                Ok(()) => return Ok(()),
                Err(StoreError::Forbidden(e)) => refused = Some(e),
                Err(e) => return Err(store_failure(e, "secret use could not be authorized")),
            }
        }
        Err(ExecFailure::Permanent(refused.unwrap_or_else(|| {
            format!("secret `{}` may not be used here", r.reference)
        })))
    }

    /// Authorizes `r` for one of `owners`, reads it, and authorizes it again:
    /// what made it usable, such as openporch's record of creating it in an
    /// external store, may be gone by the time it was read, for example when
    /// the store was repointed in between. The value is dropped then.
    async fn authorized_read(
        &self,
        c: &JobContext,
        owners: &[SecretOwner<'_>],
        r: &SecretRef,
        log: &mut RedactingLog,
    ) -> Result<SecretValue, ExecFailure> {
        self.authorize(c, owners, r).await?;
        let value = self.read(c, r, log).await?;
        self.authorize(c, owners, r).await?;
        Ok(value)
    }

    /// Reads `r` from its store: the built-in store directly, an AWS store with
    /// fresh credentials of the store's cloud account. The account's own secrets
    /// are authorized for the job like any other.
    async fn read(
        &self,
        c: &JobContext,
        r: &SecretRef,
        log: &mut RedactingLog,
    ) -> Result<SecretValue, ExecFailure> {
        if r.store != self.secrets.id() {
            return self.read_external(c, r, log).await;
        }
        self.secrets.read(r).await.map_err(|e| match e {
            // The store could not be reached: name what was being read.
            SecretError::Store(e) => ExecFailure::Retryable {
                error: format!(
                    "secret `{}` in store `{}` could not be read: {e}",
                    r.reference, r.store
                ),
                retry_after: None,
            },
            other => secret_failure(other),
        })
    }

    async fn read_external(
        &self,
        c: &JobContext,
        r: &SecretRef,
        log: &mut RedactingLog,
    ) -> Result<SecretValue, ExecFailure> {
        let store = self
            .store
            .secret_store(c.org.as_str(), &r.store)
            .await
            .map_err(|e| {
                store_failure(e, &format!("secret store `{}` could not be read", r.store))
            })?
            .ok_or_else(|| {
                ExecFailure::Permanent(format!("secret store `{}` does not exist", r.store))
            })?;
        let secret = external_secret(&store, r).map_err(ExecFailure::Permanent)?;
        let account = store
            .config
            .get("cloud_account")
            .and_then(Value::as_str)
            .and_then(|a| AccountId::new(a).ok())
            .ok_or_else(|| {
                ExecFailure::Permanent(format!(
                    "secret store `{}` names no valid `cloud_account`",
                    r.store
                ))
            })?;
        let credentials = self
            .account_credentials(c, &account, SECRET_READ_WINDOW, log)
            .await
            .map_err(|f| {
                prefixed(
                    f,
                    &format!(
                        "secret store `{}` could not use cloud account `{account}`",
                        r.store
                    ),
                )
            })?;
        self.check_still_created(c, r, &credentials, &secret)
            .await?;
        let read = self.cloud.read_secret(&credentials, &secret).await;
        match read {
            Ok(Some(value)) => Ok(value),
            Ok(None) => Err(ExecFailure::Permanent(
                SecretError::NotFound {
                    store: r.store.clone(),
                    reference: r.reference.clone(),
                    version: r.version.clone(),
                }
                .to_string(),
            )),
            Err(e) => Err(prefixed(
                cloud_failure(e),
                &format!(
                    "secret `{}` in store `{}` could not be read",
                    r.reference, r.store
                ),
            )),
        }
    }

    /// A secret openporch created in an external store is its owner's own
    /// only while it still carries its create ID: one someone replaced is not,
    /// so its record is forgotten and the read refused, and a retry needs a
    /// grant like any other.
    async fn check_still_created(
        &self,
        c: &JobContext,
        r: &SecretRef,
        credentials: &AwsCredentials,
        secret: &AwsSecret,
    ) -> Result<(), ExecFailure> {
        let org = c.org.as_str();
        let record = self
            .store
            .external_secret(org, &r.store, &r.reference)
            .await
            .map_err(|e| store_failure(e, "the record of external secrets could not be read"))?;
        let Some(record) = record.filter(|r| r.confirmed) else {
            return Ok(());
        };
        let tag = self
            .cloud
            .secret_tag(credentials, secret, CREATE_ID_TAG)
            .await
            .map_err(cloud_failure)?;
        if tag.as_deref() == Some(record.create_id.as_str()) {
            return Ok(());
        }
        self.store
            .forget_external_secret(org, &r.store, &r.reference, &record.create_id)
            .await
            .map_err(|e| store_failure(e, "the record of external secrets could not be changed"))?;
        Err(ExecFailure::Retryable {
            error: format!(
                "{secret} was replaced outside openporch, so it is no longer treated as \
                 openporch's; using it now needs a grant"
            ),
            retry_after: None,
        })
    }

    /// The primary store, where secret outputs are written: the built-in
    /// store, or an AWS store opened with fresh credentials of its account.
    async fn primary_store(
        &self,
        c: &JobContext,
        log: &mut RedactingLog,
    ) -> Result<Arc<dyn SecretStore>, ExecFailure> {
        let stores = self
            .store
            .secret_stores(c.org.as_str())
            .await
            .map_err(|e| store_failure(e, "the secret stores could not be read"))?;
        let Some(primary) = stores
            .into_iter()
            .find(|s| s.primary && s.id != self.secrets.id())
        else {
            return Ok(self.secrets.clone());
        };
        let id = primary.id.clone();
        let account = ExternalStore::account_of(&primary)
            .and_then(|a| AccountId::new(a).ok())
            .ok_or_else(|| {
                ExecFailure::Permanent(format!(
                    "primary secret store `{id}` names no valid `cloud_account`"
                ))
            })?;
        let credentials = self
            .account_credentials(c, &account, SECRET_READ_WINDOW, log)
            .await
            .map_err(|f| {
                prefixed(
                    f,
                    &format!("primary secret store `{id}` could not use cloud account `{account}`"),
                )
            })?;
        let opened = ExternalStore::open(
            self.cloud.clone(),
            credentials,
            primary,
            c.org.as_str(),
            self.store.clone(),
        )
        .await
        .map_err(|e| {
            prefixed(
                cloud_failure(e),
                &format!("primary secret store `{id}` could not use cloud account `{account}`"),
            )
        })?;
        Ok(Arc::new(opened))
    }

    /// Fresh credentials for the job's cloud account and what they resolve to,
    /// refusing an account that now resolves to another target than the one
    /// the resource was provisioned in.
    async fn credentials(
        &self,
        job: &ProvisionJob,
        window: Duration,
        log: &mut RedactingLog,
    ) -> Result<Option<(SecretMap, String)>, ExecFailure> {
        let Some(id) = &job.driver_account else {
            return Ok(None);
        };
        let credentials = self
            .account_credentials(&job.context, id, window, log)
            .await?;
        let identity = self
            .cloud
            .identity(&credentials)
            .await
            .map_err(cloud_failure)?;
        // A job that only observes a source records nothing.
        if job.target.is_none() && job.existing && !job.operation_id.is_empty() {
            log.warn(&format!(
                "`{}` has no recorded AWS account; it is now recorded as {}",
                job.descriptor, identity.account
            ));
        }
        if let Some(previous) = &job.target
            && *previous != identity.account
        {
            return Err(ExecFailure::Permanent(format!(
                "cloud account `{id}` now resolves to AWS account {}, but `{}` was provisioned \
                 in {previous}; moving a resource is an explicit migration",
                identity.account, job.descriptor
            )));
        }
        let map = credentials
            .driver_inputs()
            .into_iter()
            .map(|(k, v)| (k.to_owned(), Value::String(v.expose().to_owned())))
            .collect();
        Ok(Some((SecretMap::new(map), identity.account)))
    }

    /// Credentials for cloud account `id`, used in `c`'s scope, valid for
    /// `window`. Their secrets are registered with `log`.
    async fn account_credentials(
        &self,
        c: &JobContext,
        id: &AccountId,
        window: Duration,
        log: &mut RedactingLog,
    ) -> Result<AwsCredentials, ExecFailure> {
        let read_at = self.cloud.generation();
        let account = self
            .store
            .account(c.org.as_str(), id.as_str())
            .await
            .map_err(|e| store_failure(e, "the cloud account could not be read"))?
            .ok_or_else(|| ExecFailure::Permanent(format!("cloud account `{id}` does not exist")))?
            .account;
        for r in account.secret_refs.values() {
            self.authorize(c, &[SecretOwner::Account(id.as_str())], r)
                .await?;
        }
        let credentials = self
            .cloud
            .resolve(&account, read_at, self.secrets.as_ref(), window)
            .await
            .map_err(cloud_failure)?;
        log.secret(
            [
                Some(&credentials.secret_access_key),
                credentials.session_token.as_ref(),
            ]
            .into_iter()
            .flatten()
            .map(SecretValue::expose)
            .filter(|s| !s.is_empty()),
        );
        Ok(credentials)
    }

    /// The cookie the job carries, decrypted.
    fn open_cookie(&self, job: &ProvisionJob) -> Result<Option<Cookie>, ExecFailure> {
        let Some(sealed) = &job.cookie else {
            return Ok(None);
        };
        let opened = self
            .keyring
            .open(cookie_aad(job).as_bytes(), sealed)
            .map_err(secret_failure)?
            .ok_or_else(|| {
                ExecFailure::Permanent(format!(
                    "the driver state of `{}` could not be decrypted",
                    job.descriptor
                ))
            })?;
        serde_json::from_slice(&opened).map(Some).map_err(|_| {
            ExecFailure::Permanent(format!(
                "the driver state of `{}` is unreadable",
                job.descriptor
            ))
        })
    }

    fn seal_cookie(&self, job: &ProvisionJob, cookie: &Cookie) -> Result<Sealed, ExecFailure> {
        let plain = serde_json::to_vec(cookie).map_err(|e| {
            ExecFailure::uncertain(format!("the driver state could not be encoded: {e}"))
        })?;
        Ok(self.keyring.seal(cookie_aad(job).as_bytes(), &plain))
    }

    /// Checks the permits for a destructive or unknown-impact action.
    async fn permit(
        &self,
        job: &ProvisionJob,
        action: DestructiveAction,
        plan: Option<(&str, &[(Action, String)])>,
    ) -> Result<(), ExecFailure> {
        let planned: Vec<(String, String)> = plan
            .into_iter()
            .flat_map(|(_, actions)| actions)
            .map(|(a, address)| (action_name(a).to_owned(), address.clone()))
            .collect();
        let c = &job.context;
        let descriptor = job.descriptor.to_string();
        let check = self.checks.check(PermitRequest {
            org: c.org.as_str(),
            app: c.app.as_str(),
            env: c.env.as_str(),
            descriptor: &descriptor,
            guresid: Some(job.guresid.as_str()),
            deployment: Some(&c.deployment_id),
            action,
            permits: &c.permits,
            plan: plan.map(|(fingerprint, _)| fingerprint),
            planned: &planned,
        });
        match tokio::time::timeout_at(job.deadline, check).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(ExecFailure::Permanent(format!("approval_required: {e}"))),
            Err(_) => Err(ExecFailure::Permanent(
                "the deployment ran out of time before its permits were checked".into(),
            )),
        }
    }

    /// The driver's preview of the call, or [`Plan::Unknown`] when it cannot
    /// preview.
    async fn plan(
        &self,
        driver: &dyn Driver,
        req: &DriverRequest,
        timeout: Duration,
        delete: bool,
    ) -> Result<Plan, ExecFailure> {
        if !driver.info().capabilities.preview {
            return Ok(Plan::Unknown);
        }
        let call = if delete {
            driver.plan_delete(req)
        } else {
            driver.plan(req)
        };
        // Planning changes nothing, so any failure can be retried.
        with_timeout(timeout, call).await.map_err(|e| match e {
            DriverError::Invalid { .. } | DriverError::Unsupported(_) => driver_failure(e),
            other => ExecFailure::Retryable {
                error: format!("planning failed: {other}"),
                retry_after: None,
            },
        })
    }

    async fn run_provision(
        &self,
        job: &ProvisionJob,
        log: &mut RedactingLog,
    ) -> Result<ProvisionResult, ExecFailure> {
        let Call {
            driver,
            mut req,
            timeout,
            target,
        } = {
            let fresh = self
                .fresh_secrets(job, &job.inputs.sources, true, log)
                .await;
            let driver = self.driver(job, log).await?;
            self.request_with(driver, job, &job.inputs.sources, true, &fresh, log)
                .await?
        };
        let plan = self.plan(driver.as_ref(), &req, timeout, false).await?;
        let changes = !matches!(plan, Plan::NoEffects);
        match plan {
            Plan::NoEffects => log.info("the driver plans no changes"),
            Plan::Actions {
                actions,
                fingerprint,
            } => {
                log.info(&format!(
                    "the driver plans {} ({fingerprint})",
                    describe(&actions)
                ));
                let destructive = if actions.iter().any(|(a, _)| *a == Action::Replace) {
                    Some(DestructiveAction::Replace)
                } else if actions.iter().any(|(a, _)| *a == Action::Delete) {
                    Some(DestructiveAction::Delete)
                } else {
                    None
                };
                if let Some(action) = destructive {
                    self.permit(job, action, Some((&fingerprint, &actions)))
                        .await?;
                    req.permit = Some(fingerprint);
                }
            }
            Plan::Unknown if job.existing => {
                log.info("the driver cannot preview this change, so its impact is unknown");
                self.permit(job, DestructiveAction::Unknown, None).await?;
            }
            Plan::Unknown => {}
        }
        // A primary store that cannot be opened fails the job before the
        // driver changes anything, rather than after.
        self.primary_store(&job.context, log).await?;
        let timeout = timeout.min(job.deadline.saturating_duration_since(Instant::now()));
        let target = match self.refresh(job, &mut req, timeout, log).await? {
            Some(refreshed) => Some(refreshed),
            None => target,
        };
        let settled = converge(driver.as_ref(), &req, timeout).await;
        let newer = self.newer_cookie(job, &req, settled.cookie.as_ref());
        let outputs = settled
            .result
            .map_err(|e| with_cookie(mutation_failure(e, newer.is_some()), newer.clone()))?;
        // A driver that may have made a change, or returned a new cookie and
        // so accepted one, leaves a result that cannot be kept, such as
        // outputs its type does not allow, for recovery to observe rather than
        // as if nothing changed.
        let changed = changes || newer.is_some();
        self.provisioned(job, outputs, settled.cookie.as_ref(), target, log)
            .await
            .map_err(|f| match f {
                ExecFailure::Permanent(error) | ExecFailure::Retryable { error, .. } if changed => {
                    ExecFailure::uncertain(format!("the driver made the change, but {error}"))
                }
                f => f,
            })
            .map_err(|f| with_cookie(f, newer))
    }

    /// The cookie a mutation left, sealed as [`Self::provisioned`] seals it,
    /// when it differs from the one the call was given: the driver accepted
    /// the mutation, and recovering an uncertain outcome observes with it.
    fn newer_cookie(
        &self,
        job: &ProvisionJob,
        req: &DriverRequest,
        cookie: Option<&Cookie>,
    ) -> Option<Sealed> {
        let cookie = cookie.filter(|c| Some(*c) != req.cookie.as_ref())?;
        // Encoding a cookie cannot fail; were it to, the stored cookie stays.
        self.seal_cookie(job, cookie).ok()
    }

    /// [`Executor::runtime`], with errors not yet redacted.
    async fn read_runtime(
        &self,
        job: ProvisionJob,
        log: &mut RedactingLog,
    ) -> Result<Value, ExecFailure> {
        let sources = if job.inputs.sources.is_empty() {
            inferred_sources(&job)
        } else {
            job.inputs.sources.clone()
        };
        let fresh = self.fresh_secrets(&job, &sources, true, log).await;
        let driver = self.driver(&job, log).await?;
        let Call {
            driver,
            req,
            timeout,
            ..
        } = self
            .request_with(driver, &job, &sources, true, &fresh, log)
            .await?;
        let status = with_timeout(timeout, driver.status(&req))
            .await
            .map_err(|e| log.failure(driver_failure(e)))?;
        Ok(redacted(status, log))
    }

    /// The secret outputs that `job`'s inputs use and that the resources in
    /// `job.observe` whose driver returns short-lived secrets have now, read
    /// anew without changing or storing anything. A resource that cannot be
    /// observed leaves its stored outputs in use, as do the others.
    async fn fresh_secrets(
        &self,
        job: &ProvisionJob,
        sources: &[(SecretRef, SecretSource)],
        check_criteria: bool,
        log: &mut RedactingLog,
    ) -> BTreeMap<SecretRef, SecretValue> {
        let mut outputs: BTreeMap<(String, String), SecretValue> = BTreeMap::new();
        for source in &job.observe {
            let short_lived = self
                .drivers
                .get(&source.driver_type)
                .is_some_and(|d| d.short_lived_secrets());
            if !short_lived {
                continue;
            }
            // Observing is a short read; a source that hangs, including
            // while its credentials are read, must not use up the time of
            // the call that waits for it.
            let observed = tokio::time::timeout(
                SOURCE_OBSERVE_TIMEOUT,
                self.current_secrets(source, check_criteria, log),
            )
            .await
            .unwrap_or_else(|_| {
                Err(ExecFailure::Retryable {
                    error: "observing it took longer than a minute".into(),
                    retry_after: None,
                })
            });
            match observed {
                Ok(secrets) => {
                    for (key, value) in secrets {
                        outputs.insert((source.guresid.to_string(), key), value);
                    }
                }
                Err(e) => log.warn(&format!(
                    "`{}` could not be observed, so its stored secret outputs are used: {}",
                    source.descriptor,
                    e.message()
                )),
            }
        }
        let mut fresh = BTreeMap::new();
        for (r, source) in sources {
            if let SecretSource::Output { guresid } = source
                && let Some((_, key)) = r.reference.rsplit_once("/outputs/")
                && let Some(value) = outputs.get(&(guresid.to_string(), key.to_owned()))
            {
                fresh.insert(r.clone(), value.clone());
            }
        }
        fresh
    }

    /// The secret outputs `job`'s resource has now, observed without
    /// changing or storing anything, by output name.
    async fn current_secrets(
        &self,
        job: &ProvisionJob,
        check_criteria: bool,
        log: &mut RedactingLog,
    ) -> Result<BTreeMap<String, SecretValue>, ExecFailure> {
        let sources = if job.inputs.sources.is_empty() {
            inferred_sources(job)
        } else {
            job.inputs.sources.clone()
        };
        let driver = self.driver(job, log).await?;
        let Call {
            driver,
            req,
            timeout,
            ..
        } = self
            .request_with(driver, job, &sources, check_criteria, &BTreeMap::new(), log)
            .await?;
        let observation = with_timeout(timeout.min(SOURCE_OBSERVE_TIMEOUT), driver.get(&req))
            .await
            .map_err(|e| log.failure(driver_failure(e)))?;
        let Observation::Ready { outputs, .. } = observation else {
            return Err(ExecFailure::Retryable {
                error: "the resource is not ready".into(),
                retry_after: None,
            });
        };
        let secrets = outputs.secrets.expose();
        let mut texts = Vec::new();
        for value in secrets.values() {
            secret_texts(value, &mut texts);
        }
        log.secret(texts);
        Ok(secrets
            .iter()
            .map(|(k, v)| (k.clone(), SecretValue::new(secret_text(v))))
            .collect())
    }

    /// What a resource that provisioned returns: its outputs, with secret
    /// outputs written to the secret store and the cookie sealed.
    async fn provisioned(
        &self,
        job: &ProvisionJob,
        outputs: DriverOutputs,
        cookie: Option<&Cookie>,
        target: Option<String>,
        log: &mut RedactingLog,
    ) -> Result<ProvisionResult, ExecFailure> {
        let mut result = ProvisionResult {
            outputs: outputs.values,
            target,
            backend: outputs.footprint.backend,
            external_ids: outputs.footprint.external_ids,
            pin: outputs.footprint.pin,
            ..ProvisionResult::default()
        };
        let secrets = outputs.secrets.expose();
        // Outputs that do not match the type would reach the resources that use
        // them, so the resource fails, naming the output. Messages name outputs
        // and types, never values.
        if let Some(ty) = &job.output_schema {
            let names = secrets.keys().cloned().collect();
            ty.validate_outputs(&result.outputs, &names)
                .and_then(|()| {
                    secrets
                        .iter()
                        .try_for_each(|(name, value)| ty.validate_secret_output(name, value))
                })
                .map_err(|e| {
                    ExecFailure::Permanent(format!("the driver's outputs are invalid: {e}"))
                })?;
        }
        let mut texts = Vec::new();
        for value in secrets.values() {
            secret_texts(value, &mut texts);
        }
        log.secret(texts);
        // Manifests are recorded and applied like plain outputs, so they may
        // carry no secret value: checked only now that every secret the
        // call saw is known.
        result.manifests = check_manifests(outputs.manifests, &job.guresid, log).map_err(|e| {
            ExecFailure::Permanent(format!("the driver's manifests are invalid: {e}"))
        })?;
        let primary = if secrets.is_empty() {
            None
        } else {
            Some(self.primary_store(&job.context, log).await?)
        };
        for (key, value) in secrets {
            let name = format!("resources/{}/outputs/{key}", job.guresid);
            let Some(primary) = &primary else { break };
            let reference = primary
                .write(&name, &SecretValue::new(secret_text(value)))
                .await
                .map_err(|e| {
                    ExecFailure::uncertain(format!(
                        "the resource provisioned, but its secret output `{key}` could not be \
                         stored: {e}"
                    ))
                })?;
            result.secret_outputs.insert(key.clone(), reference);
        }
        if let Some(cookie) = cookie {
            result.cookie = Some(self.seal_cookie(job, cookie)?);
        }
        Ok(result)
    }

    async fn run_observe(
        &self,
        job: &ProvisionJob,
        deleting: bool,
        log: &mut RedactingLog,
    ) -> Observing {
        // A driver that cannot observe is reported before its token is read,
        // so a secret store outage cannot hide that an operator must decide.
        let found = match self.find_driver(job).await {
            Ok(found) => found,
            Err(e) => return Err(e).into(),
        };
        if !found.info().capabilities.observe {
            return Observed::Unknown(format!(
                "driver `{}` cannot observe resources",
                job.driver_type
            ))
            .into();
        }
        let driver = match self.open_driver(job, found, log).await {
            Ok(driver) => driver,
            Err(e) => return Err(e).into(),
        };
        let sources = if job.inputs.sources.is_empty() {
            inferred_sources(job)
        } else {
            job.inputs.sources.clone()
        };
        // The operation being recovered was started with this definition, so
        // its secrets are read whether or not it still matches, as for a
        // deletion.
        let fresh = self.fresh_secrets(job, &sources, false, log).await;
        let Call {
            driver,
            req,
            timeout,
            target,
        } = match self
            .request_with(driver, job, &sources, false, &fresh, log)
            .await
        {
            Ok(call) => call,
            Err(e) => return Err(e).into(),
        };
        let observation = match with_timeout(timeout, driver.get(&req)).await {
            Ok(observation) => observation,
            // A cookie that came with the failure is kept all the same.
            Err(e) => {
                let (e, cookie) = e.split();
                return Observing {
                    result: Err(ExecFailure::Retryable {
                        error: format!("the resource could not be observed: {e}"),
                        retry_after: None,
                    }),
                    cookie: self.observed_cookie(job, &req, driver.as_ref(), cookie),
                };
            }
        };
        let repeatable = driver.info().capabilities.recover;
        // Whatever the driver reports, a cookie it returned is kept.
        let (observed, cookie) = match observation {
            Observation::Absent { cookie } => (Observed::Absent { repeatable }, cookie),
            Observation::InProgress { cookie, .. } => (Observed::InProgress, cookie),
            Observation::Failed { error } => {
                let (error, cookie) = error.split();
                (
                    Observed::Failed {
                        error: error.to_string(),
                        repeatable,
                    },
                    cookie,
                )
            }
            Observation::Unknown { reason, cookie } => (Observed::Unknown(reason), cookie),
            // Only a creation's result is kept: for a resource that existed
            // before, nothing is stored.
            Observation::Ready { cookie, .. } if deleting || job.existing => (
                Observed::Ready {
                    result: Box::default(),
                    repeatable,
                },
                cookie,
            ),
            Observation::Ready { outputs, cookie } => {
                // A creation found finished with a cookie its driver cannot read
                // could not be changed again, so its outcome stays unknown, as
                // after provisioning.
                if let Some(c) = &cookie
                    && let Err(e) = check_cookie(driver.info(), c)
                {
                    return Err(ExecFailure::uncertain(e)).into();
                }
                // A driver that returns no cookie leaves the last one in place.
                // The result carries it sealed, as after provisioning; when the
                // result cannot be kept, the cookie is kept on its own.
                let kept = cookie.clone().or(req.cookie.clone());
                let result = self
                    .provisioned(job, outputs, kept.as_ref(), target, log)
                    .await
                    .map(|result| Observed::Ready {
                        result: Box::new(result),
                        repeatable,
                    });
                let cookie = match result {
                    Ok(_) => None,
                    Err(_) => self.observed_cookie(job, &req, driver.as_ref(), cookie),
                };
                return Observing { result, cookie };
            }
        };
        Observing {
            result: Ok(observed),
            cookie: self.observed_cookie(job, &req, driver.as_ref(), cookie),
        }
    }

    /// The cookie an observation returned, sealed, when it is newer than the
    /// one the observation was given and the driver can read it: a cookie
    /// too large, or in a version the driver does not declare, leaves the
    /// stored one in place.
    fn observed_cookie(
        &self,
        job: &ProvisionJob,
        req: &DriverRequest,
        driver: &dyn Driver,
        cookie: Option<Cookie>,
    ) -> Option<Sealed> {
        let cookie = cookie.filter(|c| check_cookie(driver.info(), c).is_ok())?;
        self.newer_cookie(job, req, Some(&cookie))
    }

    async fn run_deprovision(
        &self,
        job: &DeprovisionJob,
        log: &mut RedactingLog,
    ) -> Result<(), ExecFailure> {
        let job = &job.job;
        // Inputs recorded before sources were tracked: a resource's own output
        // prefix names the resource, anything else came from shared values.
        let sources = if job.inputs.sources.is_empty() {
            inferred_sources(job)
        } else {
            job.inputs.sources.clone()
        };
        // A deletion uses the definition as it was, whether or not it still
        // matches: the permit, checked by the planner, authorizes it.
        let fresh = self.fresh_secrets(job, &sources, false, log).await;
        let driver = self.driver(job, log).await?;
        let Call {
            driver,
            mut req,
            timeout,
            ..
        } = self
            .request_with(driver, job, &sources, false, &fresh, log)
            .await?;
        match self.plan(driver.as_ref(), &req, timeout, true).await? {
            Plan::Actions {
                fingerprint,
                actions,
            } => {
                self.permit(
                    job,
                    DestructiveAction::Delete,
                    Some((&fingerprint, &actions)),
                )
                .await?;
                req.permit = Some(fingerprint);
            }
            Plan::NoEffects | Plan::Unknown => {}
        }
        let timeout = timeout.min(job.deadline.saturating_duration_since(Instant::now()));
        self.refresh(job, &mut req, timeout, log).await?;
        let settled = remove(driver.as_ref(), &req, timeout).await;
        let newer = self.newer_cookie(job, &req, settled.cookie.as_ref());
        settled
            .result
            .map_err(|e| with_cookie(mutation_failure(e, newer.is_some()), newer))
    }

    /// Replaces the request's credentials, obtained for the plan, with ones
    /// that last for the whole mutation, checking their target again.
    async fn refresh(
        &self,
        job: &ProvisionJob,
        req: &mut DriverRequest,
        window: Duration,
        log: &mut RedactingLog,
    ) -> Result<Option<String>, ExecFailure> {
        let Some((credentials, target)) = self.credentials(job, window, log).await? else {
            return Ok(None);
        };
        req.credentials = Some(credentials);
        Ok(Some(target))
    }
}

impl<S> Executor for LocalExecutor<S>
where
    S: SecretUseStore + AccountStore + CatalogStore + 'static,
{
    async fn provision(&self, job: ProvisionJob) -> Result<ProvisionResult, ExecFailure> {
        let mut log = job.log.redacting();
        // The planner logs the failure it records.
        self.run_provision(&job, &mut log)
            .await
            .map_err(|f| log.failure(f))
    }

    async fn check_artifacts(&self, check: ArtifactCheck) -> Result<(), ExecFailure> {
        // Only an artifact pinned to a version, or an image pinned to a
        // digest, names something that can be gone; acceptance pins S3
        // objects to versions and ECR tags to digests.
        let versions: Vec<S3Version> = check
            .artifacts
            .iter()
            .filter_map(|a| S3Version::parse(a))
            .collect();
        let images: Vec<EcrDigest> = check
            .artifacts
            .iter()
            .filter_map(|a| EcrDigest::parse(a))
            .collect();
        if versions.is_empty() && images.is_empty() {
            return Ok(());
        }
        let mut log = JobLog::discard().redacting();
        self.definition_matches(&check.context, &check.definition_id, &check.descriptor)
            .await?;
        let credentials = self
            .account_credentials(&check.context, &check.account, CHECK_WINDOW, &mut log)
            .await
            .map_err(|f| log.failure(f))?;
        for version in &versions {
            match self.cloud.object_exists(Some(&credentials), version).await {
                Ok(true) => {}
                Ok(false) => {
                    return Err(ExecFailure::Permanent(format!(
                        "artifact `{version}` of `{}` no longer exists; nothing changed",
                        check.descriptor
                    )));
                }
                Err(e) => return Err(log.failure(cloud_failure(e))),
            }
        }
        for image in &images {
            match self.cloud.image_exists(&credentials, image).await {
                Ok(true) => {}
                Ok(false) => {
                    return Err(ExecFailure::Permanent(format!(
                        "image `{image}` of `{}` no longer exists; nothing changed",
                        check.descriptor
                    )));
                }
                Err(e) => return Err(log.failure(cloud_failure(e))),
            }
        }
        Ok(())
    }

    async fn runtime(&self, job: ProvisionJob) -> Result<Value, ExecFailure> {
        let mut log = job.log.redacting();
        let read = self.read_runtime(job, &mut log).await;
        read.map_err(|f| log.failure(f))
    }

    async fn check_pin(&self, job: ProvisionJob) -> Result<(), ExecFailure> {
        let mut log = job.log.redacting();
        let checked = async {
            // Reading the source's credentials needs the definition to still
            // match, as provisioning does.
            let Call {
                driver,
                req,
                timeout,
                ..
            } = self
                .request(&job, &job.inputs.sources, true, &mut log)
                .await?;
            // A check changes nothing, so running out of time is not uncertain.
            with_timeout(timeout, driver.check_pin(&req))
                .await
                .map_err(|e| match e {
                    DriverError::Timeout(_) => ExecFailure::Retryable {
                        error: format!("checking the pinned version failed: {e}"),
                        retry_after: None,
                    },
                    e => driver_failure(e),
                })
        }
        .await;
        checked.map_err(|f| log.failure(f))
    }

    async fn check_retained(&self, job: DeprovisionJob) -> Result<(), ExecFailure> {
        let job = &job.job;
        let mut log = job.log.redacting();
        let checked = async {
            // As for the deletion: the definition as it was, whether or not
            // it still matches.
            let sources = if job.inputs.sources.is_empty() {
                inferred_sources(job)
            } else {
                job.inputs.sources.clone()
            };
            let Call {
                driver,
                req,
                timeout,
                ..
            } = self.request(job, &sources, false, &mut log).await?;
            // A check changes nothing, so running out of time is not uncertain.
            with_timeout(timeout, driver.check_retained(&req))
                .await
                .map_err(|e| match e {
                    DriverError::Timeout(_) => ExecFailure::Retryable {
                        error: format!("checking the retained version failed: {e}"),
                        retry_after: None,
                    },
                    e => driver_failure(e),
                })
        }
        .await;
        checked.map_err(|f| log.failure(f))
    }

    async fn pin_artifact(&self, pin: ArtifactPin) -> Result<String, ExecFailure> {
        let object = S3Object::parse(&pin.artifact).ok_or_else(|| {
            ExecFailure::Permanent(format!(
                "artifact `{}` of `{}` is not an S3 object (`s3://<bucket>/<key>`)",
                pin.artifact, pin.descriptor
            ))
        })?;
        let mut log = JobLog::discard().redacting();
        self.definition_matches(&pin.context, &pin.definition_id, &pin.descriptor)
            .await?;
        let credentials = self
            .account_credentials(&pin.context, &pin.account, CHECK_WINDOW, &mut log)
            .await
            .map_err(|f| log.failure(f))?;
        match self.cloud.latest_version(Some(&credentials), &object).await {
            Ok(Latest::Version(v)) => Ok(object.at(v).to_string()),
            Ok(Latest::Unversioned) => Err(ExecFailure::Permanent(format!(
                "artifact `{object}` of `{}` needs an immutable identity, but its bucket does \
                 not keep versions: enable versioning on the bucket, or name an object version \
                 with `?versionId=`",
                pin.descriptor
            ))),
            Ok(Latest::Missing) => Err(ExecFailure::Permanent(format!(
                "artifact `{object}` of `{}` does not exist",
                pin.descriptor
            ))),
            Err(e) => Err(log.failure(cloud_failure(e))),
        }
    }

    async fn pin_image(&self, pin: ImagePin) -> Result<String, ExecFailure> {
        let image = EcrImage::parse(&pin.image).ok_or_else(|| {
            ExecFailure::Permanent(format!(
                "image `{}` of `{}` is not an ECR image named by tag",
                pin.image, pin.descriptor
            ))
        })?;
        let mut log = JobLog::discard().redacting();
        self.definition_matches(&pin.context, &pin.definition_id, &pin.descriptor)
            .await?;
        let credentials = self
            .account_credentials(&pin.context, &pin.account, CHECK_WINDOW, &mut log)
            .await
            .map_err(|f| log.failure(f))?;
        match self.cloud.image_digest(&credentials, &image).await {
            Ok(Some(digest)) if pinned_image(&image.at(&digest)) => Ok(image.at(&digest)),
            Ok(Some(digest)) => Err(ExecFailure::Permanent(format!(
                "image `{image}` of `{}` has digest `{digest}`, which is not a sha256 digest",
                pin.descriptor
            ))),
            Ok(None) => Err(ExecFailure::Permanent(format!(
                "image `{image}` of `{}` does not exist, or cloud account `{}` cannot see it",
                pin.descriptor, pin.account
            ))),
            Err(e) => Err(log.failure(cloud_failure(e))),
        }
    }

    async fn pin_registry_image(
        &self,
        descriptor: Descriptor,
        image: String,
    ) -> Result<String, ExecFailure> {
        let Some(registry) = &self.registry else {
            return Ok(image);
        };
        // What is not a reference to a tag is left to the driver, as before.
        let parsed = match OciImage::parse(&image) {
            Some(parsed) if matches!(parsed.reference, Reference::Tag(_)) => parsed,
            _ => return Ok(image),
        };
        match registry.lookup(&parsed).await {
            Ok(Lookup::Found(digest)) if pinned_image(&parsed.tagged_at(&digest)) => {
                Ok(parsed.tagged_at(&digest))
            }
            Ok(Lookup::Found(digest)) => Err(ExecFailure::Permanent(format!(
                "image `{image}` of `{descriptor}` has digest `{digest}`, which is not a sha256 \
                 digest"
            ))),
            Ok(Lookup::Missing) => Err(ExecFailure::Permanent(format!(
                "image `{image}` of `{descriptor}` does not exist in registry `{}`",
                parsed.host
            ))),
            Ok(Lookup::Private) => Err(ExecFailure::Permanent(format!(
                "image `{image}` of `{descriptor}` cannot be read without credentials, so its \
                 tag cannot be pinned; name it by digest as `<image>@sha256:<digest>`"
            ))),
            Ok(Lookup::Unlisted) => Err(ExecFailure::Permanent(format!(
                "image `{image}` of `{descriptor}` is in registry `{}` on a private address, so \
                 its tag cannot be pinned; list the registry in `images.private_registries`, or \
                 name the image by digest as `<image>@sha256:<digest>`",
                parsed.host
            ))),
            Ok(Lookup::Unresolved) => Err(ExecFailure::Retryable {
                error: format!(
                    "registry `{}` of image `{image}` does not resolve",
                    parsed.host
                ),
                retry_after: None,
            }),
            Err(e) => Err(cloud_failure(e)),
        }
    }

    async fn check_registry_images(
        &self,
        descriptor: Descriptor,
        images: Vec<String>,
    ) -> Result<(), ExecFailure> {
        let Some(registry) = &self.registry else {
            return Ok(());
        };
        for named in &images {
            let Some(image) = OciImage::parse(named) else {
                continue;
            };
            if !matches!(image.reference, Reference::Digest(_)) {
                continue;
            }
            match registry.lookup(&image).await {
                Ok(Lookup::Found(_)) => {}
                // One pinned here from a public tag must stay readable.
                Ok(Lookup::Private | Lookup::Unlisted) if pinned_from_tag(named) => {
                    return Err(ExecFailure::Permanent(format!(
                        "image `{named}` of `{descriptor}` was pinned from a public tag, but its \
                         registry no longer shows it without credentials; nothing changed"
                    )));
                }
                // One named by digest that needs credentials, or is in a
                // registry on a private address not listed, is not checked
                // here.
                Ok(Lookup::Private | Lookup::Unlisted) => {}
                Ok(Lookup::Unresolved) if pinned_from_tag(named) => {
                    return Err(ExecFailure::Retryable {
                        error: format!(
                            "registry `{}` of image `{named}` of `{descriptor}` does not resolve",
                            image.host
                        ),
                        retry_after: None,
                    });
                }
                // One named by digest in a registry the server cannot resolve
                // is left to its driver.
                Ok(Lookup::Unresolved) => {}
                Ok(Lookup::Missing) => {
                    return Err(ExecFailure::Permanent(format!(
                        "image `{named}` of `{descriptor}` no longer exists; nothing changed"
                    )));
                }
                Err(e) => return Err(cloud_failure(e)),
            }
        }
        Ok(())
    }

    async fn deprovision(&self, job: DeprovisionJob) -> Result<(), ExecFailure> {
        let mut log = job.job.log.redacting();
        // The planner logs the failure it records.
        self.run_deprovision(&job, &mut log)
            .await
            .map_err(|f| log.failure(f))
    }

    async fn observe(&self, job: ProvisionJob, deleting: bool) -> Observing {
        let mut log = job.log.redacting();
        let Observing { result, cookie } = self.run_observe(&job, deleting, &mut log).await;
        // What the driver said goes into records, so it is redacted too.
        let result = match result {
            Ok(Observed::Failed { error, repeatable }) => Ok(Observed::Failed {
                error: log.redact(&error),
                repeatable,
            }),
            Ok(Observed::Unknown(reason)) => Ok(Observed::Unknown(log.redact(&reason))),
            Ok(other) => Ok(other),
            Err(f) => Err(log.failure(f)),
        };
        Observing { result, cookie }
    }
}

fn cookie_aad(job: &ProvisionJob) -> String {
    format!("{COOKIE_AAD}:{}:{}", job.context.org, job.guresid)
}

/// An action's name, as previews and approval requests show it.
fn action_name(action: &Action) -> &'static str {
    match action {
        Action::Create => "create",
        Action::Update => "update",
        Action::Replace => "replace",
        Action::Delete => "delete",
    }
}

fn describe(actions: &[(Action, String)]) -> String {
    let count = |action: Action| actions.iter().filter(|(a, _)| *a == action).count();
    format!(
        "{} to create, {} to update, {} to replace and {} to delete",
        count(Action::Create),
        count(Action::Update),
        count(Action::Replace),
        count(Action::Delete)
    )
}

/// The sources of a job recorded before they were tracked.
pub(crate) fn inferred_sources(job: &ProvisionJob) -> Vec<(SecretRef, SecretSource)> {
    let mut refs = BTreeSet::new();
    references(&job.inputs.secrets, &mut refs);
    references(&job.inputs.resource, &mut refs);
    refs.into_iter()
        .map(|r| {
            let source = r
                .reference
                .strip_prefix("resources/")
                .and_then(|rest| rest.split_once('/'))
                .and_then(|(guresid, _)| guresid.parse().ok())
                .map_or(SecretSource::Values, |guresid| SecretSource::Output {
                    guresid,
                });
            (r, source)
        })
        .collect()
}

/// Every secret reference in `r`.
fn references(r: &Resolved, out: &mut BTreeSet<SecretRef>) {
    match r {
        Resolved::Value(_) => {}
        Resolved::Secret(e) => out.extend(e.references().cloned()),
        Resolved::Array(items) => items.iter().for_each(|i| references(i, out)),
        Resolved::Object(fields) => fields.iter().for_each(|(_, f)| references(f, out)),
    }
}

/// `r` with every secret rendered from `read`.
fn render(r: &Resolved, read: &BTreeMap<SecretRef, SecretValue>) -> Result<Value, ExecFailure> {
    Ok(match r {
        Resolved::Value(v) => v.clone(),
        Resolved::Secret(e) => Value::String(e.render(|r| {
            read.get(r).map(|v| v.expose().to_owned()).ok_or_else(|| {
                ExecFailure::Permanent(format!("secret `{}` was not read", r.reference))
            })
        })?),
        Resolved::Array(items) => Value::Array(
            items
                .iter()
                .map(|i| render(i, read))
                .collect::<Result<_, _>>()?,
        ),
        Resolved::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(k, f)| Ok((k.clone(), render(f, read)?)))
                .collect::<Result<_, ExecFailure>>()?,
        ),
    })
}

/// The path of every secret value inside `r`.
fn secret_paths(r: &Resolved) -> Vec<Vec<String>> {
    fn walk(r: &Resolved, path: &mut Vec<String>, out: &mut Vec<Vec<String>>) {
        let mut child = |key: String, r: &Resolved, out: &mut Vec<Vec<String>>| {
            path.push(key);
            walk(r, path, out);
            path.pop();
        };
        match r {
            Resolved::Value(_) => {}
            Resolved::Secret(_) => out.push(path.clone()),
            Resolved::Array(items) => {
                for (i, item) in items.iter().enumerate() {
                    child(i.to_string(), item, out);
                }
            }
            Resolved::Object(fields) => {
                for (k, f) in fields {
                    child(k.clone(), f, out);
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(r, &mut Vec::new(), &mut out);
    out
}

/// A rendered input object.
fn object(
    r: &Resolved,
    read: &BTreeMap<SecretRef, SecretValue>,
    what: &str,
) -> Result<Map<String, Value>, ExecFailure> {
    match render(r, read)? {
        Value::Object(map) => Ok(map),
        Value::Null => Ok(Map::new()),
        _ => Err(ExecFailure::Permanent(format!("{what} is not an object"))),
    }
}

/// Rendered values that resolved from secrets.
type Secrets = Map<String, Value>;

/// The resource inputs, split into fields with no secret inside and fields
/// that resolved from secrets.
fn split(
    r: &Resolved,
    read: &BTreeMap<SecretRef, SecretValue>,
) -> Result<(Map<String, Value>, Secrets), ExecFailure> {
    match r {
        Resolved::Value(Value::Object(plain)) => Ok((plain.clone(), Map::new())),
        Resolved::Value(Value::Null) => Ok((Map::new(), Map::new())),
        Resolved::Object(fields) => {
            let mut plain = Map::new();
            let mut secret = Map::new();
            for (k, f) in fields {
                if f.is_tainted() {
                    secret.insert(k.clone(), render(f, read)?);
                } else {
                    plain.insert(k.clone(), render(f, read)?);
                }
            }
            Ok((plain, secret))
        }
        _ => Err(ExecFailure::Permanent(
            "the resource inputs are not an object".into(),
        )),
    }
}

/// A secret output's value as stored: strings as they are, anything else as
/// JSON.
fn secret_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// `v` with every string redacted by `log`.
fn redacted(v: Value, log: &RedactingLog) -> Value {
    match v {
        Value::String(s) => Value::String(log.redact(&s)),
        Value::Array(items) => Value::Array(items.into_iter().map(|i| redacted(i, log)).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(k, f)| (log.redact(&k), redacted(f, log)))
                .collect(),
        ),
        other => other,
    }
}

/// Where a manifest may go: an object in the environment's namespace or at
/// cluster scope, or a fragment of the workload's pod template.
const MANIFEST_LOCATIONS: [&str; 5] = ["namespace", "cluster", "container", "volume", "pod"];

/// The manifests a driver returned, refused when one is malformed, is a
/// `Secret`, or holds a secret value anywhere. Errors name the manifest by
/// position and kind, never by content.
fn check_manifests(
    manifests: Vec<openporch_drivers::Manifest>,
    source: &Guresid,
    log: &RedactingLog,
) -> Result<Vec<ResourceManifest>, String> {
    manifests
        .into_iter()
        .enumerate()
        .map(|(n, m)| {
            let n = n + 1;
            if !MANIFEST_LOCATIONS.contains(&m.location.as_str()) {
                return Err(format!(
                    "manifest {n} has location `{}`; locations are {}",
                    log.redact(&m.location),
                    MANIFEST_LOCATIONS.map(|l| format!("`{l}`")).join(", ")
                ));
            }
            if !m.data.is_object() {
                return Err(format!("manifest {n} is not a map"));
            }
            if matches!(m.location.as_str(), "namespace" | "cluster") {
                let field = |f: &str| {
                    m.data
                        .get(f)
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                };
                if field("apiVersion").is_none() || field("kind").is_none() {
                    return Err(format!("manifest {n} needs an `apiVersion` and a `kind`"));
                }
                if m.data["metadata"]["name"]
                    .as_str()
                    .is_none_or(str::is_empty)
                {
                    return Err(format!("manifest {n} needs a `metadata.name`"));
                }
                for field in ["labels", "annotations"] {
                    let v = &m.data["metadata"][field];
                    if !(v.is_null() || v.is_object()) {
                        return Err(format!("manifest {n}: `metadata.{field}` must be a map"));
                    }
                }
                if field("kind") == Some("Secret") {
                    return Err(format!(
                        "manifest {n} is a `Secret`; manifests are kept like plain outputs, so \
                         return the secret as a secret output and give it to the workload in \
                         its variables or files"
                    ));
                }
            }
            if holds_secret(&m.data, log) {
                return Err(format!(
                    "manifest {n} ({}) holds a secret value; manifests are kept like plain \
                     outputs, so return the secret as a secret output instead",
                    m.data
                        .get("kind")
                        .and_then(Value::as_str)
                        .map_or_else(|| m.location.clone(), |k| log.redact(k))
                ));
            }
            Ok(ResourceManifest {
                source: source.to_string(),
                location: m.location,
                data: m.data,
            })
        })
        .collect()
}

/// Whether any key or string in `v` holds a secret `log` knows, as written
/// or base64-encoded, as Kubernetes data usually is. A best effort: other
/// encodings of a secret are not recognised.
fn holds_secret(v: &Value, log: &RedactingLog) -> bool {
    let secret = |s: &str| log.redact(s) != s || decoded(s).is_some_and(|d| log.redact(&d) != d);
    match v {
        Value::String(s) => secret(s),
        Value::Array(items) => items.iter().any(|i| holds_secret(i, log)),
        Value::Object(fields) => fields
            .iter()
            .any(|(k, f)| secret(k) || holds_secret(f, log)),
        _ => false,
    }
}

/// `s` decoded as standard or URL-safe base64, with or without padding,
/// when it is that and decodes to text.
fn decoded(s: &str) -> Option<String> {
    use base64::Engine as _;
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
    let s = s.trim();
    if s.len() < 4 {
        return None;
    }
    [STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD]
        .iter()
        .find_map(|e| e.decode(s).ok())
        .and_then(|bytes| String::from_utf8(bytes).ok())
}

/// Every text a secret output holds: the value as stored, and each string
/// inside a structured one.
fn secret_texts(v: &Value, out: &mut Vec<String>) {
    out.push(secret_text(v));
    if matches!(v, Value::Array(_) | Value::Object(_)) {
        secret_leaves(v, out);
    }
}

fn secret_leaves(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.push(s.clone()),
        Value::Array(items) => items.iter().for_each(|i| secret_leaves(i, out)),
        Value::Object(fields) => fields.values().for_each(|f| secret_leaves(f, out)),
        _ => {}
    }
}

fn driver_failure(e: DriverError) -> ExecFailure {
    match e {
        DriverError::Invalid { .. } | DriverError::Unsupported(_) => {
            ExecFailure::Permanent(e.to_string())
        }
        DriverError::Transient {
            message,
            retry_after,
        } => ExecFailure::Retryable {
            error: message,
            retry_after,
        },
        // Another operation holds the resource: observe it before mutating
        // again rather than retrying into it.
        DriverError::Conflict(_) => ExecFailure::Permanent(e.to_string()),
        DriverError::Timeout(_) | DriverError::Uncertain(_) => {
            ExecFailure::uncertain(e.to_string())
        }
        // `converge` and `remove` keep a failure's cookie in what they
        // settle on; the error alone decides the failure.
        DriverError::WithCookie { error, .. } => driver_failure(*error),
    }
}

/// A failed `put` or `delete`. Once the driver accepted the mutation, which
/// shows as a new cookie, any failure may have left changes behind.
fn mutation_failure(e: DriverError, accepted: bool) -> ExecFailure {
    match driver_failure(e) {
        f @ ExecFailure::Uncertain { .. } => f,
        ExecFailure::Permanent(error) | ExecFailure::Retryable { error, .. } if accepted => {
            ExecFailure::uncertain(format!(
                "the driver accepted the change, then failed: {error}"
            ))
        }
        f => f,
    }
}

/// An uncertain failure with the mutation's newer cookie, if any, for the
/// planner to store; any other failure as it is. A failure that is not
/// uncertain changed nothing the driver reported, so its cookie is none.
fn with_cookie(f: ExecFailure, newer: Option<Sealed>) -> ExecFailure {
    match f {
        ExecFailure::Uncertain { error, cookie } => ExecFailure::Uncertain {
            error,
            cookie: newer.or(cookie),
        },
        f => f,
    }
}

/// `f` with its message after `what`.
fn prefixed(f: ExecFailure, what: &str) -> ExecFailure {
    match f {
        ExecFailure::Permanent(m) => ExecFailure::Permanent(format!("{what}: {m}")),
        ExecFailure::Retryable { error, retry_after } => ExecFailure::Retryable {
            error: format!("{what}: {error}"),
            retry_after,
        },
        ExecFailure::Uncertain { error, cookie } => ExecFailure::Uncertain {
            error: format!("{what}: {error}"),
            cookie,
        },
    }
}

/// What a registration says about an external driver.
pub fn registered_driver_info(record: &DriverRecord) -> DriverInfo {
    let any_object = || serde_json::json!({"type": "object"});
    let c = record.capabilities;
    let t = c.targets;
    DriverInfo {
        id: record.id.clone(),
        protocol_version: record.protocol_version.clone(),
        cookie_version: record.cookie_version,
        input_schema: record.inputs_schema.clone().unwrap_or_else(any_object),
        output_schema: record.outputs_schema.clone().unwrap_or_else(any_object),
        capabilities: Capabilities {
            targets: Targets {
                resources: t.resources,
                workloads: t.workloads,
                triggers: t.triggers,
            },
            observe: c.observe,
            recover: c.recover,
            preview: c.preview,
            cancel: c.cancel,
        },
    }
}

fn store_failure(e: StoreError, what: &str) -> ExecFailure {
    match e {
        StoreError::Forbidden(m) => ExecFailure::Permanent(m),
        StoreError::NotFound(_) => ExecFailure::Permanent(format!("{what}: {e}")),
        other => ExecFailure::Retryable {
            error: format!("{what}: {other}"),
            retry_after: None,
        },
    }
}

/// How long credentials used to read an external secret must stay valid.
const SECRET_READ_WINDOW: Duration = Duration::from_secs(60);

fn secret_failure(e: SecretError) -> ExecFailure {
    match e {
        SecretError::Store(e) => store_failure(e, "the secret could not be read"),
        other => ExecFailure::Permanent(other.to_string()),
    }
}

fn cloud_failure(e: CloudError) -> ExecFailure {
    match e {
        CloudError::Unavailable(m) => ExecFailure::Retryable {
            error: m,
            retry_after: None,
        },
        CloudError::Throttled {
            message,
            retry_after,
        } => ExecFailure::Retryable {
            error: message,
            retry_after,
        },
        CloudError::Invalid(m) | CloudError::Rejected(m) | CloudError::Expiring(m) => {
            ExecFailure::Permanent(m)
        }
    }
}

#[cfg(test)]
mod tests;
