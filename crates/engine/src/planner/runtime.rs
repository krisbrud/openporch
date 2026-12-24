//! Runtime status: how an environment's workloads run now, read live through
//! their drivers.

use std::collections::BTreeMap;
use std::time::Duration;

use openporch_core::ids::{Descriptor, Guresid};
use openporch_store::{ActiveResource, Store, StoreError};
use serde_json::Value;
use tokio::time::Instant;

use super::deprovision::Recorded;
use super::{Executor, JobContext, JobLog, Planner, ProvisionJob, RuntimeJob, SecretSource};

/// How long reading one workload's status may take.
const RUNTIME_TIMEOUT: Duration = Duration::from_secs(20);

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
        let by_guresid: BTreeMap<&str, &ActiveResource> =
            active.iter().map(|r| (r.guresid.as_str(), r)).collect();
        let mut out = Vec::new();
        for r in &active {
            let workload =
                Descriptor::parse(&r.descriptor).is_ok_and(|d| d.ty.as_str() == "workload");
            // One never provisioned has nothing running.
            let provisioned = r.last_deploy_id.is_some() || r.cookie.is_some();
            if !workload || !provisioned || r.cleanup_pending {
                continue;
            }
            let status = match job(org, app, env, &record.env_type, r) {
                Err(e) => Err(e),
                Ok(job) => {
                    // The resources whose secret outputs it uses, such as
                    // its cluster, are observed for current ones.
                    let mut sources = Vec::new();
                    for (_, source) in &job.inputs.sources {
                        if let SecretSource::Output { guresid } = source
                            && let Some(s) = by_guresid.get(guresid.as_str())
                            && !sources.iter().any(|j: &ProvisionJob| j.guresid == *guresid)
                            && let Ok(j) = self::job(org, app, env, &record.env_type, s)
                        {
                            sources.push(j);
                        }
                    }
                    match tokio::time::timeout(
                        RUNTIME_TIMEOUT,
                        self.executor.runtime(RuntimeJob { job, sources }),
                    )
                    .await
                    {
                        Ok(Ok(status)) => Ok(status),
                        Ok(Err(e)) => Err(e.message().to_owned()),
                        Err(_) => Err("reading the status took too long".into()),
                    }
                }
            };
            out.push(WorkloadRuntime {
                descriptor: r.descriptor.clone(),
                driver: r.driver_type.clone(),
                status,
            });
        }
        Ok(out)
    }
}

/// The job to read `r` with: what it was last provisioned with.
fn job(
    org: &str,
    app: &str,
    env: &str,
    env_type: &str,
    r: &ActiveResource,
) -> Result<ProvisionJob, String> {
    let recorded = Recorded::of(r)?;
    let invalid = |what: &str| format!("the stored {what} ID is invalid");
    Ok(ProvisionJob {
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
        deadline: Instant::now() + RUNTIME_TIMEOUT,
        log: JobLog::discard(),
    })
}
