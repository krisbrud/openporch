# Acceptance matrix

Every scenario in the
[specification](../openspec/changes/initial-platform-orchestrator-spec/specs)
and what verifies it. A test in `crates/server/src/tests/acceptance.rs` fails
when a scenario is missing here or a test named here no longer exists.

| Status | Meaning |
| --- | --- |
| covered | An automated test that CI runs exercises the scenario's outcome |
| manual | Only a step run by hand verifies it: `just e2e-aws` ([e2e](e2e.md)), `just bench` ([benchmark](benchmark.md)) or a tagged release ([releasing](releasing.md)) |
| deferred | It belongs to a later milestone in [`tasks.md`](../openspec/changes/initial-platform-orchestrator-spec/tasks.md) |
| gap | Enabled in this release but not verified. "gap (partial)" means part of the outcome is verified |

How the tests run:

- `cargo test` runs the Rust tests. CI also runs the `#[ignore]` tests whose
  names start with `opentofu` (the "OpenTofu driver" job) and the account and
  artifact checks against Floci. `reference_capacity_benchmark` runs only
  through `just bench`.
- The provider's Go tests and its acceptance tests (`TestAcc*`) run in CI
  through `provider/scripts/acceptance.sh`.
- The example modules' tests run in CI through `examples/modules/test.sh`.
- `just e2e-aws` runs against a real AWS account by hand. It last passed on
  2026-11-03 at commit `daf203a`.

The first release needs every enabled scenario covered or manual, and the
manual ones run for that release. The totals at the end count any open gaps;
none is open.

## active-resources

| Scenario | Status | Verified by |
|---|---|---|
| Stable across deployments | covered | `crates/server/src/tests/resources.rs::stable_across_deployments`, `crates/store/src/sqlite/tests.rs::guresid_is_allocated_once_and_kept_across_deployments`; state keyed by GUResID: `crates/drivers/src/opentofu/tests.rs::opentofu_runs_a_local_module_end_to_end` |
| Read outputs | covered | `crates/server/src/tests/resources.rs::read_outputs` |
| Dependency removed then restored | covered | `crates/server/src/tests/resources.rs::dependency_removed_then_restored` |
| Scheduled deletion | covered | `crates/server/src/tests/resources.rs::scheduled_deletion`, `crates/engine/src/planner/tests.rs::a_scheduled_resource_is_deleted_by_the_next_deployment_without_it` |
| Usage after a partial failure | covered | `crates/server/src/tests/resources.rs::usage_after_a_partial_failure` |
| Detach | covered | `crates/server/src/tests/resources.rs::detach`, `crates/engine/src/planner/tests.rs::a_detached_resource_is_not_provisioned_again`, `crates/store/src/sqlite_permits/tests.rs::a_detach_uses_its_permit_with_the_detach` |
| Database deletion fails | covered | `crates/engine/src/planner/tests/teardown.rs::a_failed_deletion_keeps_the_environment_for_a_retry`, `crates/engine/src/planner/tests.rs::a_failed_deletion_blocks_what_it_uses_until_retried` |
| Definition switches backend | covered | `crates/server/src/tests/resources.rs::definition_switches_driver`, `crates/server/src/tests/plans.rs::a_state_backend_move_is_refused_before_acceptance`, `crates/drivers/src/opentofu/tests.rs::a_changed_state_backend_is_refused` |

## api-access

| Scenario | Status | Verified by |
|---|---|---|
| Request for the configured organization | covered | `crates/server/src/tests/mod.rs::single_organization` |
| Request for an unknown organization | covered | `crates/server/src/tests/mod.rs::single_organization`, `crates/server/src/tests/mod.rs::other_organizations_are_hidden_before_routing` |
| Unauthenticated request | covered | `crates/server/src/tests/acceptance.rs::requests_without_a_valid_credential_are_not_processed` (every non-public route with no credential, another scheme or an invalid bearer token: `401`, and state and audit log unchanged), `crates/server/src/tests/mod.rs::router_walk_every_route_declares_a_permission_and_requires_credentials` |
| Forbidden request | covered | `crates/server/src/tests/mod.rs::authentication_and_authorization_on_every_route`, `crates/server/src/tests/acceptance.rs::every_route_refuses_members_without_its_permission` |
| Validation failure | covered | `crates/server/src/tests/mod.rs::uniform_errors_and_identifiers` |
| Duplicate ID | covered | `crates/server/src/tests/mod.rs::uniform_errors_and_identifiers` |
| Healthy server | covered | `crates/server/src/tests/mod.rs::health_and_version` |

## applications-and-environments

| Scenario | Status | Verified by |
|---|---|---|
| Create an application | covered | `crates/server/src/tests/envs.rs::application_starts_with_an_undeployed_development_environment`, `crates/server/src/tests/mod.rs::creator_becomes_owner` |
| Delete an application with provisioned resources | covered | `crates/engine/src/planner/tests/teardown.rs::deleting_an_application_deletes_every_environment_then_the_application`, `crates/engine/src/planner/tests/teardown.rs::adopted_and_external_resources_are_released_not_deleted`, `crates/server/src/tests/resources.rs::delete_a_deployed_application`, `crates/server/src/tests/resources.rs::an_application_deletion_lists_what_it_leaves_in_place` (an external and an adopted resource are listed in the deletion result and not deleted; their ownership is set in the store, since no API adopts a resource in this release) |
| Delete a type in use | covered | `crates/server/src/tests/envs.rs::environment_types_in_use_are_kept` |
| Empty environment | covered | `crates/server/src/tests/envs.rs::a_new_environment_has_no_deployments_or_resources` |
| Clone from a deployment | covered | `crates/server/src/tests/envs.rs::clone_an_environment_from_a_deployment` |
| Successful deletion | covered | `crates/engine/src/planner/tests/teardown.rs::successful_deletion_goes_in_reverse_dependency_order`, `crates/server/src/tests/resources.rs::delete_a_deployed_environment` (no namespace: Kubernetes is group 9) |
| Deprovision failure | covered | `crates/engine/src/planner/tests/teardown.rs::a_failed_deletion_keeps_the_environment_for_a_retry` |
| After a deployment | covered | `crates/server/src/tests/envs.rs::clone_an_environment_from_a_deployment`, `crates/server/src/tests/deploys.rs::deploy_a_delta` |

## audit-log

| Scenario | Status | Verified by |
|---|---|---|
| Deployment recorded | covered | `crates/server/src/tests/deploys.rs::deployments_are_recorded_with_their_correlated_outcome` |
| Filter deletions | covered | `crates/server/src/tests/mod.rs::audit_query_filters_and_pages` |
| Delete attempt | covered | `crates/server/src/tests/mod.rs::audit_access_and_deletion` |
| Expire past retention | covered | `crates/server/src/tests/mod.rs::audit_entries_expire_only_when_an_administrator_expires_them`, `crates/server/src/tests/mod.rs::an_expiry_and_its_audit_record_commit_together` (when the expiry's record cannot be written, nothing is removed) |
| Accepted deployment later fails | covered | `crates/server/src/tests/deploys.rs::deployments_are_recorded_with_their_correlated_outcome`, `crates/server/src/tests/resources.rs::a_failed_operation_is_correlated_with_its_request` |
| Audit storage unavailable | covered | `crates/server/src/tests/mod.rs::audit_failure_rejects_the_mutation`, `crates/store/src/sqlite/tests.rs::failed_audit_write_rejects_the_mutation` |

## authentication

| Scenario | Status | Verified by |
|---|---|---|
| Actor recorded | covered | `crates/server/src/tests/catalog.rs::a_definition_records_the_service_user_that_created_it` |
| Token shown once | covered | `crates/server/src/tests/mod.rs::tokens_are_shown_once_and_revocable` (reads also name the issuing principal, `created_by`, and a revoked token's `revoked_at`; never the token or its hash) |
| Revoked token | covered | `crates/server/src/tests/mod.rs::tokens_are_shown_once_and_revocable` |
| Who may create tokens | covered | `crates/server/src/tests/mod.rs::who_may_create_tokens` (member for another user, self, administrator for a service user, manager within and beyond the ceiling), `crates/server/src/tests/mod.rs::manager_delegation_ceiling`, `crates/server/src/tests/mod.rs::service_user_beyond_the_issuers_authority` |
| Missing token | covered | `crates/server/src/tests/acceptance.rs::requests_without_a_valid_credential_are_not_processed`, `crates/server/src/tests/mod.rs::missing_bearer_header` |
| Login and expiry | covered | `crates/server/src/tests/mod.rs::sessions_expire_after_24_hours`, `crates/cli/src/tests.rs::an_expired_session_asks_the_user_to_log_in_again` (the session `porch login` stored, re-signed by the server with its times 25 hours earlier in place of a clock, gets `401` and the CLI says to run `porch login`) |
| GitHub device login | covered | `crates/server/src/tests/github.rs::device_login_maps_the_immutable_github_id`, `crates/cli/src/tests.rs::device_login_stores_a_session_for_the_github_user` |
| Unknown identity | covered | `crates/server/src/tests/mod.rs::unknown_identities_need_an_invitation` |
| Provider is locked after first login | covered | `crates/server/src/tests/mod.rs::identity_binding_is_locked_after_first_login` (login layer with an OIDC-shaped identity), `crates/server/src/tests/oidc_login.rs::a_member_who_signed_in_with_github_cannot_sign_in_through_oidc_by_email` (through the OIDC browser login against a local test issuer), `crates/server/src/tests/mod.rs::only_an_administrator_changes_an_identity_binding` (`PUT /orgs/{org}/users/{user}/identity`: a manager and the member get `403`, an unknown user or organization `404`; the administrator's change lets the other provider log in, ends the old identity and sessions, and is audited) |
| First start | covered | `crates/server/src/tests/mod.rs::first_start_bootstraps_an_administrator`, `crates/server/tests/bootstrap_logs.rs::bootstrap_token_is_not_logged` |
| Reused GitHub name | covered | `crates/server/src/tests/github.rs::renamed_and_reused_github_logins`, `crates/server/src/tests/mod.rs::reused_github_login_gains_nothing` |
| Unverified invitation email | covered | `crates/server/src/tests/mod.rs::unverified_invitation_email_is_denied`, `crates/server/src/tests/github.rs::email_invitations_need_a_verified_github_email`, `crates/server/src/tests/oidc_login.rs::unverified_emails_do_not_accept_email_invitations` |
| Removed user with a valid signature | covered | `crates/server/src/tests/mod.rs::sessions_check_membership_and_revocation_on_every_request` |
| Invalid server certificate | covered | CLI: `crates/client/src/tests.rs::untrusted_certificate_is_rejected_before_the_token_is_sent`; provider: `provider/internal/provider/provider_test.go::TestAnUntrustedCertificateIsRefusedBeforeTheTokenIsSent` (a TLS server with an untrusted certificate fails configuration and receives no request) |
| Wrong audience or replayed transaction | covered | `crates/server/src/tests/oidc_login.rs::id_tokens_failing_a_check_create_no_session` (another audience, another `azp`, issuer, expiry, nonce, `none`/HS256, unpublished key, tampered claims, a PKCE mismatch, a callback naming another `iss`; against a local test issuer), `crates/server/src/tests/oidc_login.rs::oidc_login_maps_issuer_and_subject_and_accepts_verified_email_invitations` (a used `state` and `login_code` are refused), `crates/server/src/tests/oidc_login.rs::forged_callbacks_unknown_providers_and_return_urls_are_refused` |

## aws-lambda-workloads

| Scenario | Status | Verified by |
|---|---|---|
| Zip function | covered | `examples/modules/aws-lambda-workload/tests/unit.tftest.hcl::zip_function`; real function: manual `just e2e-aws` |
| Image function | covered | `examples/modules/aws-lambda-workload/tests/unit.tftest.hcl::image_from_ecr`, `examples/modules/aws-lambda-workload/tests/unit.tftest.hcl::image_function_without_image` |
| Container workload on Lambda | manual | `just e2e-aws` steps "Check that the container is an image function with its args as image config and AWS_LWA_PORT" and "Call the container's URL and see the server answer with its args" (`examples/lambda-container`, a plain HTTP server with the Lambda Web Adapter pinned in its `examples/lambda-container/app/Dockerfile`, deployed from `containers:` with class `aws-lambda`; the answer carries the greeting and port from the workload's `args`, which differ from the image's defaults); supporting: `examples/modules/aws-lambda-workload/tests/unit.tftest.hcl::container_with_web_adapter_port`, `examples/modules/aws-lambda-workload/tests/unit.tftest.hcl::two_containers`, `examples/modules/aws-lambda-workload/tests/unit.tftest.hcl::container_files` (image config overrides, `AWS_LWA_PORT` and the preflight errors, planned against a mocked provider), `crates/server/src/tests/e2e.rs::the_example_lambda_workloads_deploy_and_replay` (the example file resolves with its `args`, service port and pinned image), `examples/lambda-container/app/test_server.py`. Not in CI: CI's Floci runs Lambda code in containers it starts through a Docker socket, which its service does not mount |
| Non-ECR image | covered | `examples/modules/aws-lambda-workload/tests/errors/image_outside_ecr.tftest.hcl::image_outside_ecr`, `examples/modules/aws-lambda-workload/tests/errors/image_in_another_region.tftest.hcl::image_in_another_region` (`examples/modules/test.sh`, in CI's OpenTofu driver job, requires each plan to fail with "Lambda container images must come from ECR in the function's region (eu-north-1)"), `examples/modules/aws-lambda-workload/tests/unit.tftest.hcl::image_outside_ecr`, `examples/modules/aws-lambda-workload/tests/unit.tftest.hcl::image_in_another_region` |
| Database password | covered | `examples/modules/aws-lambda-workload/tests/unit.tftest.hcl::secret_variables_are_references`; `just e2e-aws` checks `SIGNING_KEY_SECRET_REF` in the real function |
| Function URL | manual | `just e2e-aws` step "Call the API's URL"; config only: `examples/modules/aws-lambda-workload/tests/unit.tftest.hcl::container_with_web_adapter_port`, `examples/modules/aws-lambda-workload/tests/unit.tftest.hcl::iam_url`, `examples/modules/aws-lambda-workload/tests/unit.tftest.hcl::inferred_url_is_not_public` |
| Queue trigger | covered | `examples/modules/aws-lambda-workload/tests/unit.tftest.hcl::queue_trigger`; real mapping and message processing: `just e2e-aws` |
| Nightly schedule | covered | `examples/modules/aws-lambda-workload/tests/unit.tftest.hcl::schedules`; `just e2e-aws` checks `cron(0 3 * * ? *) Europe/Oslo` |
| DynamoDB access | manual | `just e2e-aws` step "Send a signed order and see the worker store it"; supporting: `examples/modules/aws-lambda-workload/tests/unit.tftest.hcl::zip_function` (policy attachment), `examples/modules/dynamodb-table/policy/tests/policy.tftest.hcl::read_write`, `crates/engine/src/planner/tests/coprovision.rs::a_policy_is_in_place_before_the_workload_that_needs_it` |
| Table from a workload file | covered | `examples/modules/dynamodb-table/tests/table.tftest.hcl::default_key`, `crates/drivers/src/opentofu/tests.rs::opentofu_modules_read_the_resource_inputs`, `crates/server/src/tests/e2e.rs::the_example_lambda_workloads_deploy_and_replay` |
| Rollback to a previous artifact | manual | `just e2e-aws` step "Replay the first deployment's snapshot" (by deployment ID, not `+1`); supporting: `crates/server/src/tests/deploys.rs::redeploys_replay_the_recorded_snapshot_unless_asked_for_current` (`+1`), `crates/server/src/tests/e2e.rs::the_example_lambda_workloads_deploy_and_replay` (artifact version replay) |
| Delete environment | manual | `just e2e-aws` steps "Delete the environment with a permit for each deletion" and "Check that nothing the environment owned is left" |
| Function uses a secret | manual | `just e2e-aws` step "Check that the signing key is in no log, output or function environment"; `examples/lambda-order-worker/app/test_app.py` |
| Workload removed | covered | `examples/modules/aws-lambda-workload/tests/removal/tests/removal.tftest.hcl::remove`, `examples/modules/aws-lambda-workload/tests/removal/tests/removal.tftest.hcl::check`, `examples/modules/aws-lambda-workload/tests/removal/tests/removal.tftest.hcl::redeploy` (against Floci in CI's OpenTofu driver job: a zip function with a queue trigger, a schedule and a URL is applied beside its queue and removed; the function is gone from the account, the queue is still there and in the state, and redeploying creates the schedule and URL under the same names, which Floci refuses while they exist), `crates/engine/src/planner/tests.rs::a_removed_workload_keeps_its_unscheduled_dependencies` (a permitted deployment deletes only the workload and keeps its dependencies tracked) |

## cli

| Scenario | Status | Verified by |
|---|---|---|
| Environment variables | covered | `crates/cli/src/tests.rs::environment_variables_list_the_organizations_applications` |
| Deploy and wait | covered | `crates/cli/src/tests/deploys.rs::deploy_and_wait` |
| Score alias | covered | `crates/cli/src/tests/deploys.rs::score_alias_redeploys_and_diffs` |
| Apply a definition file | covered | `crates/cli/src/tests/objects.rs::apply_a_definition_file` |
| Follow logs | covered | `crates/cli/src/tests/deploys.rs::follow_logs_of_a_running_deployment` |
| Create CI token | covered | `crates/cli/src/tests/objects.rs::create_ci_token` |
| Raw get | covered | `crates/cli/src/tests/deploys.rs::raw_api_requests` |
| Stale confirmation | covered | `crates/cli/src/tests/plans.rs::a_stale_preview_is_refused_and_deletes_nothing` |
| Interrupted deployment | covered | `crates/cli/src/tests/plans.rs::an_interrupted_deployment_names_the_resource_and_its_recovery` |
| Response lost after acceptance | covered | `crates/cli/src/tests/deploys.rs::lost_acceptance_response_returns_the_original_deployment` |

## cloud-accounts

| Scenario | Status | Verified by |
|---|---|---|
| Create a static account | covered | `crates/server/src/tests/accounts.rs::create_a_static_account` |
| Create a role account | covered | `crates/server/src/tests/accounts.rs::create_a_role_account`, `crates/engine/src/cloud/tests.rs::role_accounts_assume_the_role_with_the_external_id` |
| Wrong external ID | covered | `crates/server/src/tests/accounts.rs::account_check_returns_the_caller_identity` (mocked STS); `crates/engine/src/cloud/tests.rs::real_account_check` (ignored; CI against Floci, once against real AWS) |
| OpenTofu driver with a role account | covered | `crates/engine/src/cloud/tests.rs::drivers_receive_only_the_account_credentials`, `crates/drivers/src/opentofu/tests.rs::fake_run_passes_credentials_through_files_and_environment_only`, `crates/server/src/tests/accounts.rs::an_opentofu_definition_runs_with_the_role_accounts_session` (a `postgres` definition with `driver_account` on the OpenTofu driver, through the executor with a fake `tofu` and STS: the run's environment has the assumed session, and the deployment log, which the fake writes the credentials to, shows none of them) |
| Delete in use | covered | `crates/server/src/tests/accounts.rs::delete_an_account_in_use` |
| Expiring role session | covered | `crates/engine/src/cloud/tests.rs::role_sessions_are_reused_and_refreshed_before_expiry`, `crates/engine/src/cloud/tests.rs::work_longer_than_a_session_fails_before_any_call` |

## control-plane-operations

| Scenario | Status | Verified by |
|---|---|---|
| Small installation | covered | `crates/cli/src/tests/quickstart.rs::the_quickstart_runs_as_written` |
| Second process | covered | `crates/server/src/tests/keys.rs::a_second_server_on_the_same_installation_exits_before_any_work`, `crates/store/src/sqlite/tests.rs::second_owner_is_refused` |
| Database works but key is missing | covered | `crates/server/src/tests/mod.rs::missing_master_key_blocks_readiness_and_mutations` (readiness names the key ID; creating an application and deploying are refused with `503`, and no deployment is recorded) |
| Restore after total server loss | covered | `crates/server/src/tests/restore.rs::backup_and_restore_drill` |
| Unsupported downgrade | covered | `crates/server/src/tests/upgrades.rs::an_older_build_refuses_every_newer_fixture_unchanged`, `crates/store/src/sqlite/tests.rs::newer_schema_is_refused_without_changes` |
| Uninstall with active resources | covered | `crates/server/src/tests/restore.rs::uninstalling_keeps_infrastructure_and_a_backup_resumes_management` (the steps under "Uninstalling" in `docs/operations.md`, with a backup kept: stopping the server and deleting its data directory delete nothing the driver created; restoring the backup and the master key resumes management with the same GUResIDs, and the next deployment converges on the existing object), `crates/server/src/tests/e2e.rs::stopping_and_restarting_the_server_deletes_nothing`, `crates/server/src/tests/restore.rs::backup_and_restore_drill` |
| Concurrent environments | covered | `crates/engine/src/planner/tests.rs::concurrency_is_bounded_across_environments`, `crates/server/src/tests/deploys.rs::running_deployments_are_bounded_and_status_stays_available` |
| Storage exhausted | covered | `crates/engine/src/planner/tests.rs::the_log_stops_at_its_quota_but_keeps_the_outcome`, `crates/engine/src/planner/tests.rs::lost_log_lines_fail_the_deployment`, `crates/server/src/tests/mod.rs::audit_failure_rejects_the_mutation`, `crates/server/src/tests/resources.rs::work_whose_operation_records_cannot_be_stored_is_rejected` (with inserts into `deployments`, then `operations`, failing as on a full disk: the deployment request is refused with `500` and nothing queued, and an accepted deployment hands no resource to a driver and fails) |
| Benchmark under driver load | manual | `just bench` runs the ignored `crates/server/src/tests/benchmark.rs::reference_capacity_benchmark` (asserts p95 thresholds); not in CI; results in `docs/benchmark.md` |
| Diagnose a timeout | covered | `crates/server/src/tests/resources.rs::diagnostics_correlate_a_timed_out_deployment_without_secrets` |
| Release from clean checkout | manual | `.github/workflows/release.yml` on a `v*` tag (PRs touching the release build run its locked-input, test, fixture and checksum steps without attestation); task 14.5 is still open, so no tagged run is recorded |
| Incompatible previous binary | covered | `crates/server/src/tests/keys.rs::an_older_binary_refuses_a_newer_schema_and_names_the_way_out` |
| Clean release build | manual | `.github/workflows/release.yml` + `scripts/release-archive.sh`, `docs/releasing.md` "Verifying a release"; not yet run on a tag (14.5 open) |
| Contributor follows release guidance | manual | `docs/releasing.md` "Release checklist", `CONTRIBUTING.md`, `SECURITY.md` (documentation review; 14.5 open) |

## deployment-safety

| Scenario | Status | Verified by |
|---|---|---|
| Unsupported target | covered | `crates/server/src/tests/plans.rs::a_workload_the_kubernetes_driver_cannot_run_fails_before_anything_runs` (a queue trigger next to a queue and a database: preview and deploy refuse it naming the trigger and driver, and no resource is provisioned) |
| Database replacement | covered | `crates/engine/src/executor/tests.rs::a_replacement_needs_a_permit_for_its_plan`, `crates/server/src/tests/plans.rs::a_refused_driver_plan_shows_in_the_next_preview`, `crates/server/src/tests/plans.rs::a_replacement_found_while_running_needs_a_permit_for_that_plan` (only an update was previewed; the run's replacement is not applied, the deployment fails with `approval_required` naming the database, and its driver plan is recorded against that deployment and shown by the next preview) |
| Inputs become resolvable later | covered | `crates/server/src/tests/plans.rs::a_replacement_found_while_running_needs_a_permit_for_that_plan` (the database's driver input is a DNS resource's output; the DNS resource finishes first and stays tracked with the failed attempt, the database is not mutated, and a permit issued from the next preview lets a new attempt apply the plan) |
| Protected environment | covered | `crates/server/src/tests/plans.rs::destructive_permits_in_a_protected_environment_need_an_administrator` |
| Pre-existing namespace | covered | `crates/drivers/src/k8s/workload_tests.rs::real_adopted_namespace` (a namespace openporch did not create is refused until the definition sets `adopt_namespace: true`; the adopted UID is recorded as not owned and removal keeps the namespace; kind in CI) |
| Developer requests host access | covered | `crates/server/src/tests/plans.rs::a_workload_the_kubernetes_driver_cannot_run_fails_before_anything_runs` (`target.kubernetes.pod.hostNetwork` refused before anything runs), `crates/k8s/src/tests.rs::target_fragments_are_validated` (no field for privileged pods, host mounts or service accounts; unknown fields refused) |
| File escapes the run directory | covered | `crates/drivers/src/opentofu/tests.rs::inputs_are_checked_before_anything_runs`, `crates/drivers/src/opentofu/tests.rs::symlinks_cannot_lead_out_of_a_git_module` |
| Dependency output reveals replacement | covered | `crates/server/src/tests/plans.rs::an_unknown_impact_permit_does_not_cover_a_replacement` (an `unknown`-impact permit bound to the attempt whose driver now plans a replacement is not used for it; the attempt fails and the replacement waits for a permit for that plan) |
| Generation increments after acceptance | covered | `crates/store/src/sqlite_permits/tests.rs::a_bound_permit_authorizes_its_deployment_and_retries` |
| External driver redirects credentials | covered | `crates/drivers/src/http_tests.rs::redirects_are_not_followed_and_credentials_stay_with_the_driver` (301, 302, 303, 307 and 308 to another origin: not followed, nothing reaches that origin, the error redacts echoed secrets and a mutation is uncertain), `crates/engine/src/executor/tests.rs::a_driver_failure_is_redacted` (driver errors are recorded redacted) |

## deployment-sets-and-deltas

| Scenario | Status | Verified by |
|---|---|---|
| Identical content, identical ID | covered | `crates/server/src/tests/sets.rs::identical_content_identical_id`, `crates/core/src/sets.rs::identical_content_identical_id`, `crates/server/src/tests/e2e.rs::a_function_with_a_database_and_a_queue_deploys_and_replays` |
| Patch a variable | covered | `crates/server/src/tests/sets.rs::patch_a_variable`, `crates/core/src/sets.rs::patch_a_variable` |
| Modify a deployed delta | covered | `crates/server/src/tests/sets.rs::deltas_are_mutable_until_deployed` |
| Add to an empty environment | covered | `crates/server/src/tests/sets.rs::add_to_an_empty_environment`, `crates/core/src/sets.rs::add_to_empty_environment` |
| Redeploy unchanged workload | covered | `crates/cli/src/tests/deploys.rs::score_alias_redeploys_and_diffs`, `crates/core/src/sets.rs::workload_delta_adds_updates_or_changes_nothing` |
| Diff last two deployments | covered | `crates/cli/src/tests/deploys.rs::score_alias_redeploys_and_diffs` |

## deployments

| Scenario | Status | Verified by |
|---|---|---|
| Deploy a delta | covered | `crates/server/src/tests/deploys.rs::deploy_a_delta` |
| Stale or concurrent request | covered | `crates/server/src/tests/deploys.rs::stale_or_concurrent_requests_conflict`, `crates/store/src/sqlite/tests.rs::stale_generation_and_running_deployments_conflict_without_changes`, `crates/server/src/tests/resources.rs::a_deployment_while_the_environment_is_being_deleted_conflicts` |
| Lost HTTP response | covered | `crates/server/src/tests/deploys.rs::a_lost_response_is_retried_with_the_same_key`, `crates/store/src/sqlite/tests.rs::idempotent_retry_returns_the_original_deployment` |
| Missing deployer role | covered | `crates/server/src/tests/deploys.rs::deploying_needs_the_deployer_role` |
| Partial success | covered | `crates/server/src/tests/resources.rs::a_database_update_succeeds_and_the_workload_fails`, `crates/server/src/tests/resources.rs::usage_after_a_partial_failure`, `crates/engine/src/planner/tests.rs::one_branch_fails` |
| One branch fails | covered | `crates/engine/src/planner/tests.rs::one_branch_fails` |
| Permanent driver error | covered | `crates/engine/src/planner/tests.rs::permanent_errors_are_not_retried`, `crates/drivers/src/http_tests.rs::protocol_fixtures` (`put-400-validation.json`) |
| Crash after creation | covered | `crates/engine/src/planner/tests/recovery.rs::a_crash_after_creation_is_recovered_by_observation`, `crates/engine/src/planner/tests/recovery.rs::nothing_found_is_provisioned_again_with_the_same_identity`; every commit of a deployment and of a teardown as a crash point, each followed by a restart, recovery and the next run: `crates/engine/src/planner/tests/faults.rs::a_crash_at_any_commit_of_a_deployment_is_recovered`, `crates/engine/src/planner/tests/faults.rs::a_crash_at_any_commit_of_a_teardown_is_recovered` |
| Driver keeps running after timeout | covered | `crates/engine/src/planner/tests.rs::a_timeout_leaves_the_resource_unknown_until_recovered`, `crates/engine/src/planner/tests/recovery.rs::an_operation_still_running_is_left_unknown` |
| Configuration changes during execution | covered | `crates/server/src/tests/resources.rs::edits_during_a_deployment_wait_for_the_next_one` (a definition and a shared value are edited while the deployment's database node is held; the workload node after it gets the accepted inputs, and the next deployment the edited ones), `crates/server/src/tests/deploys.rs::redeploys_replay_the_recorded_snapshot_unless_asked_for_current` |
| Unchanged deployment | covered | `crates/server/src/tests/resources.rs::stable_across_deployments`, `crates/server/src/tests/e2e.rs::a_function_with_a_database_and_a_queue_deploys_and_replays`, `crates/drivers/src/opentofu/tests.rs::opentofu_runs_a_local_module_end_to_end` (second plan has no effects) |
| Recover after a failed deployment | covered | `crates/server/src/tests/resources.rs::recover_after_a_failed_deployment_by_replaying_the_last_success` (after a real failure: a developer without `deployer` is refused, the replay needs a permit for removing what the failed attempt added, and it runs the last success's set and snapshot), `crates/cli/src/tests/deploys.rs::logs_replays_and_stored_deltas` (the CLI command) |
| Artifact no longer exists | covered | `crates/engine/src/planner/tests/workloads.rs::a_missing_artifact_stops_the_deployment_before_anything_runs`, `crates/server/src/tests/e2e.rs::a_deployment_pins_its_versions_and_replay_refuses_missing_inputs` |
| Redacted failure | covered | `crates/engine/src/executor/tests.rs::opentofu_failure_is_redacted_in_the_deployment_log` (ignored, runs in CI), `crates/server/src/tests/resources.rs::read_a_deployments_redacted_log` |
| Retry after generation advanced | covered | `crates/server/src/tests/deploys.rs::a_lost_response_is_retried_with_the_same_key`, `crates/cli/src/tests/deploys.rs::lost_acceptance_response_returns_the_original_deployment` |
| Reading after partial failure | covered | `crates/server/src/tests/resources.rs::a_database_update_succeeds_and_the_workload_fails` (the environment reports `partial` and the failed deployment's graph shows the database provisioned and the workload failed), `crates/server/src/tests/resources.rs::inspect_the_graph_after_a_failed_deployment` |

## drivers

| Scenario | Status | Verified by |
|---|---|---|
| Asynchronous provisioning | covered | `crates/drivers/src/tests.rs::asynchronous_provisioning_polls_get_until_ready`, `crates/drivers/src/http_tests.rs::asynchronous_provisioning_over_http` |
| Cookie round trip | covered | `crates/drivers/src/tests.rs::cookie_round_trip`, `crates/engine/src/executor/tests.rs::the_driver_cookie_survives_between_deployments_sealed` |
| Register an external driver | covered | `crates/server/src/tests/catalog.rs::external_drivers_are_registered`, `crates/server/src/tests/deploys.rs::a_registered_external_driver_provisions_deployed_resources` (a deployment calls the registered target with its token) |
| Static database instance | covered | `crates/drivers/src/tests.rs::echo_returns_driver_inputs` |
| Workload without a runtime | covered | `crates/drivers/src/tests.rs::none_returns_resolved_resource_inputs`, `crates/engine/src/planner/tests/workloads.rs::a_none_workload_stores_its_resolved_document` |
| Deterministic password | covered | `crates/drivers/src/tests.rs::template_keeps_a_generated_password_in_its_cookie` |
| Driver error | covered | `crates/drivers/src/http_tests.rs::protocol_fixtures` (`put-400-validation.json`), `crates/engine/src/planner/tests.rs::permanent_errors_are_not_retried` |
| Hung driver | covered | `crates/drivers/src/tests.rs::a_driver_that_does_not_answer_times_out`, `crates/drivers/src/tests.rs::a_timeout_cancels_drivers_that_can`, `crates/engine/src/planner/tests.rs::a_timeout_leaves_the_resource_unknown_until_recovered` |
| Incompatible cookie upgrade | covered | `crates/server/src/tests/catalog.rs::a_cookie_version_change_is_refused_while_resources_hold_cookies`, `crates/server/src/tests/catalog.rs::external_drivers_are_replaced` (a registration's `cookie_version` is the version it reads, so any change while active resources hold its cookies is refused with their GUResIDs; registration, cookies and recovery metadata are unchanged). Per-call checks: `crates/drivers/src/opentofu/tests.rs::cookies_are_checked_for_compatibility`, `crates/drivers/src/tests.rs::returned_cookies_are_checked` |
| Duplicate put | covered | `crates/drivers/src/http_tests.rs::duplicate_put_recovers_the_same_object` |
| Unobservable timed-out creation | covered | `crates/engine/src/planner/tests/recovery.rs::nothing_found_by_a_driver_that_cannot_recover_waits_for_an_administrator`, `crates/engine/src/planner/tests/recovery.rs::an_unobservable_outcome_waits_for_an_administrator` |
| Conflict after a lost response | covered | `crates/drivers/src/http_tests.rs::protocol_fixtures` (`put-409-conflict.json`, `delete-409.json`: a 409 to a mutation leaves the outcome uncertain), `crates/drivers/src/http_tests.rs::duplicate_put_recovers_the_same_object`; an uncertain outcome is observed before another mutation: `crates/engine/src/planner/tests.rs::a_timeout_leaves_the_resource_unknown_until_recovered`, `crates/engine/src/planner/tests/recovery.rs::a_crash_after_creation_is_recovered_by_observation`; the cookie a conflict returns is kept for that observation: `crates/drivers/src/http_tests.rs::a_failed_mutation_keeps_the_cookie_it_returned`, `crates/engine/src/executor/tests.rs::an_uncertain_update_keeps_the_new_cookie_for_recovery`, `crates/engine/src/executor/tests.rs::an_uncertain_creation_keeps_its_cookie_and_is_still_a_creation` |

## kubernetes-workloads

| Scenario | Status | Verified by |
|---|---|---|
| Cluster reference | deferred | Group 9 |
| EKS cluster | covered | `crates/drivers/src/k8s/tests.rs::eks_clusters_are_described_with_the_account_and_get_a_token` (against a fake EKS API; the token itself: `crates/drivers/src/k8s/tests.rs::eks_tokens_match_known_vectors`). A real EKS cluster joins with `just e2e-eks` (`scripts/e2e-eks.sh`), which has not run yet |
| Namespace per environment | covered | `crates/drivers/src/k8s/workload_tests.rs::real_kubernetes_workload` (a missing namespace is created with openporch's labels and its UID recorded in the driver's cookie), `crates/drivers/src/k8s/workload_tests.rs::real_adopted_namespace` (an existing one needs recorded adoption); kind in CI. The example's `k8s-namespace` template definition: `crates/server/src/tests/e2e.rs::the_example_web_container_deploys_on_kubernetes_from_either_form` (`<app>-<env>`) |
| Function workload on Kubernetes | covered | `crates/server/src/tests/plans.rs::a_workload_the_kubernetes_driver_cannot_run_fails_before_anything_runs`, `crates/k8s/src/tests.rs::function_workloads_fail_preflight` |
| Scheduled container | covered | `crates/k8s/tests/golden.rs::golden_files_are_current` (`nightly.yaml`), `crates/drivers/src/k8s/workload_tests.rs::real_kubernetes_workload` (the CronJob is applied with schedule `0 3 * * *`, unsuspended, ready once applied, and removed with its workload; kind in CI) |
| Render a web workload | covered | `crates/k8s/tests/golden.rs::golden_files_are_current` renders `crates/k8s/tests/golden/web.input.yaml` to `crates/k8s/tests/golden/web.yaml`: a Deployment whose env holds the plain value and a `secretKeyRef`, the Secret, and Service `web` from 80 to 8080 |
| Service account injection | covered | `crates/drivers/src/k8s/workload_tests.rs::real_shared_service_account` (a resource's ServiceAccount is applied and the Deployment's pod template uses it through a `pod` manifest; kind in CI), `crates/drivers/src/k8s/workload_tests.rs::manifests_from_resources_are_planned_and_merged_into_the_pod`, `crates/engine/src/executor/tests.rs::a_workload_receives_its_dependencies_manifests` |
| Crash-looping container | covered | `crates/drivers/src/k8s/workload_tests.rs::real_kubernetes_workload` (a container that exits fails after `deploy.timeout` with the pod's `CrashLoopBackOff` or exit code; kind in CI, with pods), `crates/drivers/src/k8s/workload_tests.rs::pod_status_tells_why_a_container_does_not_run` |
| Remove a workload | covered | `crates/drivers/src/k8s/workload_tests.rs::real_kubernetes_workload` (removal deletes the Deployment, Service and Secret by recorded UID; the Service is pruned with a permit when ports go away; kind in CI), `crates/drivers/src/k8s/workload_tests.rs::pruning_needs_a_permit_for_the_plan` |
| Read status | covered | `crates/server/src/tests/resources.rs::read_status` (the route returns each workload's `replicas: 3, available: 2` as its executor reads them; viewers may read it), `crates/drivers/src/k8s/workload_tests.rs::runtime_status_reports_replicas_and_pod_phases` (a Deployment with 2 of 3 replicas available), `crates/drivers/src/k8s/workload_tests.rs::real_runtime_status` (replica counts and pod phases of a deployed workload; kind in CI), `crates/engine/src/executor/tests.rs::runtime_status_uses_current_secret_outputs` |
| Shared service account | covered | `crates/drivers/src/k8s/workload_tests.rs::real_shared_service_account` (two workloads use one ServiceAccount; removing one keeps it for the other, and it is deleted once the other stops using it; kind in CI) |
| Field conflict | covered | `crates/drivers/src/k8s/workload_tests.rs::real_kubernetes_workload` (another field manager owning `spec.replicas` makes the apply fail with `409` without forcing, and its value stays; kind in CI) |

## oidc-provider

| Scenario | Status | Verified by |
|---|---|---|
| Discovery | covered | `crates/server/src/tests/oidc.rs::discovery_and_jwks_are_public_and_validate_issued_tokens`, `crates/engine/src/oidc/tests.rs::discovery_names_the_issuer_jwks_and_rs256` |
| Key rotation | covered | `crates/server/src/tests/oidc.rs::rotation_signs_with_the_new_key_and_keeps_the_old_one_published_for_its_grace` (the end of the grace period is simulated by moving it into the past), `crates/engine/src/oidc/tests.rs::rotation_signs_with_the_new_key_and_publishes_both_until_the_grace_ends` |
| Role assumption without standing credentials | covered | `crates/server/src/tests/oidc.rs::role_assumption_without_standing_credentials` (an STS fake that verifies the token against the served JWKS and the role's subject condition), `crates/engine/src/cloud/tests.rs::identity_accounts_exchange_issuer_tokens_for_role_sessions`; against real AWS only by the opt-in `real_identity_account_check` |
| Trust scoped to another account | covered | `crates/server/src/tests/oidc.rs::trust_scoped_to_another_account` (STS fake); against real AWS only by the opt-in `real_identity_account_check` |
| Print trust policy | covered | `crates/cli/src/tests.rs::setup_prints_an_aws_identity_trust_policy`, `crates/server/src/tests/oidc.rs::setup_prints_the_trust_policy_scoped_to_the_account` |
| No public URL | covered | `crates/server/src/tests/accounts.rs::identity_accounts_need_a_public_url` |

## opentofu-driver

| Scenario | Status | Verified by |
|---|---|---|
| Inline script | covered | `crates/drivers/src/opentofu/tests.rs::opentofu_runs_a_local_module_end_to_end` (inline `script`, local providers); S3 bucket module against Floci: `examples/modules/s3/tests/bucket.tftest.hcl` |
| Neither source nor script | covered | `crates/server/src/tests/catalog.rs::opentofu_definition_inputs_are_checked_when_written`, `crates/drivers/src/opentofu/tests.rs::inputs_are_checked_before_anything_runs` |
| Table key from params | covered | `crates/drivers/src/opentofu/tests.rs::opentofu_modules_read_the_resource_inputs`, `examples/modules/dynamodb-table/tests/table.tftest.hcl::key_sort_key_and_index` |
| Secret workload variable | covered | `crates/drivers/src/opentofu/tests.rs::secret_resource_inputs_are_moved_out_one_by_one`, `crates/drivers/src/opentofu/tests.rs::a_secret_inside_another_moves_with_it`, `crates/drivers/src/opentofu/tests.rs::the_plain_variable_file_has_no_secret_input` |
| Reserved variable name | covered | `crates/server/src/tests/catalog.rs::opentofu_definition_inputs_are_checked_when_written` |
| Git module with variables | covered | `crates/drivers/src/opentofu/tests.rs::opentofu_a_git_database_module_returns_its_connection_outputs` (a local Git repository's module applied with `instance_class = "db.t4g.micro"` returns `host`, `port`, `name`, `username` and the secret `password`; `terraform_data` and `random_password` stand in for RDS, which is milestone 2), `crates/drivers/src/opentofu/tests.rs::opentofu_applies_a_git_module_and_deletes_the_retained_commit` |
| Default AWS environment | covered | `crates/drivers/src/opentofu/tests.rs::fake_run_exports_the_default_aws_environment`; real: `just e2e-aws` |
| Orchestrator-managed state | covered | `crates/drivers/src/opentofu/tests.rs::opentofu_s3_state_applies_twice` (CI against Floci S3; once against real S3) |
| Sensitive output | covered | `crates/drivers/src/opentofu/tests.rs::opentofu_runs_a_local_module_end_to_end` |
| Environment deleted | covered | Driver destroy and state removal: `crates/drivers/src/opentofu/tests.rs::opentofu_runs_a_local_module_end_to_end`, `crates/drivers/src/opentofu/tests.rs::opentofu_s3_state_applies_twice`; environment teardown: `crates/engine/src/planner/tests/teardown.rs::successful_deletion_goes_in_reverse_dependency_order`; real bucket: `just e2e-aws` |
| Apply fails | covered | `crates/drivers/src/opentofu/tests.rs::opentofu_an_access_denied_apply_reports_the_aws_error_redacted`, `crates/engine/src/executor/tests.rs::opentofu_an_access_denied_apply_is_the_resource_error_with_the_run_log` (the apply fails with the AWS provider's `AccessDenied ... is not authorized to perform` message, printed by a provisioner since CI has no AWS: the resource error carries it and the deployment log holds the whole run, redacted), `crates/drivers/src/opentofu/tests.rs::opentofu_failures_are_reported_redacted` |
| Partial apply writes state | covered | `crates/drivers/src/opentofu/tests.rs::opentofu_a_retry_after_a_partial_apply_keeps_the_first_object` (the apply creates one object and fails creating a second; the retry plans against the same state at the GUResID's path, keeps the first object's ID and creates only the second), `crates/drivers/src/opentofu/tests.rs::a_failed_apply_is_uncertain_and_keeps_what_it_ran`, `crates/drivers/src/opentofu/tests.rs::opentofu_a_timed_out_apply_leaves_usable_state` |
| Missing state | covered | `crates/drivers/src/opentofu/tests.rs::lost_state_needs_recovery`, `crates/drivers/src/opentofu/tests.rs::state_lost_after_an_apply_started_is_never_replaced` |
| Module revision removed upstream | covered | `crates/engine/src/planner/tests.rs::a_removal_whose_retained_version_is_gone_changes_nothing`, `crates/drivers/src/opentofu/tests.rs::opentofu_applies_a_git_module_and_deletes_the_retained_commit`, `crates/drivers/src/opentofu/tests.rs::deleting_a_script_resource_never_fetches_a_newer_source` |
| State and resource accounts differ | covered | `crates/drivers/src/opentofu/tests.rs::s3_state_uses_a_workspace_per_resource_and_its_own_credentials` |

## opentofu-provider

| Scenario | Status | Verified by |
|---|---|---|
| Configure from environment | covered | `provider/internal/provider/provider_test.go::TestConfigureFromEnvironment`, `provider/scripts/smoke.sh` |
| Secret store | covered | `provider/internal/provider/acc_catalog_test.go::TestAccSecretStore` (an `aws-ssm` store beside an `aws-secrets-manager` one; every step ends with a no-op plan) |
| Definition with criteria | covered | `provider/internal/provider/acc_definition_test.go::TestAccResourceDefinitionWithCriteria` |
| Import | covered | `provider/internal/provider/acc_test.go::TestAccImportKeepsTheName`, `provider/internal/provider/acc_test.go::TestAccApplicationAndEnvironment`, `provider/internal/provider/acc_catalog_test.go::TestAccResourceType`, `provider/internal/provider/acc_catalog_test.go::TestAccSecretStore`, `provider/internal/provider/acc_login_test.go::TestAccIdentityProvider` (custom types, secret stores, grants and identity providers) |
| Placeholder escaping | covered | `provider/internal/provider/acc_definition_test.go::TestAccResourceDefinitionWithCriteria` |
| Secret value changed | covered | `provider/internal/provider/acc_catalog_test.go::TestAccValue` |
| Service user token | covered | `provider/internal/provider/acc_identity_test.go::TestAccServiceUserTokenAndRoles` |
| Reviewer looks for a deploy resource | covered | `provider/internal/provider/provider_test.go::TestTheSchemaHasNoDeploymentResource` (no resource, data source, ephemeral resource or action named for deploying; the provider description and `provider/docs/index.md` point to `porch score deploy`) |
| Accidental application removal from HCL | covered | `provider/internal/provider/acc_test.go::TestAccApplicationAndEnvironment` (`destroy_acknowledgements`, `ExpectError`) |

## organization-membership

| Scenario | Status | Verified by |
|---|---|---|
| Last administrator | covered | `crates/server/src/tests/mod.rs::last_administrator_is_kept` |
| Accept by GitHub login | covered | `crates/server/src/tests/mod.rs::accept_invitation_by_github_identity`, `crates/server/src/tests/github.rs::invitations_by_login_resolve_through_github` |
| Expired invitation | covered | `crates/server/src/tests/mod.rs::expired_invitation` |
| Manager invites an administrator | covered | `crates/server/src/tests/mod.rs::manager_delegation_ceiling` |
| CI service user | covered | `crates/server/src/tests/mod.rs::ci_service_user` |
| Removal revokes access | covered | `crates/server/src/tests/mod.rs::removal_revokes_access` |
| Manager removes an administrator | covered | `crates/server/src/tests/mod.rs::manager_delegation_ceiling`, `crates/server/src/tests/mod.rs::managers_remove_any_non_administrator` |
| Manager targets bootstrap | covered | `crates/server/src/tests/mod.rs::manager_delegation_ceiling` |
| Manager creates or promotes an administrator | covered | `crates/server/src/tests/mod.rs::manager_delegation_ceiling` |
| Service user exceeds issuer's authority | covered | `crates/server/src/tests/mod.rs::service_user_beyond_the_issuers_authority` |

## placeholders

| Scenario | Status | Verified by |
|---|---|---|
| Composite string | covered | `crates/core/src/placeholder.rs::composite_string` |
| Unknown root | covered | `crates/core/src/placeholder.rs::unknown_root_names_placeholder_and_location`, `crates/core/src/graph/tests.rs::unknown_types_and_bad_placeholders_fail` |
| Namespace from context | covered | `crates/server/src/tests/e2e.rs::the_example_web_container_deploys_on_kubernetes_from_either_form` (the `k8s-namespace` template `${context.app.id}-${context.env.id}` gives `shop-development`), `crates/core/src/placeholder.rs::context_keys` |
| Cloud account from a config resource | covered | `crates/core/src/placeholder.rs::guresid_and_account`, `crates/engine/src/planner/tests.rs::independent_branches_run_in_parallel` (route's `driver_account` from `${resources.dns.account}`) |
| Policies a workload uses | covered | `crates/engine/src/planner/tests/coprovision.rs::a_workloads_role_lists_the_policies_it_uses`, `crates/core/src/graph/tests.rs::a_selector_depends_on_what_it_lists`, `crates/core/src/placeholder.rs::selectors_list_the_anchors_dependencies`, `crates/core/src/graph/tests.rs::selectors_are_refused_in_provision_params`, `crates/server/src/tests/e2e.rs::the_example_web_container_deploys_on_kubernetes_from_either_form` |
| Whole-value object | covered | `crates/core/src/placeholder.rs::whole_value_keeps_json_type` |
| Secret in a value input | covered | `crates/core/src/placeholder.rs::secret_in_value_input_fails` |
| Shared DNS host in a variable | covered | `crates/core/src/placeholder.rs::shared_dns_host_in_a_variable`, `crates/server/src/tests/e2e.rs::a_shared_dns_name_is_its_own_resource_in_each_environment` (the container variable carries each environment's provisioned host) |
| Composite connection string | covered | `crates/core/src/placeholder.rs::composite_secret_is_kept_unevaluated`, `crates/engine/src/executor/tests.rs::a_secret_in_a_composite_string_is_rendered_only_for_the_driver` |

## rbac

| Scenario | Status | Verified by |
|---|---|---|
| Union of roles | covered | `crates/server/src/tests/mod.rs::union_of_roles_and_hidden_applications`, `crates/server/src/rbac.rs::union_of_roles` |
| Manager creates a definition | covered | `crates/server/src/tests/catalog.rs::definition_over_the_api` |
| Developer edits definitions | covered | `crates/server/src/tests/catalog.rs::definition_over_the_api` |
| Viewer deploys | covered | `crates/server/src/tests/deploys.rs::deploying_needs_the_deployer_role` |
| Org viewer reads secrets | covered | `crates/server/src/tests/catalog.rs::definition_secrets_are_stored_as_references` |
| Developer without deployer | covered | `crates/server/src/tests/deploys.rs::deploying_needs_the_deployer_role`, `crates/server/src/rbac.rs::deployer_gate_names_the_missing_role` |
| Create an application | covered | `crates/server/src/tests/mod.rs::creator_becomes_owner` |
| Hidden application | covered | `crates/server/src/tests/mod.rs::hidden_and_missing_applications_are_404_and_mutations_are_audited`, `crates/server/src/tests/mod.rs::union_of_roles_and_hidden_applications` |
| Known application, forbidden action | covered | `crates/server/src/tests/mod.rs::authentication_and_authorization_on_every_route` |
| Grant through the provider | covered | `provider/internal/provider/acc_identity_test.go::TestAccServiceUserTokenAndRoles` |
| Cross-application deployment reference | covered | `crates/server/src/tests/deploys.rs::cross_application_references_are_hidden` |
| Development user changes production configuration | covered | `crates/server/src/tests/values.rs::development_user_changes_production_configuration` |

## resource-catalog

| Scenario | Status | Verified by |
|---|---|---|
| List types | covered | `crates/server/src/tests/catalog.rs::built_in_types_are_listed_with_schemas`, `crates/core/src/catalog.rs::builtin_type_list` |
| Workload type | covered | `crates/core/src/catalog.rs::workload_type` |
| Postgres outputs | covered | `crates/core/src/catalog.rs::postgres_schema` |
| Create a custom type | covered | `crates/server/src/tests/catalog.rs::custom_types_are_org_prefixed_and_built_ins_are_fixed`, `crates/server/src/tests/catalog.rs::a_workload_requests_a_custom_type_and_it_is_deployed` (a Score workload requests `acme/feature-flags` under `resources`; the preview and deployment build it into the graph, and `sdk_key` is a secret output) |
| Modify a built-in type | covered | `crates/server/src/tests/catalog.rs::custom_types_are_org_prefixed_and_built_ins_are_fixed` |
| Request an undefined class | covered | `crates/core/src/graph/tests.rs::undefined_class_fails_naming_it` |
| Missing required output | covered | `crates/server/src/tests/deploys.rs::a_missing_required_output_fails_the_resource`, `crates/core/src/catalog.rs::output_validation` |
| Catalog schema fixture | covered | `crates/core/src/catalog.rs::published_catalog_fixtures_are_current`, `crates/core/src/catalog.rs::catalog_output_conformance` |

## resource-definitions

| Scenario | Status | Verified by |
|---|---|---|
| Create a definition over the API | covered | `crates/server/src/tests/catalog.rs::definition_over_the_api` |
| Unknown driver | covered | `crates/server/src/tests/catalog.rs::definition_over_the_api` |
| Read a definition with secrets | covered | `crates/server/src/tests/catalog.rs::definition_secrets_are_stored_as_references` |
| External reference | deferred | External store adapters, task 13.2 |
| More specific criterion wins | covered | `crates/core/src/criteria.rs::more_specific_criterion_wins` |
| No match | covered | `crates/core/src/criteria.rs::no_match_names_type_class_id_and_context` |
| Ambiguous match | covered | `crates/core/src/criteria.rs::ties_are_ambiguous_and_name_both` |
| Add a criterion | covered | `crates/server/src/tests/catalog.rs::criteria_are_managed_one_by_one` |
| Policy co-provisioned with a database | covered | `crates/core/src/graph/tests.rs::policy_coprovisioned_with_a_database`, `crates/engine/src/planner/tests/coprovision.rs::a_policy_is_in_place_before_the_workload_that_needs_it` |
| Delete in use | covered | `crates/server/src/tests/catalog.rs::definition_in_use_is_kept` |
| Policy edge required by workload | covered | `crates/engine/src/planner/tests/coprovision.rs::a_policy_is_in_place_before_the_workload_that_needs_it`, `crates/engine/src/planner/tests/coprovision.rs::the_order_workloads_are_added_in_changes_nothing`, `crates/core/src/graph/tests.rs::graph_is_independent_of_definition_order` |

## resource-graph

| Scenario | Status | Verified by |
|---|---|---|
| Workload with a database | covered | `crates/core/src/graph/tests.rs::workload_with_a_database` |
| Kubernetes workload definition adds cluster nodes | covered | `crates/core/src/graph/tests.rs::kubernetes_workload_definition_adds_cluster_nodes`, and without a reference no cluster nodes: `crates/core/src/graph/tests.rs::cluster_definitions_stay_out_of_graphs_that_do_not_reference_them` |
| Cycle | covered | `crates/core/src/graph/tests.rs::cycle_is_reported` |
| Shared DNS per environment | covered | `crates/server/src/tests/e2e.rs::a_shared_dns_name_is_its_own_resource_in_each_environment` |
| Inherit ID | covered | `crates/core/src/graph/tests.rs::workload_with_a_database`, `crates/core/src/placeholder.rs::resource_outputs_inherit_class_and_id` |
| Parallel branches | covered | `crates/core/src/graph/tests.rs::parallel_branches_share_a_layer`, `crates/engine/src/planner/tests.rs::independent_branches_run_in_parallel` |
| Database host reaches the workload | covered | `crates/server/src/tests/e2e.rs::a_function_with_a_database_and_a_queue_deploys_and_replays` (`DB_HOST: db.internal`), `crates/engine/src/planner/tests/workloads.rs::a_none_workload_stores_its_resolved_document` |
| Inspect after deployment | covered | `crates/server/src/tests/resources.rs::inspect_the_graph_after_a_failed_deployment` |
| Conflicting shared table | covered | `crates/core/src/graph/tests.rs::conflicting_shared_table_names_both_paths`, `crates/server/src/tests/resources.rs::conflicting_shared_parameters_provision_nothing` |

## secret-stores-and-references

| Scenario | Status | Verified by |
|---|---|---|
| Register an AWS store | covered | `crates/server/src/tests/accounts.rs::register_an_aws_store` (registration, granted references), `crates/server/src/tests/accounts.rs::a_store_check_reads_a_test_secret_with_the_stores_account` (fake AWS); the signed Secrets Manager and SSM reads run against Floci in CI: `crates/engine/src/cloud/tests.rs::real_secret_read` |
| Change primary | covered | `crates/server/src/tests/accounts.rs::change_primary` (fake AWS: a definition's new secret goes to `prod-sm`, the earlier one keeps its `openporch` reference, account secrets stay built-in), `crates/engine/src/executor/tests.rs::secret_outputs_go_to_an_external_primary_store`; writes run against Floci in CI: `crates/engine/src/cloud/tests.rs::real_secret_read` |
| Pinned version | covered | `crates/store/src/secrets/tests.rs::versions_are_kept_and_pinned` |
| Placeholder in a reference | covered | `crates/server/src/secret_inputs.rs::placeholder_in_reference_is_rejected` |
| Definition with references from two stores | covered | `crates/engine/src/executor/tests.rs::a_definition_reads_secrets_from_two_stores` (one reference in `openporch`, one in a Secrets Manager store read with its cloud account; both reach the driver, neither the log) |
| Inline secret becomes a reference | covered | `crates/server/src/tests/catalog.rs::definition_secrets_are_stored_as_references`, `crates/store/src/secrets/tests.rs::inline_values_become_references` |
| Update creates a version | covered | `crates/server/src/tests/catalog.rs::definition_secrets_are_stored_as_references` |
| Secret output stored as a reference | covered | `crates/engine/src/executor/tests.rs::a_secret_output_is_stored_and_returned_as_a_reference` |
| Store unreachable | covered | `crates/engine/src/executor/tests.rs::an_unreadable_store_fails_the_resource_naming_store_and_reference` (the built-in store's table is made unreadable; the driver is not called), `crates/engine/src/executor/tests.rs::an_unreachable_aws_store_fails_the_resource_naming_store_and_reference` |
| Delete a store in use | covered | `crates/server/src/tests/accounts.rs::delete_a_store_in_use`, `crates/server/src/tests/accounts.rs::delete_a_store_used_by_shared_values` |
| Reference copied between applications | covered | `crates/server/src/tests/secret_use.rs::reference_copied_between_applications` |
| Production reference in development | covered | `crates/server/src/tests/secret_use.rs::production_reference_in_development` |
| Failure leaves a variables file | covered | `crates/drivers/src/opentofu/tests.rs::a_variables_file_left_by_a_crash_is_private_and_removed_once_safe` (a leaked call leaves `secrets.tfvars.json` behind with `tofu` still running: mode `0600` in `0700` directories, kept by a restart while the orphan runs, removed by the next start once it is gone), `crates/server/src/tests/resources.rs::a_restart_removes_a_crashed_runs_variables_file_and_diagnostics_omit_it` (server start removes it; diagnostics hold neither its contents nor its name) |
| Master key unavailable | covered | `crates/server/src/tests/restore.rs::a_restore_after_key_rotation_needs_every_recorded_key` (a backup restored without its keys: readiness names the missing key ID and a deployment is refused), `crates/server/src/tests/mod.rs::missing_master_key_blocks_readiness_and_mutations` |
| Store depends on itself | covered | `crates/server/src/tests/accounts.rs::store_depends_on_itself` |
| Environment secret copied to app values | covered | `crates/server/src/tests/secret_use.rs::environment_secret_copied_to_app_values` |
| Restore after key rotation | covered | `crates/server/src/tests/restore.rs::a_restore_after_key_rotation_needs_every_recorded_key` (the backup records both key IDs; restored with both, each version decrypts; without the retired key, readiness fails naming it, nothing decrypts and no key is generated), `crates/server/src/tests/keys.rs::rotate_the_master_key`, `crates/store/src/secrets/tests.rs::rotation_keeps_old_versions_readable` |

## shared-values

| Scenario | Status | Verified by |
|---|---|---|
| Environment override | covered | `crates/server/src/tests/values.rs::environment_override`, `crates/server/src/tests/e2e.rs::a_function_with_a_database_and_a_queue_deploys_and_replays` |
| Override without base | covered | `crates/server/src/tests/values.rs::override_without_base` |
| Secret in a composite string | covered | `crates/engine/src/planner/tests/workloads.rs::a_secret_in_a_composite_string_stays_an_expression_until_the_executor` (conversion, the accepted graph and the planner's job keep the expression), `crates/engine/src/executor/tests.rs::a_secret_in_a_composite_string_is_rendered_only_for_the_driver` |
| Deployment pins its version | covered | `crates/server/src/tests/e2e.rs::a_deployment_pins_its_versions_and_replay_refuses_missing_inputs` |
| Delete environment | covered | `crates/server/src/tests/values.rs::delete_environment` |

## workload-spec

| Scenario | Status | Verified by |
|---|---|---|
| Function workload | covered | `crates/core/src/workload/tests.rs::function_workload` |
| Both kinds | covered | `crates/core/src/workload/tests.rs::both_kinds_are_rejected` |
| Unknown field | covered | `crates/core/src/workload/tests.rs::unknown_field_is_named` |
| Web container | covered | `crates/core/src/workload/tests.rs::web_container_implies_http_trigger` |
| Zip function | covered | `crates/core/src/workload/tests.rs::deploy_time_artifact_is_required_and_supplied_by_name` |
| Image function | covered | `crates/core/src/workload/tests.rs::image_function`, `crates/cli/src/tests/deploys.rs::an_image_function_is_deployed_with_its_image_from_the_command_line` (a function's image is named `main`: `--image main=<ref>`), `crates/core/src/workload/tests.rs::deploy_time_image_is_required` |
| Queue trigger on a dependency | covered | `crates/core/src/workload/tests.rs::queue_trigger_on_a_dependency`, `crates/core/src/graph/tests.rs::queue_trigger_dependency_is_in_the_graph`, `crates/engine/src/planner/tests/workloads.rs::a_lambda_class_workload_gets_its_resolved_document` |
| Trigger names a missing resource | covered | `crates/core/src/workload/tests.rs::trigger_names_missing_resource` |
| Unsupported trigger for the target | covered | `crates/server/src/tests/plans.rs::a_workload_the_kubernetes_driver_cannot_run_fails_before_anything_runs` (the error names the trigger `inbox` and `openporch/kubernetes`; no dependency is provisioned) |
| Shared resource | covered | `crates/core/src/graph/tests.rs::shared_resource_is_one_node`, `crates/core/src/workload/tests.rs::private_and_shared_dependencies` |
| Connection string | covered | `crates/core/src/workload/tests.rs::connection_string_is_translated_and_marked_secret` |
| Unknown output | covered | `crates/core/src/workload/tests.rs::unknown_output_is_rejected` |
| Pod annotation | covered | `crates/k8s/tests/golden.rs::golden_files_are_current` (`crates/k8s/tests/golden/full.yaml` carries `billing-code: X` on the pod template) |
| Lambda class | covered | `crates/engine/src/planner/tests/workloads.rs::a_lambda_class_workload_gets_its_resolved_document` |
| No workload definition | covered | `crates/engine/src/planner/tests/workloads.rs::a_workload_without_a_definition_names_its_class_and_environment`, `crates/core/src/graph/tests.rs::no_workload_definition_names_workload_class_and_env` |
| Resolved outputs without a runtime | covered | `crates/engine/src/planner/tests/workloads.rs::a_none_workload_stores_its_resolved_document` |
| Plain Score file | covered | `crates/core/src/workload/tests.rs::plain_score_file` |
| Overlay adds a class | covered | `crates/core/src/workload/tests.rs::overlay_adds_class_and_triggers` |
| Override image from CI | covered | `crates/core/src/workload/tests.rs::image_override_wins_over_the_file` |
| Mutable artifact | covered | `crates/server/src/tests/e2e.rs::artifacts_without_a_fixed_identity_are_refused`, `crates/engine/src/executor/tests.rs::artifacts_are_pinned_to_their_current_version_with_the_workloads_account` |

## Totals

275 scenarios: 263 covered, 10 manual, 2 deferred, 0 gaps.
