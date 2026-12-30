// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Service layer for PostgreSQL major-version upgrades.
//!
//! Entry point is `start_major_upgrade`, which validates the request,
//! inserts a `postgres_major_upgrades` row, and spawns the orchestrator.
//! The DB-level partial-unique index on active rows is the authoritative
//! concurrency lock; this service also performs a pre-flight check so
//! the error surfaces as `ConcurrentUpgrade` (409) instead of a raw
//! Postgres unique-violation.

use std::sync::{Arc, OnceLock};

use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, DatabaseBackend, DatabaseConnection,
    EntityTrait, FromQueryResult, QueryFilter, Statement, Value,
};
use temps_core::telemetry::{
    NoopTelemetryReporter, OperationFailureCode, TelemetryEvent, TelemetryEventKind,
    TelemetryReporter,
};
use temps_core::DockerHandle;
use temps_deployment_logs::LogService;
use temps_entities::{external_services, postgres_major_upgrades};
use uuid::Uuid;

use crate::externalsvc::postgres_upgrade::{
    phase, refuse_cluster, status, validate_image_transition, PostgresContainerLifecycle,
    PostgresUpgradeError, PostgresUpgradeOrchestrator, PreUpgradeBackupProvider,
};

fn validate_configured_source_image(
    req: &StartMajorUpgradeRequest,
    configured_image: &str,
) -> Result<(), PostgresUpgradeError> {
    if req.from_image == configured_image {
        return Ok(());
    }
    Err(PostgresUpgradeError::SourceImageMismatch {
        service_id: req.service_id,
        configured_image: configured_image.to_string(),
        expected_image: req.from_image.clone(),
    })
}

/// Pure pre-flight validation for a major upgrade request. Separated so
/// unit tests can exercise the validation surface without a real Docker
/// daemon or DB. Returns the first error encountered.
pub fn validate_start_request(
    req: &StartMajorUpgradeRequest,
    service_type: &str,
) -> Result<(), PostgresUpgradeError> {
    let st = service_type.to_ascii_lowercase();
    if st != "postgres" && st != "postgresql" {
        return Err(PostgresUpgradeError::WrongServiceType {
            service_id: req.service_id,
            service_type: service_type.to_string(),
        });
    }

    validate_image_transition(
        req.service_id,
        &req.from_version,
        &req.to_version,
        &req.from_image,
        &req.to_image,
    )
}

/// Request payload for starting a major-version upgrade.
#[derive(Debug, Clone)]
pub struct StartMajorUpgradeRequest {
    pub service_id: i32,
    pub from_version: String,
    pub to_version: String,
    pub from_image: String,
    pub to_image: String,
    pub created_by: i32,
}

pub struct PostgresUpgradeService {
    db: Arc<DatabaseConnection>,
    docker_handle: Arc<DockerHandle>,
    backup_provider: Arc<dyn PreUpgradeBackupProvider>,
    lifecycle: Arc<dyn PostgresContainerLifecycle>,
    log_service: Arc<LogService>,
    /// Late-bound anonymous telemetry reporter. Set via [`Self::set_telemetry`]
    /// after construction. Falls back to no-op when unset.
    telemetry: OnceLock<Arc<dyn TelemetryReporter>>,
}

impl PostgresUpgradeService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        docker_handle: Arc<DockerHandle>,
        backup_provider: Arc<dyn PreUpgradeBackupProvider>,
        lifecycle: Arc<dyn PostgresContainerLifecycle>,
        log_service: Arc<LogService>,
    ) -> Self {
        Self {
            db,
            docker_handle,
            backup_provider,
            lifecycle,
            log_service,
            telemetry: OnceLock::new(),
        }
    }

    /// Attach a telemetry reporter so orchestrators spawned by this service
    /// can emit anonymous product events on completion.
    pub fn set_telemetry(&self, reporter: Arc<dyn TelemetryReporter>) {
        let _ = self.telemetry.set(reporter);
    }

    fn telemetry(&self) -> Arc<dyn TelemetryReporter> {
        self.telemetry
            .get()
            .cloned()
            .unwrap_or_else(|| Arc::new(NoopTelemetryReporter))
    }

    /// Validate the request, insert the upgrade row, and spawn the
    /// orchestrator. Returns the new row so callers can surface the
    /// upgrade id + log id to the user immediately.
    pub async fn start_major_upgrade(
        &self,
        req: StartMajorUpgradeRequest,
    ) -> Result<postgres_major_upgrades::Model, PostgresUpgradeError> {
        // 1-3. Fetch the service and run the full pre-flight validation.
        let svc = external_services::Entity::find_by_id(req.service_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(PostgresUpgradeError::NotFound {
                upgrade_id: req.service_id,
            })?;
        // First: the answer for a cluster does not depend on where it runs or
        // on what the request names.
        refuse_cluster(&svc)?;
        // The migration creates and removes containers on this server's
        // Docker. A database on a worker node has none here: running it
        // would start an empty server beside the real one.
        if let Some(node_id) = svc.node_id {
            return Err(PostgresUpgradeError::WorkerNodeService {
                service_id: req.service_id,
                node_id,
            });
        }
        // Resolve the Docker daemon before anything is validated or written:
        // a major upgrade always creates/removes containers, so there is no
        // point going further when this process has no daemon at all (e.g.
        // `--profile control-plane`).
        let docker = self.docker_handle.require()?;
        validate_start_request(&req, &svc.service_type)?;
        // Before the configured image is compared: the answer for an imported
        // service is the same whatever image the request names.
        if let Some(container) = self
            .lifecycle
            .imported_container(req.service_id)
            .await
            .map_err(|reason| PostgresUpgradeError::ServiceConfiguration {
                service_id: req.service_id,
                reason,
            })?
        {
            return Err(PostgresUpgradeError::ImportedService {
                service_id: req.service_id,
                container,
            });
        }
        let configured_image =
            self.lifecycle
                .docker_image(req.service_id)
                .await
                .map_err(|reason| PostgresUpgradeError::ServiceConfiguration {
                    service_id: req.service_id,
                    reason,
                })?;
        validate_configured_source_image(&req, &configured_image)?;
        self.lifecycle.check_target_image(&req.to_image).await?;

        // 4. Defensive concurrency check. The partial-unique index is the
        //    real lock; this just turns the race into a typed 409.
        if let Some(existing) = postgres_major_upgrades::Entity::find()
            .filter(postgres_major_upgrades::Column::ServiceId.eq(req.service_id))
            .filter(
                postgres_major_upgrades::Column::Status
                    .eq(status::PENDING)
                    .or(postgres_major_upgrades::Column::Status.eq(status::RUNNING)),
            )
            .one(self.db.as_ref())
            .await?
        {
            return Err(PostgresUpgradeError::ConcurrentUpgrade {
                service_id: req.service_id,
                existing_upgrade_id: existing.id,
                status: existing.status,
            });
        }

        // 5. The migration never runs without a verified backup, and that
        //    backup needs a default S3 source. Refuse here, as a typed 412,
        //    rather than accepting an upgrade that can only fail later.
        self.backup_provider
            .default_s3_source_id(req.service_id)
            .await
            .map_err(|reason| PostgresUpgradeError::PreBackupFailed {
                service_id: req.service_id,
                reason: format!("failed to resolve default S3 source: {}", reason),
            })?
            .ok_or(PostgresUpgradeError::NoDefaultS3Source {
                service_id: req.service_id,
            })?;

        self.refuse_during_replay(req.service_id).await?;

        // 6. Insert the row.
        let log_id = format!("pg-upgrade-{}", Uuid::new_v4());
        let active = postgres_major_upgrades::ActiveModel {
            service_id: Set(req.service_id),
            from_version: Set(req.from_version.clone()),
            to_version: Set(req.to_version.clone()),
            from_image: Set(req.from_image.clone()),
            to_image: Set(req.to_image.clone()),
            status: Set(status::PENDING.to_string()),
            phase: Set(phase::PRE_BACKUP.to_string()),
            log_id: Set(log_id.clone()),
            attempt: Set(1),
            created_by: Set(req.created_by),
            ..Default::default()
        };
        let inserted = active.insert(self.db.as_ref()).await?;

        // 7. Spawn the orchestrator; it owns its own Arc clones so the task
        //    lifetime is independent of this request.
        let orchestrator = PostgresUpgradeOrchestrator::new(
            self.db.clone(),
            docker,
            self.backup_provider.clone(),
            self.lifecycle.clone(),
            self.log_service.clone(),
        );
        orchestrator.set_telemetry(self.telemetry());
        let upgrade_id = inserted.id;
        let log_id_for_err = log_id.clone();
        let log_service = self.log_service.clone();
        let db_for_err = self.db.clone();
        let telemetry = self.telemetry();
        tokio::spawn(async move {
            if let Err(e) = orchestrator.run(upgrade_id).await {
                tracing::error!(
                    upgrade_id,
                    "postgres major upgrade orchestrator failed: {}",
                    e
                );
                let reason = e.to_string();
                let _ = log_service
                    .log_error(&log_id_for_err, format!("orchestrator failed: {}", reason))
                    .await;
                // Don't stamp failed when the error is a cancel request —
                // the cancel handler already wrote `status=cancelled`.
                if !matches!(e, PostgresUpgradeError::CancelRequested { .. }) {
                    Self::mark_failed(
                        &db_for_err,
                        &log_service,
                        telemetry.as_ref(),
                        upgrade_id,
                        &reason,
                        pg_upgrade_failure_code(&e),
                    )
                    .await;
                }
            }
        });

        Ok(inserted)
    }

    /// An upgrade copies the databases as they are, so none starts while the
    /// replay of a dump may be writing into them.
    async fn refuse_during_replay(&self, service_id: i32) -> Result<(), PostgresUpgradeError> {
        match crate::services::replay_that_may_run(self.db.as_ref(), service_id).await? {
            Some(restore_run_id) => Err(PostgresUpgradeError::RestoreMayBeWriting {
                service_id,
                restore_run_id,
            }),
            None => Ok(()),
        }
    }

    /// List the newest upgrade records for one external service. Query
    /// ownership belongs here rather than in the HTTP layer.
    pub async fn list_upgrades_for_service(
        &self,
        service_id: i32,
    ) -> Result<Vec<postgres_major_upgrades::Model>, PostgresUpgradeError> {
        postgres_major_upgrades::Model::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT * FROM postgres_major_upgrades WHERE service_id = $1 ORDER BY created_at DESC LIMIT 50",
            vec![Value::Int(Some(service_id))],
        ))
            .all(self.db.as_ref())
            .await
            .map_err(PostgresUpgradeError::Database)
    }

    /// Load an upgrade and verify it belongs to the requested service. A
    /// mismatch is deliberately indistinguishable from a missing row so an
    /// upgrade id cannot disclose another service's state.
    pub async fn get_upgrade_for_service(
        &self,
        service_id: i32,
        upgrade_id: i32,
    ) -> Result<postgres_major_upgrades::Model, PostgresUpgradeError> {
        let row = postgres_major_upgrades::Entity::find_by_id(upgrade_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(PostgresUpgradeError::NotFound { upgrade_id })?;

        if row.service_id != service_id {
            return Err(PostgresUpgradeError::NotFound { upgrade_id });
        }

        Ok(row)
    }

    /// Read the accumulated log content for an upgrade.
    ///
    /// The orchestrator writes via `LogService::log_info/warning/error` which
    /// route to the structured JSONL backend at `{base}/{log_id}.jsonl`.
    /// `get_log_content` instead targets the legacy plain-text path
    /// `{base}/{log_id}.log`, so calling it here would always return empty.
    /// Render each JSONL entry as a timestamped text line for display.
    /// Missing files surface as an empty string so the UI doesn't have to
    /// special-case a 404.
    pub async fn read_log(
        &self,
        upgrade_id: i32,
        log_id: &str,
    ) -> Result<String, PostgresUpgradeError> {
        match tokio::fs::metadata(self.log_service.base_path()).await {
            Ok(metadata) if !metadata.is_dir() => {
                return Err(PostgresUpgradeError::Log {
                    upgrade_id,
                    reason: format!(
                        "log base path '{}' is not a directory",
                        self.log_service.base_path().display()
                    ),
                });
            }
            Ok(_) => {}
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                // An instance with no log directory yet has no entries.
                return Ok(String::new());
            }
            Err(source) => {
                return Err(PostgresUpgradeError::Log {
                    upgrade_id,
                    reason: source.to_string(),
                });
            }
        }

        let entries = self
            .log_service
            .get_structured_logs(log_id)
            .await
            .map_err(|source| PostgresUpgradeError::Log {
                upgrade_id,
                reason: source.to_string(),
            })?;
        let mut out = String::new();
        for entry in entries {
            let level = match entry.level {
                temps_deployment_logs::LogLevel::Info => "INFO",
                temps_deployment_logs::LogLevel::Success => "OK",
                temps_deployment_logs::LogLevel::Warning => "WARN",
                temps_deployment_logs::LogLevel::Error => "ERROR",
            };
            out.push_str(&format!(
                "{} [{}] {}\n",
                entry.timestamp.format("%Y-%m-%d %H:%M:%S%.3fZ"),
                level,
                entry.message
            ));
        }
        Ok(out)
    }

    /// Retry a failed or cancelled upgrade by resetting status to `pending`
    /// and re-invoking the orchestrator. The `phase` is preserved so the
    /// state machine resumes from where it stopped.
    pub async fn retry_major_upgrade(
        &self,
        upgrade_id: i32,
    ) -> Result<postgres_major_upgrades::Model, PostgresUpgradeError> {
        let row = postgres_major_upgrades::Entity::find_by_id(upgrade_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(PostgresUpgradeError::NotFound { upgrade_id })?;
        // An attempt from before clusters were refused must not go on.
        if let Some(service) = external_services::Entity::find_by_id(row.service_id)
            .one(self.db.as_ref())
            .await?
        {
            refuse_cluster(&service)?;
        }
        let docker = self.docker_handle.require()?;

        if row.status != status::FAILED && row.status != status::CANCELLED {
            return Err(PostgresUpgradeError::InvalidVersionTransition {
                service_id: row.service_id,
                from_version: row.from_version.clone(),
                to_version: row.to_version.clone(),
                reason: format!(
                    "cannot retry an upgrade with status '{}'; only 'failed' or 'cancelled' are retriable",
                    row.status
                ),
            });
        }

        self.refuse_during_replay(row.service_id).await?;

        let attempt = row.attempt + 1;
        let row_id = row.id;
        let log_id = row.log_id.clone();
        let mut active: postgres_major_upgrades::ActiveModel = row.into();
        active.status = Set(status::PENDING.to_string());
        active.attempt = Set(attempt);
        active.error_message = Set(None);
        active.finished_at = Set(None);
        let updated = active.update(self.db.as_ref()).await?;

        let orchestrator = PostgresUpgradeOrchestrator::new(
            self.db.clone(),
            docker,
            self.backup_provider.clone(),
            self.lifecycle.clone(),
            self.log_service.clone(),
        );
        orchestrator.set_telemetry(self.telemetry());
        let log_service = self.log_service.clone();
        let db_for_err = self.db.clone();
        let telemetry = self.telemetry();
        tokio::spawn(async move {
            if let Err(e) = orchestrator.run(row_id).await {
                tracing::error!(upgrade_id = row_id, "retry orchestrator failed: {}", e);
                let reason = e.to_string();
                let _ = log_service
                    .log_error(&log_id, format!("retry orchestrator failed: {}", reason))
                    .await;
                if !matches!(e, PostgresUpgradeError::CancelRequested { .. }) {
                    Self::mark_failed(
                        &db_for_err,
                        &log_service,
                        telemetry.as_ref(),
                        row_id,
                        &reason,
                        pg_upgrade_failure_code(&e),
                    )
                    .await;
                }
            }
        });

        Ok(updated)
    }

    /// Cancel an in-flight upgrade. Flips the row to `cancelled`; the running
    /// orchestrator notices at the next phase boundary and exits cleanly.
    /// Already-terminal rows (completed/failed/cancelled) return
    /// `NotCancellable` so the caller gets a 409 instead of a silent no-op.
    pub async fn cancel_major_upgrade(
        &self,
        upgrade_id: i32,
    ) -> Result<postgres_major_upgrades::Model, PostgresUpgradeError> {
        let row = postgres_major_upgrades::Entity::find_by_id(upgrade_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(PostgresUpgradeError::NotFound { upgrade_id })?;

        if row.status != status::PENDING && row.status != status::RUNNING {
            return Err(PostgresUpgradeError::NotCancellable {
                upgrade_id,
                status: row.status.clone(),
            });
        }

        let log_id = row.log_id.clone();
        let mut active: postgres_major_upgrades::ActiveModel = row.into();
        active.status = Set(status::CANCELLED.to_string());
        active.finished_at = Set(Some(chrono::Utc::now()));
        active.error_message = Set(Some("Cancelled by user".to_string()));
        let updated = active.update(self.db.as_ref()).await?;

        // Best-effort log line so the detail page shows the cancel marker
        // even if the orchestrator has already exited.
        let _ = self
            .log_service
            .log_warning(&log_id, "cancel requested by user")
            .await;

        Ok(updated)
    }

    /// Stamp `status=failed` + `error_message` + `finished_at` when the
    /// orchestrator returns an error. The orchestrator itself only writes
    /// phase/status on happy-path transitions, so a phase that bubbles an
    /// Err (dumper timeout, restore failure, etc.) would otherwise leave
    /// the row stuck at `status=running` forever. Idempotent: skips if the
    /// row is already terminal.
    async fn mark_failed(
        db: &DatabaseConnection,
        log_service: &LogService,
        telemetry: &dyn TelemetryReporter,
        upgrade_id: i32,
        reason: &str,
        failure_code: OperationFailureCode,
    ) {
        let row = match postgres_major_upgrades::Entity::find_by_id(upgrade_id)
            .one(db)
            .await
        {
            Ok(Some(r)) => r,
            Ok(None) => {
                tracing::warn!(upgrade_id, "mark_failed: row not found");
                return;
            }
            Err(e) => {
                tracing::error!(upgrade_id, "mark_failed: load failed: {}", e);
                return;
            }
        };
        if matches!(
            row.status.as_str(),
            status::COMPLETED | status::FAILED | status::CANCELLED | status::ROLLED_BACK
        ) {
            return;
        }
        let log_id = row.log_id.clone();
        // Non-identifying: major versions and the fixed phase label only.
        let event = TelemetryEvent::new(TelemetryEventKind::PgMajorUpgradeFailed)
            .with("from_version", major_version_label(&row.from_version))
            .with("to_version", major_version_label(&row.to_version))
            .with("phase", row.phase.clone())
            .with_failure(failure_code);
        let mut active: postgres_major_upgrades::ActiveModel = row.into();
        active.status = Set(status::FAILED.to_string());
        active.finished_at = Set(Some(chrono::Utc::now()));
        active.error_message = Set(Some(reason.to_string()));
        if let Err(e) = active.update(db).await {
            tracing::error!(upgrade_id, "mark_failed: update failed: {}", e);
        }
        telemetry.report(event);
        let _ = log_service
            .log_error(&log_id, format!("upgrade marked failed: {}", reason))
            .await;
    }

    /// Roll a completed upgrade back to its pre-upgrade PGDATA and old
    /// image. Runs synchronously (vs. the spawn-and-return pattern used by
    /// `start_major_upgrade`) because rollbacks are rare, relatively quick
    /// (a single volume copy + container restart), and the UI benefits from
    /// a blocking 2xx/5xx response.
    pub async fn rollback_major_upgrade(
        &self,
        upgrade_id: i32,
    ) -> Result<postgres_major_upgrades::Model, PostgresUpgradeError> {
        let docker = self.docker_handle.require()?;
        let orchestrator = PostgresUpgradeOrchestrator::new(
            self.db.clone(),
            docker,
            self.backup_provider.clone(),
            self.lifecycle.clone(),
            self.log_service.clone(),
        );
        orchestrator.set_telemetry(self.telemetry());
        orchestrator.rollback(upgrade_id).await
    }

    /// Scheduled-job entry point that expires rollback volumes past the
    /// 7-day retention window. Delegates to the orchestrator so the logic
    /// lives next to the snapshot/restore phases it mirrors.
    pub async fn sweep_expired_rollback_volumes(&self) -> Result<u64, PostgresUpgradeError> {
        let docker = self.docker_handle.require()?;
        let orchestrator = PostgresUpgradeOrchestrator::new(
            self.db.clone(),
            docker,
            self.backup_provider.clone(),
            self.lifecycle.clone(),
            self.log_service.clone(),
        );
        orchestrator.set_telemetry(self.telemetry());
        orchestrator.sweep_expired_rollback_volumes().await
    }

    /// Boot-time recovery: find every upgrade in a non-terminal state and
    /// re-spawn the orchestrator for it. Called from
    /// `BackupPlugin::initialize_plugin_services` so a `temps serve` restart
    /// does not leave upgrades stuck in `running`.
    ///
    /// Each phase is idempotent, so re-running the orchestrator from the
    /// current phase is safe. Returns the number of upgrades resumed.
    pub async fn resume_active_upgrades(&self) -> Result<u64, PostgresUpgradeError> {
        let docker = self.docker_handle.require()?;
        let rows = postgres_major_upgrades::Entity::find()
            .filter(
                postgres_major_upgrades::Column::Status
                    .eq(status::PENDING)
                    .or(postgres_major_upgrades::Column::Status.eq(status::RUNNING)),
            )
            .all(self.db.as_ref())
            .await?;

        let mut resumed: u64 = 0;
        for row in rows {
            let upgrade_id = row.id;
            let log_id = row.log_id.clone();

            // Record the resumption in the upgrade's own log stream so the
            // user sees a clear marker on the detail page.
            let _ = self
                .log_service
                .log_warning(
                    &log_id,
                    format!(
                        "resuming upgrade after server restart (phase='{}', attempt={})",
                        row.phase, row.attempt
                    ),
                )
                .await;

            let orchestrator = PostgresUpgradeOrchestrator::new(
                self.db.clone(),
                docker.clone(),
                self.backup_provider.clone(),
                self.lifecycle.clone(),
                self.log_service.clone(),
            );
            orchestrator.set_telemetry(self.telemetry());
            let log_service = self.log_service.clone();
            let log_id_for_err = log_id.clone();
            let db_for_err = self.db.clone();
            let telemetry = self.telemetry();
            tokio::spawn(async move {
                if let Err(e) = orchestrator.run(upgrade_id).await {
                    tracing::error!(upgrade_id, "resumed orchestrator failed: {}", e);
                    let reason = e.to_string();
                    let _ = log_service
                        .log_error(
                            &log_id_for_err,
                            format!("resumed orchestrator failed: {}", reason),
                        )
                        .await;
                    if !matches!(e, PostgresUpgradeError::CancelRequested { .. }) {
                        Self::mark_failed(
                            &db_for_err,
                            &log_service,
                            telemetry.as_ref(),
                            upgrade_id,
                            &reason,
                            pg_upgrade_failure_code(&e),
                        )
                        .await;
                    }
                }
            });
            resumed += 1;
        }

        tracing::info!(resumed, "resumed in-flight Postgres major upgrades");
        Ok(resumed)
    }
}

/// Fixed telemetry label for a failed major upgrade. Configuration mismatches
/// map directly; phase failures (dump, restore, ...) are classified from the
/// message locally, and the message itself never leaves the instance.
fn pg_upgrade_failure_code(error: &PostgresUpgradeError) -> OperationFailureCode {
    match error {
        PostgresUpgradeError::InvalidVersionTransition { .. }
        | PostgresUpgradeError::OsFamilyMismatch { .. }
        | PostgresUpgradeError::ClusterService { .. } => OperationFailureCode::UnsupportedVersion,
        PostgresUpgradeError::UnsupportedImage { .. }
        | PostgresUpgradeError::SourceImageMismatch { .. }
        | PostgresUpgradeError::WrongServiceType { .. }
        | PostgresUpgradeError::ServiceConfiguration { .. }
        | PostgresUpgradeError::ImportedService { .. }
        | PostgresUpgradeError::SourceRefused(_)
        | PostgresUpgradeError::WorkerNodeService { .. }
        | PostgresUpgradeError::NoDefaultS3Source { .. } => {
            OperationFailureCode::InvalidConfiguration
        }
        PostgresUpgradeError::ConcurrentUpgrade { .. }
        | PostgresUpgradeError::RestoreMayBeWriting { .. } => OperationFailureCode::Conflict,
        PostgresUpgradeError::CancelRequested { .. } => OperationFailureCode::Cancelled,
        other => OperationFailureCode::classify(&other.to_string()),
    }
}

/// Major version as sent in telemetry. Rows are validated as numeric majors
/// on creation, but the label is re-derived here so a row written by any
/// other path can never put free text into an event.
fn major_version_label(raw: &str) -> String {
    raw.trim()
        .parse::<u32>()
        .map(|major| major.to_string())
        .unwrap_or_else(|_| "unknown".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn major_version_label_only_passes_numeric_majors() {
        assert_eq!(major_version_label("17"), "17");
        assert_eq!(major_version_label(" 16 "), "16");
        assert_eq!(major_version_label("16-custom-build"), "unknown");
        assert_eq!(major_version_label(""), "unknown");
    }
    use crate::externalsvc::postgres_upgrade::{
        PostgresConnection, PostgresContainerLifecycle, PreUpgradeBackupProvider,
    };
    use async_trait::async_trait;
    use sea_orm::{DatabaseBackend, MockDatabase};

    struct StubProvider;

    #[async_trait]
    impl PreUpgradeBackupProvider for StubProvider {
        async fn default_s3_source_id(&self, _service_id: i32) -> Result<Option<i32>, String> {
            Ok(Some(1))
        }

        async fn create_pre_upgrade_backup(
            &self,
            _service_id: i32,
            _s3_source_id: i32,
            _created_by: i32,
        ) -> Result<i32, String> {
            Ok(42)
        }
    }

    struct StubLifecycle;

    #[async_trait]
    impl PostgresContainerLifecycle for StubLifecycle {
        async fn check_target_image(
            &self,
            _image: &str,
        ) -> Result<(), temps_core::WorkloadSourceError> {
            Ok(())
        }

        async fn container_name(&self, service_id: i32) -> Result<String, String> {
            Ok(format!("postgres-{service_id}"))
        }

        async fn connection_params(&self, _service_id: i32) -> Result<PostgresConnection, String> {
            Ok(PostgresConnection {
                username: "postgres".to_string(),
                password: "secret".to_string(),
                database: "postgres".to_string(),
                port: "5432".to_string(),
            })
        }

        async fn docker_image(&self, _service_id: i32) -> Result<String, String> {
            Ok("gotempsh/postgres-walg:16-bookworm".to_string())
        }

        async fn stop_and_remove(&self, _service_id: i32) -> Result<(), String> {
            Ok(())
        }

        async fn create_and_start(&self, _service_id: i32, _image: &str) -> Result<(), String> {
            Ok(())
        }

        async fn set_docker_image(&self, _service_id: i32, _image: &str) -> Result<(), String> {
            Ok(())
        }
    }

    fn build_read_service(
        db: Arc<DatabaseConnection>,
        log_base_path: std::path::PathBuf,
    ) -> PostgresUpgradeService {
        PostgresUpgradeService::new(
            db,
            Arc::new(DockerHandle::available(Arc::new(
                bollard::Docker::connect_with_local_defaults()
                    .expect("construct Docker client without contacting daemon"),
            ))),
            Arc::new(StubProvider),
            Arc::new(StubLifecycle),
            Arc::new(LogService::new(log_base_path)),
        )
    }

    /// Build a service backed by a [`DockerHandle::disabled`] handle, the
    /// same shape a `--profile control-plane` process registers. Used to
    /// prove Docker-dependent methods return a typed `DockerUnavailable`
    /// instead of panicking or trying to reach a daemon.
    fn build_no_docker_service(
        db: Arc<DatabaseConnection>,
        log_base_path: std::path::PathBuf,
    ) -> PostgresUpgradeService {
        PostgresUpgradeService::new(
            db,
            Arc::new(DockerHandle::disabled(
                temps_core::PROFILE_CONTROL_PLANE,
                temps_core::CONTROL_PLANE_DOCKER_REASON,
            )),
            Arc::new(StubProvider),
            Arc::new(StubLifecycle),
            Arc::new(LogService::new(log_base_path)),
        )
    }

    fn sample_upgrade(
        id: i32,
        service_id: i32,
        created_at: chrono::DateTime<chrono::Utc>,
    ) -> postgres_major_upgrades::Model {
        postgres_major_upgrades::Model {
            id,
            service_id,
            from_version: "16".to_string(),
            to_version: "17".to_string(),
            from_image: "gotempsh/postgres-walg:16-bookworm".to_string(),
            to_image: "gotempsh/postgres-walg:17-bookworm".to_string(),
            status: status::COMPLETED.to_string(),
            phase: phase::COMPLETED.to_string(),
            pre_upgrade_backup_id: Some(1),
            log_id: format!("upgrade-{id}"),
            rollback_volume_name: None,
            rollback_volume_expires_at: None,
            error_message: None,
            attempt: 1,
            started_at: Some(created_at),
            finished_at: Some(created_at),
            created_by: 1,
            created_at,
        }
    }

    #[tokio::test]
    async fn test_list_upgrades_for_service_orders_newest_and_scopes_query() {
        // Arrange.
        let now = chrono::Utc::now();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![
                    sample_upgrade(2, 7, now),
                    sample_upgrade(1, 7, now - chrono::Duration::hours(1)),
                ]])
                .into_connection(),
        );
        let logs = tempfile::tempdir().expect("create log tempdir");
        let service = build_read_service(db.clone(), logs.path().to_path_buf());

        // Act.
        let upgrades = service
            .list_upgrades_for_service(7)
            .await
            .expect("list upgrades");

        // Assert.
        assert_eq!(
            upgrades.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![2, 1]
        );
        assert!(upgrades.iter().all(|row| row.service_id == 7));
        drop(service);
        let statements = Arc::try_unwrap(db)
            .expect("service dropped, leaving one DB reference")
            .into_transaction_log();
        let sql = format!("{statements:?}");
        assert!(sql.contains("service_id") && sql.contains("ORDER BY"));
        assert!(sql.contains("created_at") && sql.contains("DESC"));
        assert_eq!(
            statements.len(),
            1,
            "list must remain a single scoped query"
        );
    }

    #[tokio::test]
    async fn test_list_upgrades_for_service_database_error_is_typed() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors(vec![sea_orm::DbErr::Custom("list failed".to_string())])
                .into_connection(),
        );
        let logs = tempfile::tempdir().expect("create log tempdir");
        let service = build_read_service(db, logs.path().to_path_buf());

        let error = service
            .list_upgrades_for_service(7)
            .await
            .expect_err("DB failure must remain typed");

        assert!(matches!(error, PostgresUpgradeError::Database(_)));
        assert!(error.to_string().contains("list failed"));
    }

    #[tokio::test]
    async fn test_get_upgrade_for_service_success() {
        let row = sample_upgrade(11, 7, chrono::Utc::now());
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![row.clone()]])
                .into_connection(),
        );
        let logs = tempfile::tempdir().expect("create log tempdir");
        let service = build_read_service(db, logs.path().to_path_buf());

        let found = service
            .get_upgrade_for_service(7, 11)
            .await
            .expect("matching service owns upgrade");

        assert_eq!(found, row);
    }

    #[tokio::test]
    async fn test_get_upgrade_for_service_missing_returns_not_found() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![Vec::<postgres_major_upgrades::Model>::new()])
                .into_connection(),
        );
        let logs = tempfile::tempdir().expect("create log tempdir");
        let service = build_read_service(db, logs.path().to_path_buf());

        let error = service
            .get_upgrade_for_service(7, 404)
            .await
            .expect_err("missing upgrade must be not found");

        assert!(matches!(
            error,
            PostgresUpgradeError::NotFound { upgrade_id: 404 }
        ));
    }

    #[tokio::test]
    async fn test_get_upgrade_for_service_cross_service_is_not_found() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![sample_upgrade(11, 99, chrono::Utc::now())]])
                .into_connection(),
        );
        let logs = tempfile::tempdir().expect("create log tempdir");
        let service = build_read_service(db, logs.path().to_path_buf());

        let error = service
            .get_upgrade_for_service(7, 11)
            .await
            .expect_err("foreign service upgrade must be indistinguishable from missing");

        assert!(matches!(
            error,
            PostgresUpgradeError::NotFound { upgrade_id: 11 }
        ));
    }

    #[tokio::test]
    async fn test_get_upgrade_for_service_database_error_is_typed() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors(vec![sea_orm::DbErr::Custom("get failed".to_string())])
                .into_connection(),
        );
        let logs = tempfile::tempdir().expect("create log tempdir");
        let service = build_read_service(db, logs.path().to_path_buf());

        let error = service
            .get_upgrade_for_service(7, 11)
            .await
            .expect_err("DB failure must remain typed");

        assert!(matches!(error, PostgresUpgradeError::Database(_)));
        assert!(error.to_string().contains("get failed"));
    }

    #[tokio::test]
    async fn test_read_log_io_failure_is_typed() {
        // Arrange: use a regular file as the log base directory, forcing the
        // structured log reader to hit ENOTDIR without relying on permissions.
        let invalid_base = tempfile::NamedTempFile::new().expect("create invalid log base");
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let service = build_read_service(db, invalid_base.path().to_path_buf());

        // Act.
        let error = service
            .read_log(11, "upgrade-11")
            .await
            .expect_err("log IO failure must remain typed");

        // Assert.
        assert!(matches!(
            error,
            PostgresUpgradeError::Log { upgrade_id: 11, .. }
        ));
    }

    #[test]
    fn request_struct_basic_fields() {
        // Smoke: ensure the request struct compiles and fields are settable.
        let req = StartMajorUpgradeRequest {
            service_id: 1,
            from_version: "16".into(),
            to_version: "17".into(),
            from_image: "gotempsh/postgres-walg:16-bookworm".into(),
            to_image: "gotempsh/postgres-walg:17-bookworm".into(),
            created_by: 1,
        };
        assert_eq!(req.from_version, "16");
        assert_eq!(req.to_version, "17");
    }

    #[test]
    fn stub_provider_is_object_safe() {
        let _: Arc<dyn PreUpgradeBackupProvider> = Arc::new(StubProvider);
    }

    fn sample_request() -> StartMajorUpgradeRequest {
        StartMajorUpgradeRequest {
            service_id: 7,
            from_version: "16".into(),
            to_version: "17".into(),
            from_image: "gotempsh/postgres-walg:16-bookworm".into(),
            to_image: "gotempsh/postgres-walg:17-bookworm".into(),
            created_by: 1,
        }
    }

    #[test]
    fn validate_rejects_non_postgres_service() {
        let req = sample_request();
        let err = validate_start_request(&req, "redis")
            .expect_err("redis service type should be rejected");
        assert!(matches!(
            err,
            PostgresUpgradeError::WrongServiceType { service_id: 7, .. }
        ));
    }

    #[test]
    fn validate_rejects_unreviewed_image() {
        let mut req = sample_request();
        req.from_image = "postgres:16-alpine".into();
        let err = validate_start_request(&req, "postgres")
            .expect_err("an unreviewed source image must be rejected");
        assert!(matches!(
            err,
            PostgresUpgradeError::UnsupportedImage { service_id: 7, .. }
        ));
    }

    #[test]
    fn validate_rejects_downgrade() {
        let mut req = sample_request();
        req.from_version = "17".into();
        req.to_version = "16".into();
        req.from_image = "gotempsh/postgres-walg:17-bookworm".into();
        req.to_image = "gotempsh/postgres-walg:16-bookworm".into();
        let err = validate_start_request(&req, "postgres").expect_err("downgrade must be rejected");
        assert!(matches!(
            err,
            PostgresUpgradeError::InvalidVersionTransition { service_id: 7, .. }
        ));
    }

    #[test]
    fn validate_rejects_same_version() {
        let mut req = sample_request();
        req.to_version = "16".into();
        req.to_image = "gotempsh/postgres-walg:16-bookworm".into();
        let err =
            validate_start_request(&req, "postgres").expect_err("same-version must be rejected");
        assert!(matches!(
            err,
            PostgresUpgradeError::InvalidVersionTransition { .. }
        ));
    }

    #[test]
    fn validate_accepts_normal_upgrade() {
        let req = sample_request();
        validate_start_request(&req, "postgres").expect("16->17 bookworm should pass");
        validate_start_request(&req, "postgresql")
            .expect("postgresql service_type should also pass");
    }

    #[test]
    fn validate_rejects_unreviewed_repo_upgrade() {
        let mut req = sample_request();
        req.from_image = "gotempsh/postgres-ha:16-bookworm".into();
        req.to_image = "gotempsh/postgres-ha:17-bookworm".into();
        assert!(matches!(
            validate_start_request(&req, "postgres"),
            Err(PostgresUpgradeError::UnsupportedImage { .. })
        ));
    }

    #[test]
    fn validate_rejects_image_version_mismatch() {
        let mut req = sample_request();
        req.to_version = "18".into();
        let err = validate_start_request(&req, "postgres")
            .expect_err("declared version must agree with the reviewed image tag");
        assert!(matches!(
            err,
            PostgresUpgradeError::InvalidVersionTransition { .. }
        ));
    }

    #[test]
    fn validate_rejects_source_image_different_from_service_config() {
        let req = sample_request();
        let err = validate_configured_source_image(&req, "gotempsh/postgres-walg:15-bookworm")
            .expect_err("upgrade source must match the current service image");
        assert!(matches!(
            err,
            PostgresUpgradeError::SourceImageMismatch { service_id: 7, .. }
        ));
    }

    #[tokio::test]
    async fn test_start_major_upgrade_without_docker_returns_typed_error() {
        // Arrange: a `control-plane`-shaped service — no Docker daemon in
        // this process — and a MockDatabase that answers only the service
        // lookup, proving the Docker check happens before anything else is
        // read or written.
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![postgres_row(None, None)]])
                .into_connection(),
        );
        let logs = tempfile::tempdir().expect("create log tempdir");
        let service = build_no_docker_service(db.clone(), logs.path().to_path_buf());

        // Act.
        let error = service
            .start_major_upgrade(sample_request())
            .await
            .expect_err("a process with no Docker daemon cannot start a major upgrade");

        // Assert.
        assert!(matches!(error, PostgresUpgradeError::DockerUnavailable(_)));
        let rendered = error.to_string();
        assert!(rendered.contains("control-plane"), "{rendered}");
        assert!(rendered.contains("temps join"), "{rendered}");

        drop(service);
        let statements = Arc::try_unwrap(db)
            .expect("service dropped, leaving one DB reference")
            .into_transaction_log();
        assert_eq!(
            statements.len(),
            1,
            "Docker unavailability must be caught right after the service lookup: {statements:?}"
        );
    }

    /// Service 7, a standalone PostgreSQL 16, on `node_id` (the control plane
    /// when `None`), imported from `container_name` when one is given.
    fn postgres_row(
        node_id: Option<i32>,
        container_name: Option<&str>,
    ) -> temps_entities::external_services::Model {
        temps_entities::external_services::Model {
            id: 7,
            name: "app-postgres".to_string(),
            service_type: "postgres".to_string(),
            version: Some("16".to_string()),
            status: "running".to_string(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            slug: Some("app-postgres".to_string()),
            config: None,
            node_id,
            topology: "standalone".to_string(),
            error_message: None,
            health_status: None,
            last_health_check_at: None,
            last_health_error: None,
            consecutive_health_failures: 0,
            health_metadata: None,
            metrics_enabled: false,
            default_backup_provisioned: false,
            container_name: container_name.map(str::to_string),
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

    struct ImportedLifecycle;

    #[async_trait]
    impl PostgresContainerLifecycle for ImportedLifecycle {
        async fn check_target_image(
            &self,
            _image: &str,
        ) -> Result<(), temps_core::WorkloadSourceError> {
            Ok(())
        }

        async fn container_name(&self, service_id: i32) -> Result<String, String> {
            StubLifecycle.container_name(service_id).await
        }

        async fn connection_params(&self, service_id: i32) -> Result<PostgresConnection, String> {
            StubLifecycle.connection_params(service_id).await
        }

        async fn docker_image(&self, service_id: i32) -> Result<String, String> {
            StubLifecycle.docker_image(service_id).await
        }

        async fn imported_container(&self, _service_id: i32) -> Result<Option<String>, String> {
            Ok(Some("operator-postgres".to_string()))
        }

        async fn stop_and_remove(&self, service_id: i32) -> Result<(), String> {
            panic!("imported service {service_id} must never be stopped or removed")
        }

        async fn create_and_start(&self, service_id: i32, _image: &str) -> Result<(), String> {
            panic!("imported service {service_id} must never get a new container")
        }

        async fn set_docker_image(&self, service_id: i32, _image: &str) -> Result<(), String> {
            panic!("imported service {service_id} must keep its stored image")
        }
    }

    /// A service on the new image, whose container must not be touched.
    struct UpgradedLifecycle;

    #[async_trait]
    impl PostgresContainerLifecycle for UpgradedLifecycle {
        async fn check_target_image(
            &self,
            _image: &str,
        ) -> Result<(), temps_core::WorkloadSourceError> {
            Ok(())
        }

        async fn container_name(&self, service_id: i32) -> Result<String, String> {
            StubLifecycle.container_name(service_id).await
        }

        async fn connection_params(&self, service_id: i32) -> Result<PostgresConnection, String> {
            StubLifecycle.connection_params(service_id).await
        }

        async fn docker_image(&self, _service_id: i32) -> Result<String, String> {
            Ok("gotempsh/postgres-walg:17-bookworm".to_string())
        }

        async fn stop_and_remove(&self, service_id: i32) -> Result<(), String> {
            panic!("service {service_id} must keep running")
        }

        async fn create_and_start(&self, service_id: i32, _image: &str) -> Result<(), String> {
            panic!("service {service_id} must not get a new container")
        }

        async fn set_docker_image(&self, service_id: i32, _image: &str) -> Result<(), String> {
            panic!("service {service_id} must keep its stored image")
        }
    }

    /// A rollback deletes the live volume and copies the old one back with a
    /// helper container. Without the helper's image it must not begin.
    #[tokio::test]
    async fn a_rollback_without_its_helper_image_leaves_the_database_running() {
        use temps_docker_capture::{FakeDocker, Method};

        let fake = FakeDocker::start().await.expect("fake Docker");
        fake.respond(
            Method::POST,
            "/images/create",
            404,
            serde_json::json!({ "message": "manifest unknown" }),
        );
        let now = chrono::Utc::now();
        let row = postgres_major_upgrades::Model {
            rollback_volume_name: Some("postgres-7_data_rollback_3".to_string()),
            rollback_volume_expires_at: Some(now + chrono::Duration::days(1)),
            ..sample_upgrade(3, 7, now)
        };
        // Only the lookup of the upgrade: a status write would fail the mock.
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![row]])
                .into_connection(),
        );
        let logs = tempfile::tempdir().expect("create log tempdir");
        let service = PostgresUpgradeService::new(
            db,
            Arc::new(DockerHandle::available(Arc::new(fake.docker()))),
            Arc::new(StubProvider),
            Arc::new(UpgradedLifecycle),
            Arc::new(LogService::new(logs.path().to_path_buf())),
        );

        let error = service
            .rollback_major_upgrade(3)
            .await
            .expect_err("there is no helper to copy the data back with");

        assert!(
            matches!(&error, PostgresUpgradeError::Docker { upgrade_id: 3, reason }
                if reason.contains("busybox")),
            "{error}"
        );
        let other_requests: Vec<_> = fake
            .calls()
            .into_iter()
            .map(|call| format!("{} {}", call.method, call.path))
            .filter(|call| !call.contains("/images/"))
            .collect();
        assert_eq!(other_requests, Vec::<String>::new());
    }

    /// The saved volume expires while the helper is downloaded, and the hourly
    /// sweep removes it. Going on would replace the live volume with nothing.
    #[tokio::test]
    async fn a_rollback_whose_saved_volume_is_swept_meanwhile_is_refused() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("fake Docker");
        let now = chrono::Utc::now();
        let saved = postgres_major_upgrades::Model {
            rollback_volume_name: Some("postgres-7_data_rollback_3".to_string()),
            rollback_volume_expires_at: Some(now + chrono::Duration::days(1)),
            ..sample_upgrade(3, 7, now)
        };
        let swept = postgres_major_upgrades::Model {
            rollback_volume_name: None,
            rollback_volume_expires_at: None,
            ..saved.clone()
        };
        // Before and after the download; a status write would fail the mock.
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![saved], vec![swept]])
                .into_connection(),
        );
        let logs = tempfile::tempdir().expect("create log tempdir");
        let service = PostgresUpgradeService::new(
            db,
            Arc::new(DockerHandle::available(Arc::new(fake.docker()))),
            Arc::new(StubProvider),
            Arc::new(UpgradedLifecycle),
            Arc::new(LogService::new(logs.path().to_path_buf())),
        );

        let error = service
            .rollback_major_upgrade(3)
            .await
            .expect_err("there is nothing left to roll back to");

        assert!(
            matches!(&error, PostgresUpgradeError::NotRollbackable { upgrade_id: 3, reason }
                if reason.contains("already been cleared")),
            "{error}"
        );
        assert!(
            fake.calls()
                .iter()
                .any(|call| call.path.contains("/images/")),
            "the download came first"
        );
    }

    /// The major-upgrade route works on the derived container too, so it
    /// refuses an imported service before inserting a row or starting a task.
    #[tokio::test]
    async fn test_start_major_upgrade_refuses_imported_service_before_insert() {
        let service_row = postgres_row(None, Some("operator-postgres"));
        // Only the service lookup: a further query would fail the mock.
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![service_row]])
                .into_connection(),
        );
        let logs = tempfile::tempdir().expect("create log tempdir");
        let service = PostgresUpgradeService::new(
            db.clone(),
            Arc::new(DockerHandle::available(Arc::new(
                bollard::Docker::connect_with_http(
                    "http://127.0.0.1:1",
                    1,
                    bollard::API_DEFAULT_VERSION,
                )
                .expect("a lazily connecting client"),
            ))),
            Arc::new(StubProvider),
            Arc::new(ImportedLifecycle),
            Arc::new(LogService::new(logs.path().to_path_buf())),
        );

        let error = service
            .start_major_upgrade(sample_request())
            .await
            .expect_err("an imported service must not enter the migration");

        assert!(
            matches!(
                &error,
                PostgresUpgradeError::ImportedService { service_id: 7, container }
                    if container == "operator-postgres"
            ),
            "{error}"
        );
        assert_eq!(
            temps_core::problemdetails::Problem::from(error)
                .status_code
                .as_u16(),
            409
        );
    }

    /// The new image is asked about before anything is written: this mock
    /// answers the lookup of the service and nothing else.
    #[tokio::test]
    async fn an_upgrade_to_an_image_a_plugin_refuses_writes_nothing() {
        struct RefusesImage;

        #[async_trait]
        impl PostgresContainerLifecycle for RefusesImage {
            async fn check_target_image(
                &self,
                image: &str,
            ) -> Result<(), temps_core::WorkloadSourceError> {
                Err(temps_core::WorkloadSourceError::Refused {
                    reason: format!("{image} is not approved"),
                })
            }
            async fn container_name(&self, service_id: i32) -> Result<String, String> {
                StubLifecycle.container_name(service_id).await
            }
            async fn connection_params(
                &self,
                service_id: i32,
            ) -> Result<PostgresConnection, String> {
                StubLifecycle.connection_params(service_id).await
            }
            async fn docker_image(&self, service_id: i32) -> Result<String, String> {
                StubLifecycle.docker_image(service_id).await
            }
            async fn stop_and_remove(&self, service_id: i32) -> Result<(), String> {
                panic!("service {service_id} must keep its container")
            }
            async fn create_and_start(&self, service_id: i32, _: &str) -> Result<(), String> {
                panic!("service {service_id} must not get a new container")
            }
            async fn set_docker_image(&self, service_id: i32, _: &str) -> Result<(), String> {
                panic!("service {service_id} must keep its image")
            }
        }

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![postgres_row(None, None)]])
                .into_connection(),
        );
        let logs = tempfile::tempdir().expect("create log tempdir");
        let service = PostgresUpgradeService::new(
            db,
            Arc::new(DockerHandle::available(Arc::new(
                bollard::Docker::connect_with_local_defaults()
                    .expect("construct Docker client without contacting daemon"),
            ))),
            Arc::new(StubProvider),
            Arc::new(RefusesImage),
            Arc::new(LogService::new(logs.path().to_path_buf())),
        );
        let error = service
            .start_major_upgrade(sample_request())
            .await
            .expect_err("the image must be refused");
        assert!(
            matches!(&error, PostgresUpgradeError::SourceRefused(refusal)
                if refusal.to_string() == "gotempsh/postgres-walg:17-bookworm is not approved"),
            "{error}"
        );
        assert_eq!(
            temps_core::problemdetails::Problem::from(error)
                .status_code
                .as_u16(),
            422
        );
    }

    /// It would copy databases a restore may still be writing into.
    #[tokio::test]
    async fn no_major_upgrade_starts_while_the_end_of_a_restore_is_unknown() {
        let now = chrono::Utc::now();
        let restore: temps_entities::restore_runs::Model =
            serde_json::from_value(serde_json::json!({
                "id": 9, "source_service_id": 7, "mode": "in_place", "status": "failed",
                "phase": "restore", "parameter_overrides": {}, "log_id": "log", "attempt": 1,
                "created_by": 1, "created_at": now, "updated_at": now, "login_rules": "removed",
            }))
            .expect("a restore run");
        let failed = postgres_major_upgrades::Model {
            status: status::FAILED.to_string(),
            ..sample_upgrade(31, 7, now)
        };
        let logs = tempfile::tempdir().expect("create log tempdir");
        for retried in [false, true] {
            let db = MockDatabase::new(DatabaseBackend::Postgres);
            let db = if retried {
                db.append_query_results(vec![vec![failed.clone()]])
                    .append_query_results(vec![vec![postgres_row(None, None)]])
            } else {
                db.append_query_results(vec![vec![postgres_row(None, None)]])
                    .append_query_results(vec![Vec::<postgres_major_upgrades::Model>::new()])
            };
            // Nothing can be written: a further query would fail the mock.
            let db = Arc::new(
                db.append_query_results(vec![vec![restore.clone()]])
                    .into_connection(),
            );
            let service = build_read_service(db, logs.path().to_path_buf());
            let result = if retried {
                service.retry_major_upgrade(31).await
            } else {
                service.start_major_upgrade(sample_request()).await
            };
            let error = result.expect_err("a restore may still be writing");
            assert!(
                matches!(
                    error,
                    PostgresUpgradeError::RestoreMayBeWriting {
                        service_id: 7,
                        restore_run_id: 9
                    }
                ),
                "retried {retried}: {error}"
            );
        }
    }

    /// A database on a worker node has no container on this server's
    /// Docker: the migration would start an empty server here. Refused
    /// before Docker is asked for, so a control-plane profile names the node
    /// rather than the missing daemon, and nothing is written.
    #[tokio::test]
    async fn test_start_major_upgrade_refuses_a_worker_service_naming_its_node() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![postgres_row(Some(3), None)]])
                .into_connection(),
        );
        let logs = tempfile::tempdir().expect("create log tempdir");
        let service = build_no_docker_service(db.clone(), logs.path().to_path_buf());

        let error = service
            .start_major_upgrade(sample_request())
            .await
            .expect_err("a worker service must not be migrated on this server");

        assert!(
            matches!(
                error,
                PostgresUpgradeError::WorkerNodeService {
                    service_id: 7,
                    node_id: 3
                }
            ),
            "{error}"
        );
        let rendered = error.to_string();
        assert!(rendered.contains("worker node 3"), "{rendered}");
        assert!(rendered.contains("Nothing was changed"), "{rendered}");
        assert_eq!(
            temps_core::problemdetails::Problem::from(error)
                .status_code
                .as_u16(),
            409
        );
        drop(service);
        let statements = Arc::try_unwrap(db)
            .expect("service dropped, leaving one DB reference")
            .into_transaction_log();
        assert_eq!(
            statements.len(),
            1,
            "only the service lookup: {statements:?}"
        );
    }

    /// Nothing of a cluster may be asked for, backed up, stopped or replaced.
    struct UntouchedCluster;

    #[async_trait]
    impl PreUpgradeBackupProvider for UntouchedCluster {
        async fn default_s3_source_id(&self, service_id: i32) -> Result<Option<i32>, String> {
            panic!("no backup of cluster {service_id} may be prepared")
        }
        async fn create_pre_upgrade_backup(
            &self,
            service_id: i32,
            _: i32,
            _: i32,
        ) -> Result<i32, String> {
            panic!("cluster {service_id} must not be backed up")
        }
    }

    #[async_trait]
    impl PostgresContainerLifecycle for UntouchedCluster {
        async fn check_target_image(
            &self,
            image: &str,
        ) -> Result<(), temps_core::WorkloadSourceError> {
            panic!("{image} must not be asked about")
        }
        async fn container_name(&self, service_id: i32) -> Result<String, String> {
            panic!("cluster {service_id} has no container of its own")
        }
        async fn connection_params(&self, service_id: i32) -> Result<PostgresConnection, String> {
            panic!("cluster {service_id} must not be connected to")
        }
        async fn docker_image(&self, service_id: i32) -> Result<String, String> {
            panic!("the image of cluster {service_id} does not matter")
        }
        async fn stop_and_remove(&self, service_id: i32) -> Result<(), String> {
            panic!("cluster {service_id} must keep running")
        }
        async fn create_and_start(&self, service_id: i32, _: &str) -> Result<(), String> {
            panic!("cluster {service_id} must not get a container")
        }
        async fn set_docker_image(&self, service_id: i32, _: &str) -> Result<(), String> {
            panic!("cluster {service_id} must keep its image")
        }
    }

    fn untouched_cluster_service(
        db: &Arc<DatabaseConnection>,
        logs: &tempfile::TempDir,
    ) -> PostgresUpgradeService {
        PostgresUpgradeService::new(
            db.clone(),
            Arc::new(DockerHandle::available(Arc::new(
                bollard::Docker::connect_with_http(
                    "http://127.0.0.1:1",
                    1,
                    bollard::API_DEFAULT_VERSION,
                )
                .expect("a lazily connecting client"),
            ))),
            Arc::new(UntouchedCluster),
            Arc::new(UntouchedCluster),
            Arc::new(LogService::new(logs.path().to_path_buf())),
        )
    }

    fn cluster_row() -> external_services::Model {
        external_services::Model {
            topology: "cluster".to_string(),
            ..postgres_row(None, None)
        }
    }

    /// Every statement run on `db`, once nothing else holds it.
    fn statements_of(db: Arc<DatabaseConnection>) -> Vec<String> {
        Arc::try_unwrap(db)
            .expect("the service released the database")
            .into_transaction_log()
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(|statement| statement.sql.clone())
            .collect()
    }

    fn assert_refused_as_a_cluster(error: PostgresUpgradeError) {
        assert!(
            matches!(
                error,
                PostgresUpgradeError::ClusterService { service_id: 7 }
            ),
            "{error}"
        );
        let problem = temps_core::problemdetails::Problem::from(error);
        assert_eq!(problem.status_code.as_u16(), 409);
        let detail = format!("{:?}", problem.body);
        for said in [
            "not supported",
            "service 7",
            "new service",
            "pg_dump",
            "unlink your projects from the cluster",
            "redeploy",
        ] {
            assert!(detail.contains(said), "{said}: {detail}");
        }
    }

    /// A cluster has no single container to migrate. It is refused right after
    /// the service is read, wherever it runs and with or without Docker.
    #[tokio::test]
    async fn a_major_upgrade_of_a_cluster_is_refused_before_anything_is_touched() {
        for on_node in [None, Some(3)] {
            let cluster = external_services::Model {
                node_id: on_node,
                ..cluster_row()
            };
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results(vec![vec![cluster]])
                    .into_connection(),
            );
            let logs = tempfile::tempdir().expect("create log tempdir");
            let service = untouched_cluster_service(&db, &logs);
            let error = service
                .start_major_upgrade(sample_request())
                .await
                .expect_err("a cluster must not enter the migration");
            assert_refused_as_a_cluster(error);
            drop(service);
            let statements = statements_of(db);
            assert_eq!(statements.len(), 1, "only the lookup: {statements:?}");
        }
    }

    /// An attempt recorded before clusters were refused does not go on: not
    /// when it is retried, and not when a restart finds it still running.
    #[tokio::test]
    async fn an_earlier_attempt_on_a_cluster_is_neither_retried_nor_resumed() {
        for (row_status, retried) in [(status::FAILED, true), (status::RUNNING, false)] {
            let row = postgres_major_upgrades::Model {
                status: row_status.to_string(),
                phase: phase::SNAPSHOT.to_string(),
                ..sample_upgrade(31, 7, chrono::Utc::now())
            };
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results(vec![vec![row]])
                    .append_query_results(vec![vec![cluster_row()]])
                    .into_connection(),
            );
            let logs = tempfile::tempdir().expect("create log tempdir");
            let service = untouched_cluster_service(&db, &logs);
            let error = if retried {
                service.retry_major_upgrade(31).await.map(|_| ())
            } else {
                PostgresUpgradeOrchestrator::new(
                    db.clone(),
                    service.docker_handle.require().expect("a Docker client"),
                    service.backup_provider.clone(),
                    service.lifecycle.clone(),
                    service.log_service.clone(),
                )
                .run(31)
                .await
            }
            .expect_err("the attempt must not go on");
            assert_refused_as_a_cluster(error);
            drop(service);
            let statements = statements_of(db);
            assert_eq!(statements.len(), 2, "only the lookups: {statements:?}");
        }
    }

    /// A standalone service is still upgraded, and a failed upgrade of one is
    /// still retried.
    #[tokio::test]
    async fn a_standalone_service_is_still_upgraded_and_retried() {
        let pending = postgres_major_upgrades::Model {
            status: status::PENDING.to_string(),
            phase: phase::PRE_BACKUP.to_string(),
            ..sample_upgrade(31, 7, chrono::Utc::now())
        };
        let failed = postgres_major_upgrades::Model {
            status: status::FAILED.to_string(),
            ..pending.clone()
        };
        let logs = tempfile::tempdir().expect("create log tempdir");

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![postgres_row(None, None)]])
                // No other upgrade is active.
                .append_query_results(vec![Vec::<postgres_major_upgrades::Model>::new()])
                // No restore may be writing.
                .append_query_results(vec![Vec::<temps_entities::restore_runs::Model>::new()])
                .append_query_results(vec![vec![pending.clone()]])
                .into_connection(),
        );
        let started = build_read_service(db, logs.path().to_path_buf())
            .start_major_upgrade(sample_request())
            .await
            .expect("a standalone service is upgraded");
        assert_eq!(started.status, status::PENDING);

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![failed]])
                .append_query_results(vec![vec![postgres_row(None, None)]])
                .append_query_results(vec![Vec::<temps_entities::restore_runs::Model>::new()])
                .append_query_results(vec![vec![pending]])
                .into_connection(),
        );
        let retried = build_read_service(db, logs.path().to_path_buf())
            .retry_major_upgrade(31)
            .await
            .expect("a failed upgrade of a standalone service is retried");
        assert_eq!(retried.status, status::PENDING);
    }

    struct NoDefaultSourceProvider;

    #[async_trait]
    impl PreUpgradeBackupProvider for NoDefaultSourceProvider {
        async fn default_s3_source_id(&self, _service_id: i32) -> Result<Option<i32>, String> {
            Ok(None)
        }

        async fn create_pre_upgrade_backup(
            &self,
            service_id: i32,
            _s3_source_id: i32,
            _created_by: i32,
        ) -> Result<i32, String> {
            panic!("service {service_id}: no backup may start without a default S3 source")
        }
    }

    #[tokio::test]
    async fn test_start_major_upgrade_without_default_s3_source_is_refused_before_insert() {
        let service_row = external_services::Model {
            id: 7,
            name: "postgres-upgrade".to_string(),
            service_type: "postgres".to_string(),
            version: Some("16".to_string()),
            status: "running".to_string(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            slug: Some("postgres-upgrade".to_string()),
            config: None,
            node_id: None,
            topology: "standalone".to_string(),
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
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![service_row]])
                // No active upgrade for the service.
                .append_query_results(vec![Vec::<postgres_major_upgrades::Model>::new()])
                .into_connection(),
        );
        let logs = tempfile::tempdir().expect("create log tempdir");
        let service = PostgresUpgradeService::new(
            db.clone(),
            Arc::new(DockerHandle::available(Arc::new(
                bollard::Docker::connect_with_local_defaults()
                    .expect("construct Docker client without contacting daemon"),
            ))),
            Arc::new(NoDefaultSourceProvider),
            Arc::new(StubLifecycle),
            Arc::new(LogService::new(logs.path().to_path_buf())),
        );

        let error = service
            .start_major_upgrade(sample_request())
            .await
            .expect_err("an upgrade that cannot take its backup must not be accepted");

        assert!(
            matches!(
                error,
                PostgresUpgradeError::NoDefaultS3Source { service_id: 7 }
            ),
            "{error}"
        );
        drop(service);
        let statements = Arc::try_unwrap(db)
            .expect("service dropped, leaving one DB reference")
            .into_transaction_log();
        assert!(
            statements
                .iter()
                .all(|statement| !format!("{statement:?}").contains("INSERT")),
            "no upgrade row may be inserted: {statements:?}"
        );
    }

    #[test]
    fn pre_backup_failure_says_nothing_was_migrated_and_retry_is_safe() {
        let message = PostgresUpgradeError::PreBackupFailed {
            service_id: 7,
            reason: "full backup of 'db' to S3 source 1 failed: pg_dump exited 1".to_string(),
        }
        .to_string();
        assert!(message.contains("pg_dump exited 1"), "{message}");
        assert!(message.contains("database is unchanged"), "{message}");
        assert!(message.contains("retry the upgrade"), "{message}");
    }
}
