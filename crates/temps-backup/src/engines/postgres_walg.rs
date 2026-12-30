// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `PostgresWalgEngine`: WAL-G–based backup of an external Postgres service,
//! implemented against `engine_v2::BackupEngine`.
//!
//! ## Flow
//!
//! 1. Validate the external service + S3 source and its archive pin.
//! 2. The node half
//!    (`temps_providers::externalsvc::postgres_walg_backup`): turn
//!    continuous archiving on (or refresh it), `wal-g backup-push $PGDATA`
//!    in the container, read the WAL LSN. WAL-G uploads straight to S3.
//! 3. Read the new backup's WAL-G stop-sentinel to obtain its compressed size.
//! 4. Write the `metadata.json` companion and record the WAL-G identity.
//!
//! The node half is one function. For a service on this host it runs here
//! with this host's Docker; for a service on a worker node, that node's
//! agent runs it with the node's Docker (ADR-099). Everything else, and so
//! every artifact, is the same for both.

use std::sync::Arc;

use async_trait::async_trait;
use sea_orm::{DatabaseConnection, EntityTrait};
use serde_json::{json, Value};
use temps_providers::externalsvc::postgres_walg_backup::{
    self as node_half, ArchiveRecreate, WalgBaseBackup, WalgBaseBackupError, WalgBaseBackupOutcome,
};
use temps_providers::remote_service_client::PostgresWalgBackupResult;
use temps_providers::services::ExternalServiceError;
use tracing::{info, warn};

use super::dispatch::service_container_name;
use super::v2_common;
use super::walg_size::load_backup_size_bytes;
use crate::execution::engine_v2::{BackupContext, BackupEngine, BackupError, BackupOutcome};

pub(crate) const ENGINE_KEY: &str = "postgres_walg";

pub struct PostgresWalgDeps {
    pub db: Arc<DatabaseConnection>,
    pub encryption_service: Arc<temps_core::EncryptionService>,
    /// This host's Docker, for services on this host. `None` on a server
    /// without one (`--profile control-plane`), which backs up only
    /// services on worker nodes.
    pub docker: Option<bollard::Docker>,
    /// Reaches a worker service's node through its agent.
    pub manager: Arc<temps_providers::ExternalServiceManager>,
    /// Derives a worker's S3 credential (ADR-102).
    pub worker_credentials: Arc<temps_providers::worker_s3_scope::WorkerCredentialScoper>,
}

pub struct PostgresWalgEngine {
    deps: Arc<PostgresWalgDeps>,
}

impl PostgresWalgEngine {
    pub fn new(deps: PostgresWalgDeps) -> Self {
        Self {
            deps: Arc::new(deps),
        }
    }
}

#[async_trait]
impl BackupEngine for PostgresWalgEngine {
    fn engine(&self) -> &'static str {
        ENGINE_KEY
    }

    async fn run(&self, ctx: &BackupContext) -> Result<BackupOutcome, BackupError> {
        let backup_id = ctx.backup_id;
        let deps = Arc::clone(&self.deps);

        let service_id = v2_common::require_i32_param(&ctx.params, "service_id")?;
        let s3_source_id = v2_common::require_i32_param(&ctx.params, "s3_source_id")?;

        // ── Load service + S3 source ─────────────────────────────────────────
        let service = temps_entities::external_services::Entity::find_by_id(service_id)
            .one(deps.db.as_ref())
            .await
            .map_err(|e| BackupError::Failed {
                reason: format!("db error loading service {}: {}", service_id, e),
            })?
            .ok_or_else(|| BackupError::PermanentFailure {
                reason: format!("service {} not found", service_id),
            })?;
        let settings = v2_common::open_service_settings(&service, &deps.encryption_service)?;
        let backup_uuid = v2_common::load_backup_uuid(deps.db.as_ref(), backup_id).await?;

        temps_providers::continuous_archive::ensure_continuous_archive_source_pin(
            deps.db.as_ref(),
            &service,
            s3_source_id,
            "WAL-G continuous archiving",
        )
        .await
        .map_err(|e| match e {
            temps_providers::continuous_archive::ContinuousArchiveError::Mismatch(reason) => {
                BackupError::PermanentFailure { reason }
            }
            temps_providers::continuous_archive::ContinuousArchiveError::Database {
                context,
                source,
            } => BackupError::Failed {
                reason: format!("{context}: {source}"),
            },
        })?;

        let s3_source = v2_common::load_s3_source(deps.db.as_ref(), s3_source_id).await?;
        let s3_client = v2_common::build_s3_client(
            &s3_source,
            &deps.encryption_service,
            "postgres-walg-engine",
        )?;
        v2_common::assert_bucket_reachable(&s3_client, &s3_source.bucket_name).await?;

        // WAL-G layout: <bucket_path>/external_services/postgres/<svc>/walg
        let walg_prefix = node_half::walg_prefix(
            &s3_source.bucket_name,
            &s3_source.bucket_path,
            &service.name,
        );
        let s3_list_prefix = node_half::walg_key_prefix(&s3_source.bucket_path, &service.name);

        info!(backup_id, %walg_prefix, "PostgresWalgEngine: starting wal-g backup-push");

        // A manual run records whether its caller confirmed a restart;
        // scheduled runs (no caller to ask) do not set it and may restart.
        let allow_restart = ctx
            .params
            .get("allow_restart")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        // A container created before cluster DNS was enabled cannot resolve
        // the overlay address of a managed store on another node: refuse now
        // with what to do, instead of failing the connection check later
        // with only the endpoint named.
        deps.manager
            .require_cluster_dns_for_backup(&s3_source, &service)
            .await
            .map_err(cluster_dns_refusal)?;

        let outcome = match super::workload_job::worker_node(&service) {
            Some(node_id) => {
                backup_on_worker(
                    &deps,
                    ctx,
                    &service,
                    node_id,
                    s3_source_id,
                    &s3_source.bucket_path,
                    &backup_uuid,
                    allow_restart,
                )
                .await?
            }
            None => {
                backup_on_this_host(
                    &deps,
                    ctx,
                    &service,
                    settings,
                    &s3_source,
                    &backup_uuid,
                    allow_restart,
                )
                .await?
            }
        };
        if outcome.restarted {
            warn!(
                backup_id,
                service_id,
                service = %service.name,
                "PostgresWalgEngine: PostgreSQL was restarted to enable WAL archiving \
                 (archive_mode was off); its data was verified intact before the base backup"
            );
        }

        // ── Compute size ─────────────────────────────────────────────────────
        let size_bytes = match load_backup_size_bytes(
            &s3_client,
            &s3_source.bucket_name,
            &s3_list_prefix,
            &outcome.stdout,
            &outcome.stderr,
            &backup_uuid,
        )
        .await
        {
            Ok(size) => Some(size),
            Err(error) => {
                warn!(backup_id, error = %error, "walg: could not read per-backup size");
                None
            }
        };

        // ── Metadata ─────────────────────────────────────────────────────────
        let metadata_key = format!("{}metadata.json", s3_list_prefix);
        v2_common::write_metadata_companion(
            &s3_client,
            &s3_source.bucket_name,
            &metadata_key,
            ENGINE_KEY,
            "",
            &walg_prefix,
            size_bytes.unwrap_or(0),
            s3_source_id,
            "lz4",
            Some(json!({
                "backup_tool": "wal-g",
                "database_restarted_to_enable_archiving": outcome.restarted,
                "lsn": outcome.lsn.unwrap_or_default(),
                "service": { "id": service_id, "name": service.name },
            })),
        )
        .await?;
        let snapshot = super::walg_size::pushed_snapshot_name(&outcome.stdout, &outcome.stderr)?;
        v2_common::record_snapshot_identity(
            deps.db.as_ref(),
            backup_id,
            &backup_uuid,
            Some(snapshot),
        )
        .await?;

        info!(
            backup_id,
            %walg_prefix,
            ?size_bytes,
            "PostgresWalgEngine: backup complete",
        );

        Ok(BackupOutcome {
            location: walg_prefix,
            size_bytes,
            compression: "lz4".to_string(),
        })
    }
}

/// What the cluster DNS check before a backup failed with. A container
/// without the cluster resolver keeps it until it is recreated, so that
/// refusal is final: a retry would refuse again. Anything else is a failure
/// to run the check itself (a database read, a node that did not answer),
/// which can pass, so the backup is retried.
fn cluster_dns_refusal(error: temps_providers::ExternalServiceError) -> BackupError {
    match error {
        refusal @ temps_providers::ExternalServiceError::ClusterDnsUnavailable { .. } => {
            BackupError::PermanentFailure {
                reason: refusal.to_string(),
            }
        }
        other => BackupError::Failed {
            reason: format!(
                "Could not check whether the service's container resolves the S3 source's \
                 overlay address before the backup: {other}"
            ),
        },
    }
}

/// The node half, here, against this host's Docker.
async fn backup_on_this_host(
    deps: &PostgresWalgDeps,
    ctx: &BackupContext,
    service: &temps_entities::external_services::Model,
    settings: Value,
    s3_source: &temps_entities::s3_sources::Model,
    backup_uuid: &str,
    allow_restart: bool,
) -> Result<WalgBaseBackupOutcome, BackupError> {
    let Some(docker) = deps.docker.clone() else {
        return Err(BackupError::PermanentFailure {
            reason: format!(
                "Service {} ('{}') runs on this server, which has no Docker daemon to run its \
                 WAL-G backup in",
                service.id, service.name
            ),
        });
    };
    let decrypt = |field: &str, value: &str| {
        deps.encryption_service
            .decrypt_string(value)
            .map_err(|e| BackupError::PermanentFailure {
                reason: format!("decrypt {field} of S3 source {}: {e}", s3_source.id),
            })
    };
    // WAL-G runs in the database's container: a managed object store on a
    // worker is reached by its overlay name, not the worker's address.
    let endpoint = deps
        .manager
        .container_s3_endpoint(s3_source, None)
        .await
        .map_err(|error| BackupError::Failed {
            reason: format!(
                "could not work out how service {} ('{}') reaches S3 source {}: {error}",
                service.id, service.name, s3_source.id
            ),
        })?
        .endpoint(s3_source.endpoint.as_deref());
    let s3 = temps_providers::externalsvc::S3Credentials {
        access_key_id: decrypt("access key", &s3_source.access_key_id)?,
        secret_key: decrypt("secret key", &s3_source.secret_key)?,
        session_token: v2_common::decrypt_session_token(s3_source, &deps.encryption_service)?,
        region: s3_source.region.clone(),
        endpoint,
        bucket_name: s3_source.bucket_name.clone(),
        bucket_path: s3_source.bucket_path.clone(),
        force_path_style: s3_source.effective_path_style(true).force_path_style,
    };
    let service_config = temps_providers::externalsvc::ServiceConfig {
        name: service.name.clone(),
        service_type: temps_providers::externalsvc::ServiceType::Postgres,
        version: None,
        parameters: settings,
    };
    node_half::walg_base_backup(
        Arc::new(docker),
        WalgBaseBackup {
            service_id: service.id,
            container_name: service_container_name(service),
            service_config,
            s3,
            backup_uuid: backup_uuid.to_string(),
            allow_restart,
        },
        ArchiveRecreate::Provider,
        &ctx.cancel,
    )
    .await
    .map_err(backup_error)
}

/// The node half, on the worker that runs the service, by its agent.
#[allow(
    clippy::too_many_arguments,
    reason = "one argument per input of the worker's request; a struct would only rename them"
)]
async fn backup_on_worker(
    deps: &PostgresWalgDeps,
    ctx: &BackupContext,
    service: &temps_entities::external_services::Model,
    node_id: i32,
    s3_source_id: i32,
    bucket_path: &str,
    backup_uuid: &str,
    allow_restart: bool,
) -> Result<WalgBaseBackupOutcome, BackupError> {
    // The base backup writes this credential into `walg.env`, where
    // `archive_command` keeps using it: it is the archiving credential,
    // limited to the service's own WAL-G repository and refreshed by the
    // control plane (ADR-102).
    let mint = || {
        super::worker_agent::scoped_container_destination(
            deps.manager.as_ref(),
            &deps.worker_credentials,
            deps.db.as_ref(),
            s3_source_id,
            temps_providers::worker_s3_scope::WorkerS3Grant::archive(
                service.id,
                node_id,
                temps_providers::externalsvc::postgres_walg_backup::walg_key_prefix(
                    bucket_path,
                    &service.name,
                ),
            ),
            "backup",
        )
    };
    let destination = mint().await?;
    // A node already running its maximum of backups and restores is waited
    // for (bounded, within this backup's own runtime limit) instead of
    // failing the backup; a try after a wait gets a credential minted after
    // it.
    let request = crate::node_busy::retry_while_node_busy_with_fresh_credential(
        &crate::node_busy::NodeBusyPolicy::DEFAULT,
        destination,
        mint,
        |destination| {
            deps.manager.walg_backup_worker_postgres(
                service.id,
                destination,
                bucket_path.to_string(),
                backup_uuid.to_string(),
                allow_restart,
            )
        },
        |wait| super::worker_agent::wait_for_node_slot_minting(ctx.backup_id, service.id, wait),
    );
    let result = tokio::select! {
        _ = ctx.cancel.cancelled() => {
            node_backup_runs_on(service, node_id, backup_uuid);
            return Err(BackupError::Cancelled);
        }
        result = request => result?,
    };
    let result = match result {
        Ok(result) => result,
        // The node runs the backup in a task of its own, which a dropped
        // connection or a timeout here does not end: its outcome is asked
        // for under the backup's id. Failing (and so retrying) instead would
        // start another `backup-push` of the same database beside it.
        Err(ExternalServiceError::AgentUnanswered { detail, .. }) => {
            warn!(
                service_id = service.id,
                node_id,
                backup_uuid,
                "The WAL-G backup request to the node went unanswered ({detail}); following the \
                 node's backup until it ends"
            );
            await_worker_backup(
                &BACKUP_OUTCOME_WAIT,
                &ctx.cancel,
                service,
                node_id,
                backup_uuid,
                || {
                    deps.manager
                        .walg_backup_outcome_worker_postgres(service.id, backup_uuid)
                },
            )
            .await
            .inspect_err(|error| {
                if matches!(error, BackupError::Cancelled) {
                    node_backup_runs_on(service, node_id, backup_uuid);
                }
            })?
        }
        Err(e) => {
            return Err(BackupError::Failed {
                reason: format!(
                    "WAL-G backup of service {} ('{}') on node {node_id}: {e}",
                    service.id, service.name
                ),
            })
        }
    };
    worker_outcome(service, node_id, result)
}

/// How a WAL-G backup whose request went unanswered is followed on its node.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BackupOutcomeWait {
    /// Between two asks.
    interval: std::time::Duration,
    /// How long the node may go unanswering before the backup is failed. A
    /// retry then cannot overlap a backup the node still runs: the node
    /// refuses another backup of the service until it ends.
    unreachable_for: std::time::Duration,
}

pub(crate) const BACKUP_OUTCOME_WAIT: BackupOutcomeWait = BackupOutcomeWait {
    interval: std::time::Duration::from_secs(10),
    unreachable_for: std::time::Duration::from_secs(10 * 60),
};

/// Log that a cancelled worker backup runs on to its end on the node: it
/// cannot be stopped there safely (a backup turning archiving on recreates
/// the container, and the upload runs inside it), and the node refuses
/// another backup of the service until it ends.
pub(crate) fn node_backup_runs_on(
    service: &temps_entities::external_services::Model,
    node_id: i32,
    backup_uuid: &str,
) {
    warn!(
        service_id = service.id,
        node_id,
        backup_uuid,
        "WAL-G backup cancelled; the node finishes the base backup it started, and takes no \
         other backup of the service until it ends"
    );
}

/// Ask the node, with `ask`, for the outcome of the WAL-G base backup it
/// runs under `backup_uuid`, until it ends.
///
/// - Running: asked again after `wait.interval`.
/// - Finished: the engine's result, as if the request had been answered.
/// - Ended without an outcome, or unknown to the node (it never received
///   the request, or its agent restarted, which ended it): failed, so the
///   executor may retry; nothing of it runs on the node.
/// - Unanswered for `wait.unreachable_for`: failed. A retry then waits for
///   the node, which refuses another backup of the service while one runs.
///
/// Cancelled: `Err(Cancelled)` at once; the caller says what becomes of the
/// run on the node.
pub(crate) async fn await_worker_backup<Ask, Fut>(
    wait: &BackupOutcomeWait,
    cancel: &tokio_util::sync::CancellationToken,
    service: &temps_entities::external_services::Model,
    node_id: i32,
    backup_uuid: &str,
    mut ask: Ask,
) -> Result<PostgresWalgBackupResult, BackupError>
where
    Ask: FnMut() -> Fut,
    Fut: std::future::Future<
        Output = Result<
            temps_providers::remote_service_client::PostgresWalgBackupProgress,
            ExternalServiceError,
        >,
    >,
{
    use temps_providers::remote_service_client::PostgresWalgBackupProgress;
    let failed = |what: String| BackupError::Failed {
        reason: format!(
            "WAL-G backup {backup_uuid} of service {} ('{}') on node {node_id}: {what}",
            service.id, service.name
        ),
    };
    let mut unanswered_since: Option<std::time::Instant> = None;
    loop {
        let asked = tokio::select! {
            _ = cancel.cancelled() => {
                return Err(BackupError::Cancelled);
            }
            asked = ask() => asked,
        };
        match asked {
            Ok(PostgresWalgBackupProgress::Running) => unanswered_since = None,
            Ok(PostgresWalgBackupProgress::Finished { outcome }) => return Ok(outcome),
            Ok(PostgresWalgBackupProgress::Ended { reason }) => {
                return Err(failed(format!(
                    "ended on the node without an outcome: {reason}"
                )))
            }
            Ok(PostgresWalgBackupProgress::Unknown) => {
                return Err(failed(
                    "the node has no record of it (it never received the request, or its \
                     agent restarted, which ended it)"
                        .to_string(),
                ))
            }
            Err(error) => {
                let since = *unanswered_since.get_or_insert_with(std::time::Instant::now);
                if since.elapsed() >= wait.unreachable_for {
                    return Err(failed(format!(
                        "its outcome could not be read for {} s ({error}); the node takes no \
                         other backup of the service while this one may still run",
                        wait.unreachable_for.as_secs()
                    )));
                }
            }
        }
        tokio::select! {
            _ = cancel.cancelled() => {
                return Err(BackupError::Cancelled);
            }
            _ = tokio::time::sleep(wait.interval) => {}
        }
    }
}

/// A worker's answer, as the outcome or error of the same run here.
pub(crate) fn worker_outcome(
    service: &temps_entities::external_services::Model,
    node_id: i32,
    result: PostgresWalgBackupResult,
) -> Result<WalgBaseBackupOutcome, BackupError> {
    match result {
        PostgresWalgBackupResult::Completed {
            restarted,
            stdout,
            stderr,
            lsn,
        } => Ok(WalgBaseBackupOutcome {
            restarted,
            stdout,
            stderr,
            lsn,
        }),
        PostgresWalgBackupResult::Refused { reason } => Err(BackupError::PermanentFailure {
            reason: format!(
                "WAL-G backup of service {} ('{}') on node {node_id}: {reason}",
                service.id, service.name
            ),
        }),
        PostgresWalgBackupResult::Failed { reason } => Err(BackupError::Failed {
            reason: format!(
                "WAL-G backup of service {} ('{}') on node {node_id}: {reason}",
                service.id, service.name
            ),
        }),
    }
}

/// The node half's error as the executor's: a refusal is final, a
/// cancellation is a cancellation, the rest may succeed on a retry.
pub(crate) fn backup_error(error: WalgBaseBackupError) -> BackupError {
    match error {
        WalgBaseBackupError::Cancelled { .. } => BackupError::Cancelled,
        error if error.is_refusal() => BackupError::PermanentFailure {
            reason: error.to_string(),
        },
        error => BackupError::Failed {
            reason: error.to_string(),
        },
    }
}

pub(crate) struct ExecResult {
    pub(crate) exit_code: i64,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

/// Run `sh -c <cmd>` inside `container_name` with the given env, keeping the
/// last 64 KiB of stdout and stderr. Bails early on cancel. The node half's
/// exec, for the other WAL-G engines on this host.
pub(crate) async fn run_walg_exec(
    docker: &bollard::Docker,
    container_name: &str,
    cmd: &str,
    env: &[String],
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<ExecResult, BackupError> {
    node_half::run_walg_exec(docker, container_name, cmd, env, cancel)
        .await
        .map(ExecResult::from)
        .map_err(exec_error)
}

/// [`run_walg_exec`] for a command that lists the repository, whose output is
/// only of use whole. Also returns whether it was too long to keep whole
/// ([`node_half::WALG_LISTING_BYTES`]).
pub(crate) async fn run_walg_listing(
    docker: &bollard::Docker,
    container_name: &str,
    cmd: &str,
    env: &[String],
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(ExecResult, bool), BackupError> {
    node_half::run_walg_listing(docker, container_name, cmd, env, cancel)
        .await
        .map(|(output, cut)| (output.into(), cut))
        .map_err(exec_error)
}

impl From<node_half::WalgExecOutput> for ExecResult {
    fn from(output: node_half::WalgExecOutput) -> Self {
        Self {
            exit_code: output.exit_code,
            stdout: output.stdout,
            stderr: output.stderr,
        }
    }
}

fn exec_error(error: WalgBaseBackupError) -> BackupError {
    match error {
        WalgBaseBackupError::Exec {
            container,
            operation,
            reason,
        } => BackupError::Failed {
            reason: format!("{operation} on {container}: {reason}"),
        },
        error => backup_error(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_container_without_the_cluster_resolver_fails_the_backup_for_good() {
        let refusal = cluster_dns_refusal(
            temps_providers::ExternalServiceError::ClusterDnsUnavailable {
                service_id: 12,
                name: "orders-db".to_string(),
                endpoint: "http://archive.temps.local:9000".to_string(),
                reason: "Service orders-db on node worker-b was created before cluster DNS was \
                         enabled there. Recreating the container fixes it"
                    .to_string(),
            },
        );
        assert!(refusal.is_permanent(), "a retry would refuse again");
        let message = refusal.to_string();
        assert!(message.contains("Service 12 ('orders-db')"), "{message}");
        assert!(message.contains("on node worker-b"), "{message}");
        assert!(
            message.contains("Recreating the container fixes it"),
            "{message}"
        );
    }

    /// Only the refusal is final. A check that could not run, such as a
    /// database read that failed while resolving the S3 source's endpoint,
    /// is retried like any transient failure, so a brief outage does not
    /// lose a scheduled backup.
    #[test]
    fn a_check_that_could_not_run_is_retried() {
        let failed = cluster_dns_refusal(temps_providers::ExternalServiceError::DatabaseError {
            reason: "connection reset".to_string(),
        });
        assert!(!failed.is_permanent(), "{failed}");
        let message = failed.to_string();
        assert!(message.contains("Could not check"), "{message}");
        assert!(message.contains("connection reset"), "{message}");
    }

    /// A running container to exec in, or `None` if no Docker daemon answers.
    /// The caller removes it with [`remove_exec_container`].
    async fn exec_container(test: &str) -> Option<(bollard::Docker, String)> {
        use bollard::query_parameters::{CreateContainerOptionsBuilder, StartContainerOptions};

        let docker = bollard::Docker::connect_with_local_defaults().ok()?;
        if docker.ping().await.is_err() {
            println!("Docker not available, skipping {test}");
            return None;
        }
        temps_docker_util::pull_image(&docker, temps_docker_util::PullSpec::new("busybox:1.36"))
            .await
            .expect("pull the test image");
        let name = format!("temps-backup-test-{test}-{}", uuid::Uuid::new_v4().simple());
        docker
            .create_container(
                Some(CreateContainerOptionsBuilder::new().name(&name).build()),
                bollard::models::ContainerCreateBody {
                    image: Some("busybox:1.36".to_string()),
                    cmd: Some(vec!["sleep".to_string(), "300".to_string()]),
                    ..Default::default()
                },
            )
            .await
            .expect("create the test container");
        if let Err(error) = docker
            .start_container(&name, None::<StartContainerOptions>)
            .await
        {
            // The panic ends the test before its own cleanup can run.
            remove_exec_container(&docker, &name).await;
            panic!("start the test container {name}: {error}");
        }
        Some((docker, name))
    }

    async fn remove_exec_container(docker: &bollard::Docker, name: &str) {
        let _ = docker
            .remove_container(
                name,
                Some(bollard::query_parameters::RemoveContainerOptions {
                    force: true,
                    v: true,
                    ..Default::default()
                }),
            )
            .await;
    }

    /// A verbose `wal-g` can print gigabytes: each stream keeps its last 64 KiB,
    /// which is where a failure explains itself.
    #[tokio::test]
    async fn run_walg_exec_keeps_the_last_64k_of_each_stream() {
        let Some((docker, name)) = exec_container("walg-cap").await else {
            return;
        };
        let script = "i=0; while [ $i -lt 12000 ]; do echo out-$i; echo err-$i >&2; \
                      i=$((i+1)); done; exit 4";
        let cancel = tokio_util::sync::CancellationToken::new();
        let result = run_walg_exec(&docker, &name, script, &[], &cancel).await;
        remove_exec_container(&docker, &name).await;

        let Ok(output) = result else {
            panic!("exec failed");
        };
        assert_eq!(output.exit_code, 4);
        assert_eq!(output.stdout.len(), 64 * 1024);
        assert!(output.stdout.ends_with("out-11999\n"));
        assert_eq!(output.stderr.len(), 64 * 1024);
        assert!(output.stderr.ends_with("err-11999\n"));
    }

    #[tokio::test]
    async fn run_walg_exec_passes_env_and_returns_on_cancel() {
        let Some((docker, name)) = exec_container("walg-cancel").await else {
            return;
        };
        let live = tokio_util::sync::CancellationToken::new();
        let echoed = run_walg_exec(
            &docker,
            &name,
            "echo \"$WALG_VALUE\"",
            &["WALG_VALUE=from-env".to_string()],
            &live,
        )
        .await;

        let cancel = tokio_util::sync::CancellationToken::new();
        let canceller = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            canceller.cancel();
        });
        let cancelled = run_walg_exec(&docker, &name, "sleep 120", &[], &cancel).await;
        remove_exec_container(&docker, &name).await;

        let Ok(echoed) = echoed else {
            panic!("exec failed");
        };
        assert_eq!(echoed.stdout, "from-env\n");
        assert!(matches!(cancelled, Err(BackupError::Cancelled)));
    }

    #[tokio::test]
    async fn run_walg_exec_on_a_missing_container_says_create() {
        let Some((docker, name)) = exec_container("walg-missing").await else {
            return;
        };
        remove_exec_container(&docker, &name).await;

        let cancel = tokio_util::sync::CancellationToken::new();
        match run_walg_exec(&docker, &name, "true", &[], &cancel).await {
            Err(BackupError::Failed { reason }) => {
                assert!(
                    reason.starts_with(&format!("create exec on {name}: ")),
                    "{reason}"
                );
            }
            _ => panic!("expected a Failed error for a missing container"),
        }
    }

    fn worker_service(node_id: i32) -> temps_entities::external_services::Model {
        temps_entities::external_services::Model {
            id: 8,
            name: "orders".to_string(),
            service_type: "postgres".to_string(),
            topology: "standalone".to_string(),
            status: "running".to_string(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            node_id: Some(node_id),
            version: None,
            slug: None,
            config: None,
            error_message: None,
            health_status: None,
            last_health_check_at: None,
            last_health_error: None,
            consecutive_health_failures: 0,
            health_metadata: None,
            metrics_enabled: false,
            default_backup_provisioned: false,
            container_name: None,
            created_by_user_id: None,
            continuous_archive_s3_source_id: None,
            continuous_archive_pinned_at: None,
            workload_mode: Default::default(),
            log_ingest_lines_per_sec: None,
            log_ingest_kib_per_sec: None,
            healthcheck_interval_secs: None,
            healthcheck_start_interval_secs: None,
            healthcheck_start_period_secs: None,
            healthcheck_timeout_secs: None,
            healthcheck_retries: None,
            claim_token: None,
            claim_heartbeat_at: None,
            requested_members: None,
        }
    }

    /// A worker's answer becomes the same outcome or error the run here
    /// would have produced: a refusal is final, a failure retries.
    #[test]
    fn a_worker_answer_is_the_outcome_of_the_same_run() {
        let service = worker_service(2);
        let completed = worker_outcome(
            &service,
            2,
            PostgresWalgBackupResult::Completed {
                restarted: true,
                stdout: "out".to_string(),
                stderr: "err".to_string(),
                lsn: Some("0/3000060".to_string()),
            },
        );
        assert_eq!(
            completed.ok(),
            Some(WalgBaseBackupOutcome {
                restarted: true,
                stdout: "out".to_string(),
                stderr: "err".to_string(),
                lsn: Some("0/3000060".to_string()),
            })
        );
        let refused = worker_outcome(
            &service,
            2,
            PostgresWalgBackupResult::Refused {
                reason: "not confirmed".to_string(),
            },
        )
        .expect_err("refused");
        assert!(refused.is_permanent(), "{refused:?}");
        assert!(refused.to_string().contains("on node 2"), "{refused}");
        let failed = worker_outcome(
            &service,
            2,
            PostgresWalgBackupResult::Failed {
                reason: "exit 1".to_string(),
            },
        )
        .expect_err("failed");
        assert!(!failed.is_permanent(), "{failed:?}");
    }

    #[test]
    fn only_a_refusal_of_the_node_half_is_final() {
        let not_confirmed = backup_error(WalgBaseBackupError::RestartNotConfirmed {
            service_id: 7,
            service: "app".to_string(),
        });
        assert!(not_confirmed.is_permanent());
        assert!(not_confirmed.to_string().contains("not confirmed"));
        let probe = backup_error(WalgBaseBackupError::RestartProbe {
            service_id: 7,
            service: "app".to_string(),
            reason: "connection refused".to_string(),
        });
        assert!(!probe.is_permanent());
        assert!(probe.to_string().contains("connection refused"));
        assert!(matches!(
            backup_error(WalgBaseBackupError::Cancelled {
                container: "postgres-app".to_string()
            }),
            BackupError::Cancelled
        ));
    }

    const FAST: BackupOutcomeWait = BackupOutcomeWait {
        interval: std::time::Duration::from_millis(5),
        unreachable_for: std::time::Duration::from_millis(60),
    };

    fn worker_postgres() -> temps_entities::external_services::Model {
        worker_service(3)
    }

    fn completed() -> PostgresWalgBackupResult {
        PostgresWalgBackupResult::Completed {
            restarted: false,
            stdout: "Wrote backup with name base_000000010000000000000004".to_string(),
            stderr: String::new(),
            lsn: Some("0/4000100".to_string()),
        }
    }

    /// The node's answers in order, the last one repeated.
    fn answers(
        answers: Vec<
            Result<
                temps_providers::remote_service_client::PostgresWalgBackupProgress,
                ExternalServiceError,
            >,
        >,
    ) -> impl FnMut() -> std::future::Ready<
        Result<
            temps_providers::remote_service_client::PostgresWalgBackupProgress,
            ExternalServiceError,
        >,
    > {
        let answers = std::sync::Mutex::new(std::collections::VecDeque::from(answers));
        move || {
            let mut answers = answers.lock().unwrap();
            let next = if answers.len() > 1 {
                answers.pop_front().unwrap()
            } else {
                match answers.front().unwrap() {
                    Ok(progress) => Ok(progress.clone()),
                    Err(_) => Err(unreachable()),
                }
            };
            std::future::ready(next)
        }
    }

    fn unreachable() -> ExternalServiceError {
        ExternalServiceError::AgentUnanswered {
            node: "worker-3".to_string(),
            route: "/agent/services/postgres/walg-backup/outcome".to_string(),
            detail: "connection refused".to_string(),
        }
    }

    /// The live failure: a dropped connection failed the attempt while the
    /// node's backup ran on, and the retry overlapped it. The attempt now
    /// waits for the node's own outcome, through a node briefly unreachable.
    #[tokio::test]
    async fn an_unanswered_backup_settles_on_the_nodes_outcome() {
        use temps_providers::remote_service_client::PostgresWalgBackupProgress as P;
        let cancel = tokio_util::sync::CancellationToken::new();
        let result = await_worker_backup(
            &FAST,
            &cancel,
            &worker_postgres(),
            3,
            "u-1",
            answers(vec![
                Ok(P::Running),
                Err(unreachable()),
                Ok(P::Running),
                Ok(P::Finished {
                    outcome: completed(),
                }),
            ]),
        )
        .await;
        assert_eq!(result.expect("completed"), completed());
    }

    /// A backup the node never received, or one that ended without an
    /// outcome, fails the attempt (nothing of it runs on the node, so a
    /// retry cannot overlap it); one whose outcome stays unreadable fails
    /// after the bound, saying the node takes no other backup meanwhile.
    #[tokio::test]
    async fn an_unanswered_backup_fails_only_when_nothing_runs_or_the_node_stays_silent() {
        use temps_providers::remote_service_client::PostgresWalgBackupProgress as P;
        let cancel = tokio_util::sync::CancellationToken::new();
        for (answer, expected) in [
            (Ok(P::Unknown), "has no record of it"),
            (
                Ok(P::Ended {
                    reason: "passed its deadline".to_string(),
                }),
                "passed its deadline",
            ),
            (Err(unreachable()), "takes no other backup"),
        ] {
            let error = await_worker_backup(
                &FAST,
                &cancel,
                &worker_postgres(),
                3,
                "u-1",
                answers(vec![answer]),
            )
            .await
            .expect_err("failed");
            assert!(!error.is_permanent(), "{error:?}");
            let message = error.to_string();
            assert!(message.contains(expected), "{message}");
            assert!(
                message.contains("u-1") && message.contains("node 3"),
                "{message}"
            );
        }
    }

    #[tokio::test]
    async fn a_cancelled_wait_returns_cancelled() {
        use temps_providers::remote_service_client::PostgresWalgBackupProgress as P;
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let result = await_worker_backup(
            &FAST,
            &cancel,
            &worker_postgres(),
            3,
            "u-1",
            answers(vec![Ok(P::Running)]),
        )
        .await;
        assert!(matches!(result, Err(BackupError::Cancelled)), "{result:?}");
    }
}
