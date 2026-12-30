// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Deleting a backup, its S3 objects and its index entry.

use super::*;

/// Resolve the UUID-scoped directory containing one backup artifact.
///
/// Stored locations are database data and may pre-date the current engine.
/// Treat them as untrusted: matching the bucket is not enough, because the S3
/// credential can usually delete every object in that bucket. A deletable
/// location must live below the source's configured root and use one of Temps'
/// known per-snapshot layouts.
pub(super) fn validated_snapshot_prefix(
    location: &str,
    source: &S3Source,
    expected_backup_id: &str,
) -> Result<String, BackupError> {
    let key = s3_key_from_location(location, &source.bucket_name)?;
    let configured_root = source.bucket_path.trim_matches('/');
    let relative = if configured_root.is_empty() {
        key.as_str()
    } else {
        key.strip_prefix(configured_root)
            .and_then(|rest| rest.strip_prefix('/'))
            .ok_or_else(|| {
                BackupError::Validation(format!(
                    "Refusing to delete backup location '{}' outside configured S3 root '{}'",
                    location, configured_root
                ))
            })?
    };
    let segments: Vec<&str> = relative
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    let uuid_index = segments
        .iter()
        .rposition(|segment| Uuid::parse_str(segment).is_ok())
        .ok_or_else(|| {
            BackupError::Validation(format!(
                "Refusing to delete backup location '{}' without a UUID-scoped snapshot directory",
                location
            ))
        })?;
    if segments[uuid_index] != expected_backup_id {
        return Err(BackupError::Validation(format!(
            "Refusing to delete backup location '{}' owned by snapshot '{}' instead of '{}'",
            location, segments[uuid_index], expected_backup_id
        )));
    }

    // A location is either the snapshot prefix itself or one object directly
    // below it. Anything deeper is not an artifact location produced by Temps.
    if segments.len() > uuid_index + 2 {
        return Err(BackupError::Validation(format!(
            "Refusing to delete unexpected backup layout '{}'",
            location
        )));
    }

    let known_layout = match segments.as_slice() {
        // Control-plane: backups/YYYY/MM/DD/<uuid>[/artifact]
        ["backups", year, month, day, ..]
            if [year, month, day]
                .iter()
                .all(|part| part.bytes().all(|byte| byte.is_ascii_digit()))
                && year.len() == 4
                && month.len() == 2
                && day.len() == 2
                && uuid_index == 4 =>
        {
            true
        }
        // External engines: external_services/<engine>/<service>/YYYY/MM/DD/<uuid>[/artifact]
        ["external_services", engine, service, year, month, day, ..]
            if matches!(*engine, "postgres" | "redis" | "mongodb" | "mariadb")
                && !service.is_empty()
                && [year, month, day]
                    .iter()
                    .all(|part| part.bytes().all(|byte| byte.is_ascii_digit()))
                && year.len() == 4
                && month.len() == 2
                && day.len() == 2
                && uuid_index == 6 =>
        {
            true
        }
        // S3 mirror snapshots omit the date hierarchy.
        ["external_services", "s3", service, ..] if !service.is_empty() && uuid_index == 3 => true,
        _ => false,
    };
    if !known_layout {
        return Err(BackupError::Validation(format!(
            "Refusing to delete unknown backup layout '{}'",
            location
        )));
    }

    let relative_prefix = segments[..=uuid_index].join("/");
    Ok(build_s3_key(configured_root, &relative_prefix))
}

/// The error of a deletion whose service still exists but whose container could
/// not run WAL-G. With `deleted_objects` the backup itself was gone by then, so
/// it is a partial deletion; without, the caller only has to retry.
fn busy_service_error(
    backup_id: &str,
    service_name: String,
    container: String,
    reason: String,
    deleted_objects: u64,
) -> BackupError {
    if deleted_objects == 0 {
        return BackupError::ServiceContainerUnavailable {
            service_name,
            container,
            reason,
            deleted_objects,
        };
    }
    error!(
        backup_id = %backup_id,
        service = %service_name,
        container = %container,
        reason = %reason,
        "the service's container failed after the backup was deleted"
    );
    BackupError::PartialDeletion {
        backup_id: backup_id.to_string(),
        deleted_objects,
        reason: format!(
            "the backup itself is gone, but the container of service '{service_name}' failed \
             before the rest was cleaned up. Delete the backup again to finish; the server log \
             has the details"
        ),
    }
}

/// The error of what followed the removal of the backup itself. Errors such as
/// `BackupCleanupUnavailable` say that the backup was kept; with
/// `deleted_objects` that is no longer true, so they become a partial deletion.
/// Their text is logged and never sent to clients.
fn after_removal(backup_id: &str, deleted_objects: u64, error: BackupError) -> BackupError {
    if deleted_objects == 0 {
        return error;
    }
    match error {
        BackupError::PartialDeletion {
            backup_id,
            deleted_objects: later,
            reason,
        } => BackupError::PartialDeletion {
            backup_id,
            deleted_objects: deleted_objects.max(later),
            reason,
        },
        error => {
            error!(
                backup_id = %backup_id,
                deleted_objects,
                reason = %error,
                "cleaning up after a deleted backup failed"
            );
            BackupError::PartialDeletion {
                backup_id: backup_id.to_string(),
                deleted_objects,
                reason: "the backup itself is gone, but the clean-up after it could not be \
                         finished. Delete the backup again to finish; the server log has the \
                         details"
                    .to_string(),
            }
        }
    }
}

/// Whether a WAL-G deletion whose service container could not run the
/// command can continue through the container-less orphan helper instead.
///
/// Only when the service row is gone (so a fresh request would take that
/// path too) and the engine's orphan cleanup is supported. A service that
/// still exists is stopping or restarting: the caller should retry.
fn orphan_cleanup_replaces_missing_container(
    service_exists: bool,
    engine: WalgDeletionEngine,
) -> bool {
    !service_exists
        && matches!(
            engine,
            WalgDeletionEngine::Postgres | WalgDeletionEngine::PostgresCluster
        )
}

/// Whether `backup` was recorded as failed without an engine ever running (see
/// [`NEVER_RAN_KEY`]), so deleting it is deleting its rows. `deleting` is that
/// same backup on a repeat of a deletion that was cut short.
fn backup_never_ran(
    metadata: &serde_json::Value,
    backup: &Backup,
    children: &[temps_entities::external_service_backups::Model],
) -> bool {
    metadata
        .get(NEVER_RAN_KEY)
        .and_then(serde_json::Value::as_bool)
        == Some(true)
        && matches!(backup.state.as_str(), "failed" | "deleting")
        && backup.s3_location.is_empty()
        && children.iter().all(|child| child.s3_location.is_empty())
}

/// Whether the containers of `service` are on a worker node, where the control
/// plane's Docker cannot run WAL-G. A cluster counts as soon as one of its data
/// members is on a worker: any of them may be the primary.
async fn runs_on_worker<C: sea_orm::ConnectionTrait>(
    db: &C,
    service: &temps_entities::external_services::Model,
) -> Result<bool, BackupError> {
    use temps_entities::service_members;

    if service.topology != "cluster" {
        return Ok(crate::engines::workload_job::worker_node(service).is_some());
    }
    let members = service_members::Entity::find()
        .filter(service_members::Column::ServiceId.eq(service.id))
        .filter(service_members::Column::Role.ne("monitor"))
        .all(db)
        .await?;
    Ok(members
        .iter()
        .any(|member| crate::engines::workload_job::worker_node_id(member.node_id).is_some()))
}

impl BackupService {
    pub async fn delete_backup(&self, backup_id: &str) -> Result<(Backup, u64), BackupError> {
        info!(backup_id, "Deleting backup");

        let backup = temps_entities::backups::Entity::find()
            .filter(temps_entities::backups::Column::BackupId.eq(backup_id))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| BackupError::NotFound {
                resource: "Backup".to_string(),
                detail: format!("backup id {}", backup_id),
            })?;

        self.delete_backup_model(backup).await
    }

    pub(super) async fn delete_backup_model(
        &self,
        backup: Backup,
    ) -> Result<(Backup, u64), BackupError> {
        // Phase one is intentionally short: establish a durable tombstone while
        // holding the row lock, then release the database connection before any
        // network I/O. A `deleting` row is retryable and cannot be restored.
        let transaction = self.db.begin().await?;
        let backup = temps_entities::backups::Entity::find_by_id(backup.id)
            .lock_exclusive()
            .one(&transaction)
            .await?
            .ok_or_else(|| BackupError::NotFound {
                resource: "Backup".to_string(),
                detail: format!("backup id {}", backup.backup_id),
            })?;

        if matches!(backup.state.as_str(), "pending" | "running") {
            return Err(BackupError::BackupNotTerminal {
                backup_id: backup.backup_id.clone(),
                state: backup.state.clone(),
            });
        }

        let restore_count = temps_entities::restore_runs::Entity::find()
            .filter(temps_entities::restore_runs::Column::SourceBackupId.eq(backup.id))
            .count(&transaction)
            .await?;
        if restore_count > 0 {
            return Err(BackupError::BackupHasRestoreHistory {
                backup_id: backup.backup_id.clone(),
                restore_count,
            });
        }

        let s3_source = temps_entities::s3_sources::Entity::find_by_id(backup.s3_source_id)
            .one(&transaction)
            .await?
            .ok_or_else(|| BackupError::NotFound {
                resource: "S3Source".to_string(),
                detail: "S3 source not found".to_string(),
            })?;

        let children = temps_entities::external_service_backups::Entity::find()
            .filter(temps_entities::external_service_backups::Column::BackupId.eq(backup.id))
            .all(&transaction)
            .await?;
        let metadata: serde_json::Value = serde_json::from_str(&backup.metadata)?;
        let engine = metadata
            .get("engine")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown");

        // Recorded as failed because its worker gave no answer to the tool
        // check: no engine ran, so there is no snapshot whose identity must be
        // proven. A row that names a location is not taken at its word.
        let never_ran = backup_never_ran(&metadata, &backup, &children);
        let is_walg = !never_ran
            && (matches!(engine, "postgres_walg" | "postgres_cluster")
                || backup.s3_location.trim_end_matches('/').ends_with("/walg")
                || children
                    .iter()
                    .any(|child| child.s3_location.trim_end_matches('/').ends_with("/walg")));
        let mut prefixes = HashSet::new();
        let walg_plan = if is_walg {
            let target = validated_walg_target(&metadata, &backup.backup_id)?;
            let service_id = metadata
                .get("external_service_id")
                .or_else(|| metadata.get("service_id"))
                .and_then(serde_json::Value::as_i64)
                .and_then(|value| i32::try_from(value).ok())
                .ok_or_else(|| {
                    BackupError::Validation(format!(
                        "WAL-G backup {} has no external service identity",
                        backup.backup_id
                    ))
                })?;
            let service = temps_entities::external_services::Entity::find_by_id(service_id)
                .one(&transaction)
                .await?;
            let (service_name, service_type) = deletion_walg_service_identity(
                &children,
                service_id,
                &backup.backup_id,
                service
                    .as_ref()
                    .map(|service| (service.name.as_str(), service.service_type.as_str())),
            )?;
            let deletion_engine =
                WalgDeletionEngine::resolve(engine, &service_type, &backup.backup_id)?;
            deletion_engine.validate_repository(
                &backup.s3_location,
                &s3_source.bucket_name,
                &s3_source.bucket_path,
                &service_name,
            )?;
            let container = if let Some(service) = service.as_ref() {
                if runs_on_worker(&transaction, service).await? {
                    // This host's Docker does not have the container, and
                    // workers get no permission to delete (ADR-102): the
                    // helper on the control plane needs only the storage.
                    None
                } else {
                    Some(if deletion_engine == WalgDeletionEngine::PostgresCluster {
                        // The monitor knows the primary; `service_members.role`
                        // is `replica` for every data node.
                        self.external_service_manager
                        .get_cluster_primary_member(service_id)
                        .await
                        .map_err(|e| {
                            BackupError::ExternalService(format!(
                                "Cannot delete WAL-G cluster backup {}: {}",
                                backup.backup_id, e
                            ))
                        })?
                        .ok_or_else(|| {
                            BackupError::Validation(format!(
                                "WAL-G cluster backup {} belongs to service {}, which is not a PostgreSQL cluster",
                                backup.backup_id, service_id
                            ))
                        })?
                        .container_name
                    } else {
                        crate::engines::dispatch::service_container_name(service)
                    })
                }
            } else {
                if !matches!(
                    deletion_engine,
                    WalgDeletionEngine::Postgres | WalgDeletionEngine::PostgresCluster
                ) {
                    return Err(BackupError::Validation(format!("Backup {} requires its {} service for safe WAL-G cleanup; orphan cleanup is supported for PostgreSQL repositories", backup.backup_id, service_type)));
                }
                None
            };
            Some((service_id, service_name, container, target, deletion_engine))
        } else {
            for location in std::iter::once(backup.s3_location.as_str())
                .chain(children.iter().map(|child| child.s3_location.as_str()))
                .filter(|location| !location.is_empty())
            {
                prefixes.insert(validated_snapshot_prefix(
                    location,
                    &s3_source,
                    &backup.backup_id,
                )?);
            }
            if prefixes.is_empty() && backup.state != "failed" && !never_ran {
                // A `failed` backup never finished uploading, so there is
                // nothing on remote storage to attribute — safe to fall
                // through and delete only the bookkeeping rows below.
                // Any other state reaching here with no artifact indicates
                // a lost reference to real remote data, which must not be
                // silently discarded.
                return Err(BackupError::Validation(format!(
                    "Backup {} has no attributable remote artifact",
                    backup.backup_id
                )));
            }
            if prefixes.len() > 100 {
                return Err(BackupError::Validation(format!(
                    "Backup {} references {} snapshot prefixes; refusing an unbounded deletion",
                    backup.backup_id,
                    prefixes.len()
                )));
            }
            None
        };

        if backup.state != "deleting" {
            let mut active: temps_entities::backups::ActiveModel = backup.clone().into();
            active.state = Set("deleting".to_string());
            active.update(&transaction).await?;
        }
        transaction.commit().await?;

        let s3_client = self.create_s3_client(&s3_source).await?;
        let remote_deadline = time::Instant::now() + std::time::Duration::from_secs(300);
        let has_control_plane_artifact = prefixes.iter().any(|prefix| {
            let root = s3_source.bucket_path.trim_matches('/');
            let relative = if root.is_empty() {
                prefix.as_str()
            } else {
                prefix
                    .strip_prefix(root)
                    .and_then(|value| value.strip_prefix('/'))
                    .unwrap_or("")
            };
            relative.starts_with("backups/")
        });
        let mut deleted_objects = 0_u64;
        if let Some((service_id, service_name, container, target, deletion_engine)) = walg_plan {
            let walg_timeout = || BackupError::PartialDeletion {
                backup_id: backup.backup_id.clone(),
                deleted_objects: 0,
                reason: "Timed out waiting for WAL-G exact-target deletion".to_string(),
            };
            let result = time::timeout_at(
                remote_deadline,
                self.delete_walg_target_with_optional_service(
                    &backup,
                    &s3_source,
                    &service_name,
                    container.as_deref(),
                    &target,
                    deletion_engine,
                ),
            )
            .await
            .map_err(|_| walg_timeout())?;
            match result {
                Ok(()) => {}
                // The service was found above, but its container could not
                // run WAL-G: a concurrent stop or delete of the service. When
                // the service is gone by now, do what a retry of this request
                // would do and clean up through the orphan helper, which
                // needs no service container.
                Err(BackupError::ServiceContainerUnavailable {
                    service_name: busy_service,
                    container: busy_container,
                    reason,
                    deleted_objects: gone,
                }) => {
                    let service_exists =
                        temps_entities::external_services::Entity::find_by_id(service_id)
                            .one(self.db.as_ref())
                            .await
                            .map_err(|error| after_removal(&backup.backup_id, gone, error.into()))?
                            .is_some();
                    if !orphan_cleanup_replaces_missing_container(service_exists, deletion_engine) {
                        return Err(busy_service_error(
                            &backup.backup_id,
                            busy_service,
                            busy_container,
                            reason,
                            gone,
                        ));
                    }
                    warn!(
                        backup_id = %backup.backup_id,
                        service_id,
                        reason = %reason,
                        "Service was deleted during backup deletion; cleaning up through the orphan helper"
                    );
                    time::timeout_at(
                        remote_deadline,
                        self.delete_walg_target_with_optional_service(
                            &backup,
                            &s3_source,
                            &service_name,
                            None,
                            &target,
                            deletion_engine,
                        ),
                    )
                    .await
                    .unwrap_or_else(|_| Err(walg_timeout()))
                    .map_err(|error| after_removal(&backup.backup_id, gone, error))?;
                }
                Err(error) => return Err(error),
            }
            deleted_objects = 1;
        }
        for prefix in prefixes {
            match self
                .delete_s3_prefix(
                    &s3_client,
                    &s3_source.bucket_name,
                    &prefix,
                    &backup.backup_id,
                    remote_deadline,
                )
                .await
            {
                Ok(count) => deleted_objects += count,
                Err(BackupError::PartialDeletion {
                    deleted_objects: count,
                    reason,
                    ..
                }) => {
                    return Err(BackupError::PartialDeletion {
                        backup_id: backup.backup_id.clone(),
                        deleted_objects: deleted_objects + count,
                        reason,
                    });
                }
                Err(error) => {
                    return Err(BackupError::PartialDeletion {
                        backup_id: backup.backup_id.clone(),
                        deleted_objects,
                        reason: error.to_string(),
                    });
                }
            }
        }
        if has_control_plane_artifact {
            let index_deadline = std::cmp::min(
                remote_deadline,
                time::Instant::now() + std::time::Duration::from_secs(60),
            );
            let index_result = time::timeout_at(
                index_deadline,
                self.remove_backup_from_index(&s3_client, &s3_source, &backup.backup_id),
            )
            .await;
            if let Err(error) = index_result
                .map_err(|_| BackupError::S3("Backup index update timed out".to_string()))
                .and_then(|result| result)
            {
                return Err(BackupError::PartialDeletion {
                    backup_id: backup.backup_id.clone(),
                    deleted_objects,
                    reason: format!("Failed to remove backup from backups/index.json: {}", error),
                });
            }
        }

        // Phase two re-locks the tombstone. If the process died after remote
        // deletion, a retry reaches this point idempotently (zero objects).
        let transaction = self.db.begin().await?;
        let current = temps_entities::backups::Entity::find_by_id(backup.id)
            .lock_exclusive()
            .one(&transaction)
            .await?;
        let Some(current) = current else {
            transaction.rollback().await?;
            return Ok((backup, deleted_objects));
        };
        if current.state != "deleting" {
            return Err(BackupError::BackupNotTerminal {
                backup_id: current.backup_id,
                state: current.state,
            });
        }
        let delete_result = temps_entities::backups::Entity::delete_many()
            .filter(temps_entities::backups::Column::Id.eq(backup.id))
            .exec(&transaction)
            .await;
        if let Err(error) = delete_result {
            if deleted_objects > 0 {
                return Err(BackupError::PartialDeletion {
                    backup_id: backup.backup_id.clone(),
                    deleted_objects,
                    reason: format!("Database row deletion failed: {}", error),
                });
            }
            return Err(BackupError::Database(error));
        }

        if let Err(error) = transaction.commit().await {
            if deleted_objects > 0 {
                return Err(BackupError::PartialDeletion {
                    backup_id: backup.backup_id.clone(),
                    deleted_objects,
                    reason: format!("Database commit failed after object deletion: {}", error),
                });
            }
            return Err(BackupError::Database(error));
        }

        info!(backup_id = %backup.backup_id, "Backup deleted successfully");
        // Tell anyone cataloging this instance's backups elsewhere. Best
        // effort: the deletion is done either way, and the Cloud mirror has
        // its own presence check for events that never arrive.
        if let Err(error) = self
            .queue
            .send(temps_core::Job::BackupDeleted(
                temps_core::BackupDeletedJob {
                    backup_id: backup.id,
                    backup_uuid: backup.backup_id.clone(),
                    engine: engine.to_string(),
                    s3_location: backup.s3_location.clone(),
                },
            ))
            .await
        {
            warn!(backup_id = %backup.backup_id, error = %error, "could not publish BackupDeleted");
        }
        Ok((backup, deleted_objects))
    }

    async fn delete_s3_prefix(
        &self,
        client: &S3Client,
        bucket: &str,
        prefix: &str,
        backup_id: &str,
        deadline: time::Instant,
    ) -> Result<u64, BackupError> {
        let normalized = format!("{}/", prefix.trim_end_matches('/'));
        let mut continuation: Option<String> = None;
        let mut deleted_objects = 0_u64;
        loop {
            let mut request = client.list_objects_v2().bucket(bucket).prefix(&normalized);
            if let Some(token) = continuation.take() {
                request = request.continuation_token(token);
            }
            let response = time::timeout_at(deadline, request.send())
                .await
                .map_err(|_| BackupError::PartialDeletion {
                    backup_id: backup_id.to_string(),
                    deleted_objects,
                    reason: format!("Timed out listing s3://{}/{}", bucket, normalized),
                })?
                .map_err(|e| {
                    let reason = format!(
                        "Failed to list prefix s3://{}/{}: {}",
                        bucket, normalized, e
                    );
                    if deleted_objects > 0 {
                        BackupError::PartialDeletion {
                            backup_id: backup_id.to_string(),
                            deleted_objects,
                            reason,
                        }
                    } else {
                        BackupError::S3(format!("{} for backup {}", reason, backup_id))
                    }
                })?;
            for object in response.contents() {
                let Some(key) = object.key() else { continue };
                if deleted_objects >= 10_000 {
                    return Err(BackupError::PartialDeletion {
                        backup_id: backup_id.to_string(),
                        deleted_objects,
                        reason: format!(
                            "Safety limit reached while deleting s3://{}/{}; retry to continue",
                            bucket, normalized
                        ),
                    });
                }
                let deletion = time::timeout_at(
                    deadline,
                    client.delete_object().bucket(bucket).key(key).send(),
                )
                .await;
                if let Err(error) = deletion
                    .map_err(|_| "request timed out".to_string())
                    .and_then(|result| result.map_err(|error| error.to_string()))
                {
                    // S3 may have applied a DeleteObject even when the client
                    // lost the response, so any failed deletion request is an
                    // unknown/partial destructive outcome, including the first.
                    return Err(BackupError::PartialDeletion {
                        backup_id: backup_id.to_string(),
                        deleted_objects,
                        reason: format!(
                            "Delete result for s3://{}/{} is unknown: {}",
                            bucket, key, error
                        ),
                    });
                }
                deleted_objects += 1;
            }
            if response.is_truncated().unwrap_or(false) {
                continuation = response.next_continuation_token().map(str::to_owned);
                if continuation.is_none() {
                    break;
                }
            } else {
                break;
            }
        }
        Ok(deleted_objects)
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
    use temps_core::EncryptionService;
    use temps_entities::s3_sources;

    fn database(topology: &str, node_id: Option<i32>) -> temps_entities::external_services::Model {
        serde_json::from_value(serde_json::json!({
            "id": 101, "name": "orders", "service_type": "postgres", "version": null,
            "status": "running", "created_at": Utc::now(), "updated_at": Utc::now(),
            "slug": null, "config": null, "node_id": node_id, "topology": topology,
            "error_message": null, "health_status": null, "last_health_check_at": null,
            "last_health_error": null, "consecutive_health_failures": 0,
            "health_metadata": null, "metrics_enabled": false,
            "default_backup_provisioned": true, "container_name": null,
            "created_by_user_id": null, "continuous_archive_s3_source_id": null,
            "continuous_archive_pinned_at": null, "log_ingest_lines_per_sec": null,
            "log_ingest_kib_per_sec": null, "healthcheck_interval_secs": null,
            "healthcheck_start_interval_secs": null, "healthcheck_start_period_secs": null,
            "healthcheck_timeout_secs": null, "healthcheck_retries": null,
            "claim_token": null, "claim_heartbeat_at": null,
        }))
        .expect("service row")
    }

    fn member(ordinal: i32, node_id: Option<i32>) -> temps_entities::service_members::Model {
        serde_json::from_value(serde_json::json!({
            "id": ordinal, "service_id": 101, "node_id": node_id, "role": "replica",
            "container_id": null, "container_name": format!("orders-{ordinal}"),
            "hostname": null, "port": null, "compute_ip": null, "status": "running",
            "ordinal": ordinal, "config": null, "provisioning_step": null,
            "provisioning_error": null, "monitor_dropped_at": null,
            "created_at": Utc::now(), "updated_at": Utc::now(),
        }))
        .expect("member row")
    }

    /// A database on a worker has no container here, so its backups are deleted
    /// by the control plane's helper; one on the control plane keeps using its
    /// own container.
    #[tokio::test]
    async fn only_a_database_with_a_container_on_a_worker_needs_the_helper() {
        let no_query = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        for (node_id, expected) in [(None, false), (Some(0), false), (Some(3), true)] {
            let service = database("standalone", node_id);
            let on_worker = runs_on_worker(&no_query, &service).await.expect("no query");
            assert_eq!(on_worker, expected, "{node_id:?}");
        }
        for (nodes, expected) in [
            ([None, Some(0)], false),
            ([None, Some(3)], true),
            ([Some(3), Some(4)], true),
        ] {
            let members: Vec<_> = (1..).zip(nodes).map(|(i, n)| member(i, n)).collect();
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![members])
                .into_connection();
            let on_worker = runs_on_worker(&db, &database("cluster", None))
                .await
                .expect("members");
            assert_eq!(on_worker, expected, "{nodes:?}");
        }
    }

    /// A WAL-G delete whose service was deleted mid-request continues through
    /// the orphan helper, exactly as the retry that used to succeed did; a
    /// service that still exists is busy and the caller retries.
    #[test]
    fn missing_container_falls_back_to_orphan_cleanup_only_when_the_service_is_gone() {
        for engine in [
            WalgDeletionEngine::Postgres,
            WalgDeletionEngine::PostgresCluster,
        ] {
            assert!(orphan_cleanup_replaces_missing_container(false, engine));
            assert!(!orphan_cleanup_replaces_missing_container(true, engine));
        }
        for engine in [
            WalgDeletionEngine::Redis,
            WalgDeletionEngine::MongoDb,
            WalgDeletionEngine::MariaDb,
        ] {
            assert!(!orphan_cleanup_replaces_missing_container(false, engine));
            assert!(!orphan_cleanup_replaces_missing_container(true, engine));
        }
    }

    /// A service that stays and fails after its backup was deleted leaves a
    /// partial deletion, not a backup that is still there.
    #[test]
    fn a_busy_service_reports_what_was_already_deleted() {
        let failed = |deleted| {
            busy_service_error(
                "backup-7",
                "orders-db".to_string(),
                "internal-container".to_string(),
                "connect /internal/docker.sock".to_string(),
                deleted,
            )
        };
        assert!(matches!(
            failed(0),
            BackupError::ServiceContainerUnavailable { .. }
        ));
        let partial = failed(1);
        let message = partial.to_string();
        assert!(
            matches!(
                partial,
                BackupError::PartialDeletion {
                    deleted_objects: 1,
                    ..
                }
            ),
            "{message}"
        );
        assert!(message.contains("orders-db"), "{message}");
        assert!(!message.contains("internal"), "{message}");
    }

    /// The helper that takes over from a deleted service can fail too. Its
    /// errors say that the backup is kept, which is wrong once it is gone.
    #[test]
    fn a_failed_clean_up_after_the_removal_is_a_partial_deletion() {
        let unavailable = || BackupError::BackupCleanupUnavailable {
            backup_id: "backup-7".to_string(),
            problem: "Docker on the control plane did not answer".to_string(),
            reason: "connect /internal/docker.sock".to_string(),
        };
        assert!(matches!(
            after_removal("backup-7", 0, unavailable()),
            BackupError::BackupCleanupUnavailable { .. }
        ));

        let message = after_removal("backup-7", 1, unavailable()).to_string();
        assert!(message.contains("1 object(s)"), "{message}");
        assert!(message.contains("Delete the backup again"), "{message}");
        for wrong in ["is kept", "was not deleted", "internal"] {
            assert!(!message.contains(wrong), "{message}");
        }

        let timed_out = BackupError::PartialDeletion {
            backup_id: "backup-7".to_string(),
            deleted_objects: 0,
            reason: "Timed out".to_string(),
        };
        let message = after_removal("backup-7", 1, timed_out).to_string();
        assert!(message.contains("1 object(s)"), "{message}");
        assert!(message.contains("Timed out"), "{message}");
    }

    #[test]
    fn snapshot_prefix_validation_requires_configured_root_and_exact_backup_id() {
        let source = s3_sources::Model {
            id: 1,
            name: "test".to_string(),
            bucket_name: "bucket".to_string(),
            bucket_path: "tenant".to_string(),
            access_key_id: "key".to_string(),
            secret_key: "secret".to_string(),
            session_token: None,
            credentials_expire_at: None,
            region: "us-east-1".to_string(),
            endpoint: None,
            force_path_style: Some(true),
            is_default: false,
            managed_by_cloud: false,
            lifecycle_reconcile_failed_at: None,
            lifecycle_reconcile_generation: 0,
            worker_credentials: "scoped".to_string(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            backing_service_id: None,
        };
        let id = "4dc29e1a-1234-4abc-8def-123456789abc";
        assert_eq!(
            validated_snapshot_prefix(
                &format!("s3://bucket/tenant/external_services/s3/assets-prod/{id}/metadata.json"),
                &source,
                id,
            )
            .expect("known snapshot layout should validate"),
            format!("tenant/external_services/s3/assets-prod/{id}")
        );
        assert!(validated_snapshot_prefix(
            &format!("s3://bucket/other/external_services/s3/assets-prod/{id}"),
            &source,
            id,
        )
        .is_err());
        assert!(validated_snapshot_prefix(
            "s3://bucket/tenant/external_services/s3/assets-prod/00000000-0000-4000-8000-000000000000",
            &source,
            id,
        )
        .is_err());
    }

    #[tokio::test]
    async fn delete_backup_refuses_restore_history_before_object_deletion() {
        let mut count_row = std::collections::BTreeMap::new();
        count_row.insert("num_items".to_string(), sea_orm::Value::BigInt(Some(1)));
        let backup = temps_entities::backups::Model {
            id: 42,
            name: "restore-source".to_string(),
            backup_id: "backup-uuid".to_string(),
            schedule_id: Some(7),
            backup_type: "full".to_string(),
            state: "completed".to_string(),
            started_at: Utc::now(),
            finished_at: Some(Utc::now()),
            size_bytes: Some(100),
            file_count: None,
            s3_source_id: 1,
            s3_location: "backups/archive.sql.gz".to_string(),
            error_message: None,
            metadata: r#"{"engine":"postgres_pgdump"}"#.to_string(),
            checksum: None,
            compression_type: "gzip".to_string(),
            created_by: 1,
            expires_at: None,
            tags: "[]".to_string(),
            schedule_run_id: None,
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![backup.clone()]])
                .append_query_results(vec![vec![count_row]])
                .into_connection(),
        );
        let service = build_service_for_mock(db).expect("mock service should construct");

        let error = service
            .delete_backup_model(backup)
            .await
            .expect_err("restore history must block backup deletion");
        assert!(matches!(
            error,
            BackupError::BackupHasRestoreHistory {
                backup_id,
                restore_count: 1
            } if backup_id == "backup-uuid"
        ));
    }

    #[tokio::test]
    async fn delete_backup_model_removes_failed_backup_with_no_remote_artifact() {
        // Regression test: a backup whose upload never completed (state
        // "failed") has no s3_location on the parent row or any child
        // external_service_backups row. Retention cleanup must still be
        // able to delete this bookkeeping row instead of hard-failing with
        // "no attributable remote artifact" forever.
        let deleted_objects = delete_failed(failed_backup(), Vec::new())
            .await
            .expect("a failed backup with no remote artifact must still be deletable");
        assert_eq!(
            deleted_objects, 0,
            "nothing was ever uploaded, so nothing should be deleted remotely"
        );
    }

    /// A backup recorded as failed because its worker gave no answer to the tool
    /// check has no WAL-G identity and never had a snapshot: it is deletable by
    /// hand and by retention, also when an earlier deletion was cut short. A
    /// failed WAL-G backup without that record, or one that names a location,
    /// still has to prove which snapshot is its own.
    #[tokio::test]
    async fn a_walg_backup_that_never_ran_is_deletable() {
        let marked = r#"{"engine":"postgres_walg","external_service_id":7,"never_ran":true}"#;
        let unmarked = r#"{"engine":"postgres_walg","external_service_id":7}"#;
        let walg = |metadata: &str, state: &str| temps_entities::backups::Model {
            metadata: metadata.to_string(),
            state: state.to_string(),
            ..failed_backup()
        };
        let child = || temps_entities::external_service_backups::Model {
            state: "failed".to_string(),
            s3_location: String::new(),
            ..make_external_service_backup(1, 55, 7)
        };
        for state in ["failed", "deleting"] {
            let deleted = delete_failed(walg(marked, state), vec![child()]).await;
            assert_eq!(deleted.expect("only its rows exist"), 0, "{state}");
        }

        let mut uploaded = walg(marked, "failed");
        uploaded.s3_location = "s3://test-bucket/backups/external_services/walg".to_string();
        let child_uploaded = temps_entities::external_service_backups::Model {
            s3_location: "s3://test-bucket/backups/external_services/walg".to_string(),
            ..child()
        };
        for (backup, children) in [
            (walg(unmarked, "failed"), vec![child()]),
            (uploaded, vec![child()]),
            (walg(marked, "failed"), vec![child_uploaded]),
        ] {
            let error = delete_failed(backup, children)
                .await
                .expect_err("its snapshot is not proven");
            assert!(
                matches!(&error, BackupError::Unsupported(reason) | BackupError::Validation(reason)
                    if reason.contains("WAL-G")),
                "{error:?}"
            );
        }
    }

    fn failed_backup() -> temps_entities::backups::Model {
        temps_entities::backups::Model {
            id: 55,
            name: "failed-backup".to_string(),
            backup_id: "0f9e3c4a-6b1d-4c2e-9a7f-5d8b2e1c3a40".to_string(),
            schedule_id: Some(9),
            backup_type: "full".to_string(),
            state: "failed".to_string(),
            started_at: Utc::now(),
            finished_at: Some(Utc::now()),
            size_bytes: None,
            file_count: None,
            s3_source_id: 1,
            s3_location: String::new(),
            error_message: Some("upload failed".to_string()),
            metadata: "{}".to_string(),
            checksum: None,
            compression_type: "gzip".to_string(),
            created_by: 1,
            expires_at: None,
            tags: "[]".to_string(),
            schedule_run_id: None,
        }
    }

    /// Delete `backup`, whose child rows are `children`: how many remote objects
    /// went with it.
    async fn delete_failed(
        backup: temps_entities::backups::Model,
        children: Vec<temps_entities::external_service_backups::Model>,
    ) -> Result<u64, BackupError> {
        let mut count_row = std::collections::BTreeMap::new();
        count_row.insert("num_items".to_string(), sea_orm::Value::BigInt(Some(0)));

        let encryption_service =
            Arc::new(EncryptionService::new("test_encryption_key_1234567890ab").unwrap());
        let encrypted_access_key = encryption_service.encrypt_string("test-key").unwrap();
        let encrypted_secret_key = encryption_service.encrypt_string("test-secret").unwrap();
        let s3_source = s3_sources::Model {
            id: 1,
            name: "test-source".to_string(),
            bucket_name: "test-bucket".to_string(),
            bucket_path: "/backups".to_string(),
            access_key_id: encrypted_access_key,
            secret_key: encrypted_secret_key,
            session_token: None,
            credentials_expire_at: None,
            region: "us-east-1".to_string(),
            endpoint: Some("http://localhost:9000".to_string()),
            force_path_style: Some(true),
            is_default: false,
            managed_by_cloud: false,
            lifecycle_reconcile_failed_at: None,
            lifecycle_reconcile_generation: 0,
            worker_credentials: "scoped".to_string(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            backing_service_id: None,
        };

        let deleting_backup = temps_entities::backups::Model {
            state: "deleting".to_string(),
            ..backup.clone()
        };

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                // Phase one: lock + fetch the backup row.
                .append_query_results(vec![vec![backup.clone()]])
                // restore_runs count
                .append_query_results(vec![vec![count_row]])
                // s3_sources lookup
                .append_query_results(vec![vec![s3_source.clone()]])
                .append_query_results(vec![children])
                // state -> "deleting" (UPDATE ... RETURNING), unless it is
                // already, and then phase two: re-lock the tombstone before
                // deleting.
                .append_query_results(vec![vec![deleting_backup.clone()]])
                .append_query_results(vec![vec![deleting_backup]])
                // Final DB row deletion.
                .append_exec_results(vec![MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let service = build_service_for_mock(db).expect("mock service should construct");

        service
            .delete_backup_model(backup)
            .await
            .map(|(_, deleted_objects)| deleted_objects)
    }
}
