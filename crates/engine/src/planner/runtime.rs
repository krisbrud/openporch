//! Runtime status: how an environment's workloads run now, read live through
//! their drivers.

use std::time::Duration;

use openporch_core::ids::{Descriptor, Guresid};
use openporch_store::{ActiveResource, Store, StoreError};
use serde_json::Value;
use tokio::time::Instant;
use tracing::Instrument;

use super::deprovision::Recorded;
use super::{Executor, JobContext, JobLog, Planner, ProvisionJob, SecretSource};

/// How long reading the status of all of an environment's workloads may
/// take.
const RUNTIME_TIMEOUT: Duration = Duration::from_secs(20);

/// How many workloads are read at once.
const CONCURRENT_READS: usize = 8;

/// One workload's runtime status.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkloadRuntime {
    /// The workload's descriptor.
    pub descriptor: String,
    /// The driver that runs it.
    pub driver: Option<String>,
    /// What its driver reports, or why it could not.
    pub status: Result<Value, String>,
}

impl<S: Store + 'static, E: Executor> Planner<S, E> {
    /// The runtime status of every provisioned workload in `app/env`, by
    /// descriptor. A workload whose driver reports none, or that cannot be
    /// read, has the reason instead.
    pub async fn runtime(
        &self,
        org: &str,
        app: &str,
        env: &str,
    ) -> Result<Vec<WorkloadRuntime>, StoreError> {
        let Some(record) = self.store.env(org, app, env).await? else {
            return Ok(Vec::new());
        };
        let active = self.store.active_resources(org, app, env).await?;
        // Each workload is read concurrently, a few at a time, and all
        // within one deadline, so an unreachable cluster cannot hold the
        // request for long.
        let deadline = Instant::now() + RUNTIME_TIMEOUT;
        let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(CONCURRENT_READS));
        let mut reads = tokio::task::JoinSet::new();
        let mut tasks = std::collections::HashMap::new();
        let mut out = Vec::new();
        for r in &active {
            let workload =
                Descriptor::parse(&r.descriptor).is_ok_and(|d| d.ty.as_str() == "workload");
            // One never provisioned has nothing running.
            let provisioned = r.last_deploy_id.is_some() || r.cookie.is_some();
            if !workload || !provisioned || r.cleanup_pending {
                continue;
            }
            let n = out.len();
            out.push(WorkloadRuntime {
                descriptor: r.descriptor.clone(),
                driver: r.driver_type.clone(),
                status: Err("reading the status took too long".into()),
            });
            let mut job = match recorded_job(org, app, env, &record.env_type, r, deadline) {
                Ok(job) => job,
                Err(e) => {
                    out[n].status = Err(e);
                    continue;
                }
            };
            // The resources whose secret outputs it uses, such as its
            // cluster, are observed for current ones.
            job.observe = observed(&job, &active, |s| {
                recorded_job(org, app, env, &record.env_type, s, deadline).ok()
            });
            let executor = self.executor.clone();
            let slots = slots.clone();
            let read = async move {
                let _slot = slots.acquire_owned().await;
                executor
                    .runtime(job)
                    .await
                    .map_err(|e| e.message().to_owned())
            };
            let id = reads.spawn(read.instrument(tracing::Span::current())).id();
            tasks.insert(id, n);
        }
        let _ = tokio::time::timeout_at(deadline, async {
            while let Some(done) = reads.join_next_with_id().await {
                match done {
                    Ok((id, status)) => {
                        if let Some(&n) = tasks.get(&id) {
                            out[n].status = status;
                        }
                    }
                    // A read that panicked is a failure, not a timeout.
                    Err(e) if e.is_panic() => {
                        if let Some(&n) = tasks.get(&e.id()) {
                            out[n].status = Err("reading the status failed".into());
                        }
                    }
                    Err(_) => {}
                }
            }
        })
        .await;
        reads.abort_all();
        Ok(out)
    }
}

/// The jobs of the resources in `active` whose secret outputs `job`'s inputs
/// use, each built by `build`, for the executor to observe.
pub(super) fn observed(
    job: &ProvisionJob,
    active: &[ActiveResource],
    build: impl Fn(&ActiveResource) -> Option<ProvisionJob>,
) -> Vec<ProvisionJob> {
    let sources = if job.inputs.sources.is_empty() {
        crate::executor::inferred_sources(job)
    } else {
        job.inputs.sources.clone()
    };
    let mut out: Vec<ProvisionJob> = Vec::new();
    for (_, source) in &sources {
        if let SecretSource::Output { guresid } = source
            && !out.iter().any(|j| j.guresid == *guresid)
            && let Some(r) = active.iter().find(|r| r.guresid == guresid.as_str())
            && let Some(j) = build(r)
        {
            out.push(j);
        }
    }
    out
}

/// The job that reads or observes `r`: what it was last provisioned with.
pub(super) fn recorded_job(
    org: &str,
    app: &str,
    env: &str,
    env_type: &str,
    r: &ActiveResource,
    deadline: Instant,
) -> Result<ProvisionJob, String> {
    let recorded = Recorded::of(r)?;
    let invalid = |what: &str| format!("the stored {what} ID is invalid");
    Ok(ProvisionJob {
        // No operation: the job only reads or observes, and records
        // nothing, which the executor tells by the empty ID.
        operation_id: String::new(),
        attempt: 0,
        descriptor: Descriptor::parse(&r.descriptor).map_err(|_| invalid("resource"))?,
        guresid: r
            .guresid
            .parse::<Guresid>()
            .map_err(|_| invalid("GUResID"))?,
        context: JobContext {
            org: org.parse().map_err(|_| invalid("organization"))?,
            app: app.parse().map_err(|_| invalid("application"))?,
            env: env.parse().map_err(|_| invalid("environment"))?,
            env_type: env_type.parse().map_err(|_| invalid("environment type"))?,
            deployment_id: r.last_deploy_id.clone().unwrap_or_default(),
            // Reading changes nothing, so it needs no permit.
            permits: Vec::new(),
        },
        definition_id: recorded.definition_id,
        definition_version: r.definition_version.unwrap_or_default(),
        driver_type: recorded.driver_type,
        driver_account: recorded.driver_account,
        inputs: recorded.inputs,
        input_fingerprint: String::new(),
        cookie: r.cookie.clone(),
        target: r.target.clone(),
        pin: None,
        existing: true,
        output_schema: None,
        deadline,
        log: JobLog::discard(),
        observe: Vec::new(),
    })
}
