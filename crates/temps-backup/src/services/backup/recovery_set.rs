// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Recovery sets, publishing a completed fan-out run as one restorable set.

use super::*;

/// Result of attempting to publish a native whole-instance recovery set for a
/// terminal backup event.
///
/// Fully successful scheduled runs that include a control-plane backup are
/// published, so `temps backup restore` never presents a partial fan-out run
/// as a recoverable instance snapshot. A completed manual control-plane backup
/// ("Run backup") is published on its own: it restores the control plane and
/// carries no managed-service data, which the restore reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoverySetPublication {
    /// Neither part of a schedule run nor a completed manual control-plane
    /// backup: nothing to publish.
    NotScheduled,
    ManualPublished {
        backup_id: String,
    },
    ManualAlreadyPublished {
        backup_id: String,
    },
    Pending {
        schedule_run_id: i64,
    },
    Incomplete {
        schedule_run_id: i64,
        failed_backup_ids: Vec<i32>,
    },
    NoControlPlane {
        schedule_run_id: i64,
    },
    AlreadyPublished {
        schedule_run_id: i64,
        backup_id: String,
    },
    Published {
        schedule_run_id: i64,
        backup_id: String,
    },
    /// The control-plane backup was deleted while it was being published:
    /// nothing was left in the index or beside its artifact.
    Withdrawn {
        backup_id: String,
    },
}

/// How long after it was taken a manual control-plane backup whose
/// completion event was lost is still published by reconciliation.
const MANUAL_RECOVERY_SET_RECONCILE_DAYS: i32 = 7;

impl BackupService {
    async fn sha256_s3_object(
        s3_client: &S3Client,
        bucket: &str,
        location: &str,
    ) -> Result<String, BackupError> {
        use sha2::{Digest, Sha256};
        use tokio::io::AsyncReadExt;

        let key = if let Some(uri) = location.strip_prefix("s3://") {
            let (location_bucket, key) = uri.split_once('/').ok_or_else(|| {
                BackupError::Validation(format!("Invalid S3 backup location '{}'", location))
            })?;
            if location_bucket != bucket {
                return Err(BackupError::Validation(format!(
                    "Backup location bucket '{}' does not match source bucket '{}'",
                    location_bucket, bucket
                )));
            }
            key
        } else {
            location.trim_start_matches('/')
        };
        if key.is_empty() {
            return Err(BackupError::Validation(
                "Control-plane backup location has no object key".to_string(),
            ));
        }

        let response = s3_client
            .get_object()
            .bucket(bucket)
            .key(key)
            .send()
            .await
            .map_err(|error| {
                BackupError::S3(crate::engines::v2_common::describe_sdk_error(
                    "download control-plane backup for integrity hashing",
                    &error,
                ))
            })?;
        let mut reader = response.body.into_async_read();
        let mut hasher = Sha256::new();
        let mut buffer = vec![0_u8; 64 * 1024];
        loop {
            let read = reader
                .read(&mut buffer)
                .await
                .map_err(|error| BackupError::Internal {
                    message: format!(
                        "Failed to hash control-plane backup {}: {}",
                        location, error
                    ),
                })?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        Ok(hex::encode(hasher.finalize()))
    }

    /// Publish the aggregate recovery manifest consumed by `temps backup
    /// restore` once every backup in a fan-out schedule run has completed.
    ///
    /// The executor publishes one terminal event per child. Those events are
    /// intentionally treated as hints: the database is re-read here and is
    /// the source of truth. The operation is idempotent and refuses to publish
    /// when any child failed or is still live.
    pub async fn publish_recovery_set_if_complete(
        &self,
        terminal_backup_id: i32,
    ) -> Result<RecoverySetPublication, BackupError> {
        let terminal_backup = temps_entities::backups::Entity::find_by_id(terminal_backup_id)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| BackupError::NotFound {
                resource: "Backup".to_string(),
                detail: format!("terminal backup row {}", terminal_backup_id),
            })?;

        let Some(schedule_run_id) = terminal_backup.schedule_run_id else {
            return self
                .publish_manual_control_plane_backup(&terminal_backup)
                .await;
        };

        let run_backups = temps_entities::backups::Entity::find()
            .filter(temps_entities::backups::Column::ScheduleRunId.eq(schedule_run_id))
            .order_by_asc(temps_entities::backups::Column::Id)
            .all(self.db.as_ref())
            .await?;

        if run_backups
            .iter()
            .any(|backup| matches!(backup.state.as_str(), "pending" | "running"))
        {
            return Ok(RecoverySetPublication::Pending { schedule_run_id });
        }

        let failed_backup_ids = run_backups
            .iter()
            .filter(|backup| backup.state != "completed")
            .map(|backup| backup.id)
            .collect::<Vec<_>>();
        if !failed_backup_ids.is_empty() {
            return Ok(RecoverySetPublication::Incomplete {
                schedule_run_id,
                failed_backup_ids,
            });
        }

        let mut parsed_metadata = Vec::with_capacity(run_backups.len());
        for backup in &run_backups {
            let metadata =
                serde_json::from_str::<serde_json::Value>(&backup.metadata).map_err(|error| {
                    BackupError::Validation(format!(
                        "Backup {} in schedule run {} has invalid metadata: {}",
                        backup.id, schedule_run_id, error
                    ))
                })?;
            parsed_metadata.push((backup, metadata));
        }

        let Some((control_plane, control_plane_metadata)) =
            parsed_metadata.iter().find(|(_, metadata)| {
                metadata.get("engine").and_then(serde_json::Value::as_str) == Some("control_plane")
            })
        else {
            return Ok(RecoverySetPublication::NoControlPlane { schedule_run_id });
        };

        if control_plane_metadata
            .get("recovery_set_published")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
        {
            return Ok(RecoverySetPublication::AlreadyPublished {
                schedule_run_id,
                backup_id: control_plane.backup_id.clone(),
            });
        }

        let mut service_ids = BTreeSet::new();
        for (backup, metadata) in &parsed_metadata {
            if backup.id == control_plane.id {
                continue;
            }
            let service_id = metadata
                .get("external_service_id")
                .or_else(|| metadata.get("service_id"))
                .and_then(serde_json::Value::as_i64)
                .and_then(|value| i32::try_from(value).ok())
                .ok_or_else(|| {
                    BackupError::Validation(format!(
                        "External-service backup {} in schedule run {} has no service identity",
                        backup.id, schedule_run_id
                    ))
                })?;
            service_ids.insert(service_id);
        }
        let expected_service_ids = control_plane_metadata
            .get("expected_service_ids")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                BackupError::Validation(format!(
                    "Control-plane backup {} in schedule run {} has no expected service snapshot",
                    control_plane.id, schedule_run_id
                ))
            })?
            .iter()
            .map(|value| {
                value
                    .as_i64()
                    .and_then(|id| i32::try_from(id).ok())
                    .ok_or_else(|| {
                        BackupError::Validation(format!(
                            "Control-plane backup {} has an invalid expected service id",
                            control_plane.id
                        ))
                    })
            })
            .collect::<Result<BTreeSet<_>, _>>()?;
        if expected_service_ids != service_ids {
            return Err(BackupError::Validation(format!(
                "Schedule run {} backup coverage mismatch: expected services {:?}, completed services {:?}",
                schedule_run_id, expected_service_ids, service_ids
            )));
        }

        let services = if service_ids.is_empty() {
            Vec::new()
        } else {
            temps_entities::external_services::Entity::find()
                .filter(
                    temps_entities::external_services::Column::Id
                        .is_in(service_ids.iter().copied()),
                )
                .all(self.db.as_ref())
                .await?
        };
        let services_by_id = services
            .into_iter()
            .map(|service| (service.id, service))
            .collect::<BTreeMap<_, _>>();

        let mut external_service_backups = Vec::with_capacity(service_ids.len());
        for (backup, metadata) in &parsed_metadata {
            if backup.id == control_plane.id {
                continue;
            }
            let service_id = metadata
                .get("external_service_id")
                .or_else(|| metadata.get("service_id"))
                .and_then(serde_json::Value::as_i64)
                .and_then(|value| i32::try_from(value).ok())
                .ok_or_else(|| {
                    BackupError::Validation(format!(
                        "External-service backup {} in schedule run {} has no service identity",
                        backup.id, schedule_run_id
                    ))
                })?;
            let service = services_by_id
                .get(&service_id)
                .ok_or_else(|| BackupError::NotFound {
                    resource: "ExternalService".to_string(),
                    detail: format!(
                        "service {} referenced by backup {} in schedule run {}",
                        service_id, backup.id, schedule_run_id
                    ),
                })?;
            external_service_backups.push(json!({
                "backup_id": backup.id,
                "service_id": service_id,
                "s3_location": backup.s3_location,
                "state": backup.state,
                "size_bytes": backup.size_bytes,
                "type": backup.backup_type,
                "metadata": {
                    "service_type": service.service_type,
                    "service_name": service.name,
                }
            }));
        }

        if !self
            .publish_control_plane_manifest(
                control_plane,
                control_plane_metadata,
                Some(schedule_run_id),
                external_service_backups,
            )
            .await?
        {
            return Ok(RecoverySetPublication::Withdrawn {
                backup_id: control_plane.backup_id.clone(),
            });
        }

        Ok(RecoverySetPublication::Published {
            schedule_run_id,
            backup_id: control_plane.backup_id.clone(),
        })
    }

    /// Publish a completed manual control-plane backup as a recovery set of
    /// its own, so `temps backup list` and `temps backup restore` find it
    /// like a scheduled one. Anything else without a schedule run (a manual
    /// managed-service backup, a failed or unfinished backup, a legacy row)
    /// is left alone.
    async fn publish_manual_control_plane_backup(
        &self,
        backup: &Backup,
    ) -> Result<RecoverySetPublication, BackupError> {
        if backup.state != "completed" || backup.schedule_id.is_some() {
            return Ok(RecoverySetPublication::NotScheduled);
        }
        let Ok(metadata) = serde_json::from_str::<serde_json::Value>(&backup.metadata) else {
            return Ok(RecoverySetPublication::NotScheduled);
        };
        if metadata.get("engine").and_then(serde_json::Value::as_str) != Some("control_plane") {
            return Ok(RecoverySetPublication::NotScheduled);
        }
        if metadata
            .get("recovery_set_published")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
        {
            return Ok(RecoverySetPublication::ManualAlreadyPublished {
                backup_id: backup.backup_id.clone(),
            });
        }
        if !self
            .publish_control_plane_manifest(backup, &metadata, None, Vec::new())
            .await?
        {
            return Ok(RecoverySetPublication::Withdrawn {
                backup_id: backup.backup_id.clone(),
            });
        }
        Ok(RecoverySetPublication::ManualPublished {
            backup_id: backup.backup_id.clone(),
        })
    }

    /// Write the authenticated v2 manifest beside `control_plane`'s artifact,
    /// add the backup to the source's `index.json`, then mark the row
    /// published. The marker is written last, so a failure at any step leaves
    /// the backup to be published again by the next event or reconciliation.
    ///
    /// `Ok(false)` when the backup was deleted meanwhile. Deletion commits
    /// its `deleting` tombstone before it touches S3, so the row is read
    /// again after the index write: if it is still completed, any deletion
    /// started later and removes the entry itself; otherwise the manifest
    /// and entry written here are withdrawn. Either way a deleted backup is
    /// never left in the index.
    async fn publish_control_plane_manifest(
        &self,
        control_plane: &Backup,
        control_plane_metadata: &serde_json::Value,
        schedule_run_id: Option<i64>,
        external_service_backups: Vec<serde_json::Value>,
    ) -> Result<bool, BackupError> {
        let s3_source = temps_entities::s3_sources::Entity::find_by_id(control_plane.s3_source_id)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| BackupError::NotFound {
                resource: "S3Source".to_string(),
                detail: format!(
                    "source {} referenced by recovery set {}",
                    control_plane.s3_source_id, control_plane.backup_id
                ),
            })?;
        let s3_client = self.create_s3_client(&s3_source).await?;
        let control_plane_sha256 = Self::sha256_s3_object(
            &s3_client,
            &s3_source.bucket_name,
            &control_plane.s3_location,
        )
        .await?;

        // Server configuration contains the instance encryption key and other
        // credentials. Legacy manifests wrote it in plaintext. New recovery
        // sets encrypt it with a key derived from the S3 secret already needed
        // to download the backup, so bucket contents alone do not expose it.
        let server_config = yaml_serde::to_string(&self.config_service.get_server_config())
            .map_err(|error| {
                BackupError::Configuration(format!(
                    "Failed to serialize server config for recovery set {}: {}",
                    control_plane.backup_id, error
                ))
            })?;
        let s3_secret = self
            .encryption_service
            .decrypt_string(&s3_source.secret_key)
            .map_err(|error| {
                BackupError::Configuration(format!(
                    "Failed to decrypt S3 secret for recovery set {}: {}",
                    control_plane.backup_id, error
                ))
            })?;
        // Argon2id with a fresh salt per ciphertext (F-009); the CLI still accepts
        // legacy SHA-256-keyed manifests written by older servers.
        let encrypted_server_config =
            temps_core::EncryptionService::encrypt_string_with_password(&s3_secret, &server_config)
                .map_err(|error| BackupError::Internal {
                    message: format!(
                        "Failed to encrypt server config for recovery set {}: {}",
                        control_plane.backup_id, error
                    ),
                })?;

        let mut metadata = json!({
            "recovery_set_version": 2,
            "complete": true,
            "schedule_run_id": schedule_run_id,
            "backup_id": control_plane.backup_id,
            "name": control_plane.name,
            "type": control_plane.backup_type,
            "created_at": control_plane.started_at.to_rfc3339(),
            "created_by": control_plane.created_by,
            "size_bytes": control_plane.size_bytes.unwrap_or(0),
            "compression_type": control_plane.compression_type,
            "source": {
                "id": s3_source.id,
                "name": s3_source.name,
                "bucket": s3_source.bucket_name,
                "path": s3_source.bucket_path,
            },
            "schedule_id": control_plane.schedule_id,
            "state": control_plane.state,
            "tags": serde_json::from_str::<Vec<String>>(&control_plane.tags).unwrap_or_default(),
            "checksum": control_plane.checksum,
            "artifact_sha256": control_plane_sha256,
            "server_config_encrypted": encrypted_server_config,
            "server_config_encryption": "aes-256-gcm+s3-secret-argon2id",
            "external_service_backups": external_service_backups,
            "metadata": control_plane_metadata,
        });
        let authenticated_payload = serde_json::to_string(&metadata)?;
        let manifest_authentication = temps_core::EncryptionService::encrypt_string_with_password(
            &s3_secret,
            &authenticated_payload,
        )
        .map_err(|error| BackupError::Internal {
            message: format!(
                "Failed to authenticate recovery manifest {}: {}",
                control_plane.backup_id, error
            ),
        })?;
        metadata["manifest_authentication"] = json!(manifest_authentication);
        let metadata_key =
            crate::engines::v2_common::derive_metadata_key(&control_plane.s3_location);
        if !self.backup_is_still_completed(control_plane.id).await? {
            return Ok(false);
        }
        s3_client
            .put_object()
            .bucket(&s3_source.bucket_name)
            .key(&metadata_key)
            .body(serde_json::to_vec(&metadata)?.into())
            .content_type("application/json")
            .send()
            .await
            .map_err(|error| {
                BackupError::S3(crate::engines::v2_common::describe_sdk_error(
                    "put recovery metadata",
                    &error,
                ))
            })?;
        self.update_backup_index(&s3_client, &s3_source, control_plane)
            .await?;
        if !self.backup_is_still_completed(control_plane.id).await? {
            self.withdraw_published_backup(&s3_client, &s3_source, control_plane, &metadata_key)
                .await?;
            return Ok(false);
        }

        let mut updated_metadata =
            control_plane_metadata.as_object().cloned().ok_or_else(|| {
                BackupError::Validation(format!(
                    "Control-plane backup {} metadata is not a JSON object",
                    control_plane.id
                ))
            })?;
        updated_metadata.insert(
            "recovery_set_published".to_string(),
            serde_json::Value::Bool(true),
        );
        updated_metadata.insert(
            "recovery_set_version".to_string(),
            serde_json::Value::Number(2.into()),
        );
        let mut active = (*control_plane).clone().into_active_model();
        active.metadata = Set(serde_json::Value::Object(updated_metadata).to_string());
        active.update(self.db.as_ref()).await?;
        Ok(true)
    }

    /// Whether backup `id` still exists and is completed, as opposed to
    /// deleted or being deleted.
    async fn backup_is_still_completed(&self, id: i32) -> Result<bool, BackupError> {
        Ok(temps_entities::backups::Entity::find_by_id(id)
            .one(self.db.as_ref())
            .await?
            .is_some_and(|row| row.state == "completed"))
    }

    /// Undo a publication whose backup was deleted while it ran: remove its
    /// index entry and the manifest written beside the (deleted) artifact.
    async fn withdraw_published_backup(
        &self,
        s3_client: &S3Client,
        s3_source: &temps_entities::s3_sources::Model,
        control_plane: &Backup,
        metadata_key: &str,
    ) -> Result<(), BackupError> {
        warn!(
            backup_id = %control_plane.backup_id,
            "Control-plane backup was deleted while it was being published; withdrawing it from the recovery index"
        );
        self.remove_backup_from_index(s3_client, s3_source, &control_plane.backup_id)
            .await?;
        if let Err(error) = s3_client
            .delete_object()
            .bucket(&s3_source.bucket_name)
            .key(metadata_key)
            .send()
            .await
        {
            warn!(
                backup_id = %control_plane.backup_id,
                metadata_key,
                error = %crate::engines::v2_common::describe_sdk_error("delete recovery metadata", &error),
                "Could not remove the manifest of a deleted control-plane backup"
            );
        }
        Ok(())
    }

    /// Heal terminal events lost to process restarts or broadcast lag. The
    /// marker on the control-plane row keeps this bounded to unpublished
    /// successful runs; each invocation processes at most 100 candidates.
    ///
    /// Manual control-plane backups are picked up only within
    /// [`MANUAL_RECOVERY_SET_RECONCILE_DAYS`] of being taken. A manifest
    /// carries the server configuration current when it is published, so an
    /// old manual backup is not published long after the fact with
    /// configuration it was never taken with.
    pub async fn reconcile_completed_recovery_sets(&self) -> Result<(), BackupError> {
        #[derive(FromQueryResult)]
        struct Candidate {
            id: i32,
        }

        let candidates = Candidate::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            r#"
SELECT cp.id
  FROM backups cp
 WHERE cp.state = 'completed'
   AND cp.metadata::jsonb ->> 'engine' = 'control_plane'
   AND COALESCE((cp.metadata::jsonb ->> 'recovery_set_published')::boolean, false) = false
   AND (
       (cp.schedule_run_id IS NOT NULL
        AND NOT EXISTS (
            SELECT 1
              FROM backups sibling
             WHERE sibling.schedule_run_id = cp.schedule_run_id
               AND sibling.state <> 'completed'
        ))
       OR (cp.schedule_run_id IS NULL
           AND cp.schedule_id IS NULL
           AND cp.started_at > NOW() - make_interval(days => $1))
   )
 ORDER BY cp.id DESC
 LIMIT 100
            "#,
            [MANUAL_RECOVERY_SET_RECONCILE_DAYS.into()],
        ))
        .all(self.db.as_ref())
        .await?;

        for candidate in candidates {
            match self.publish_recovery_set_if_complete(candidate.id).await {
                Ok(RecoverySetPublication::Published {
                    schedule_run_id,
                    backup_id,
                }) => info!(
                    schedule_run_id,
                    backup_id, "Published recovered native recovery-set manifest"
                ),
                Ok(RecoverySetPublication::ManualPublished { backup_id }) => info!(
                    backup_id,
                    "Published recovered manifest for a manual control-plane backup"
                ),
                Ok(_) => {}
                Err(error) => warn!(
                    backup_id = candidate.id,
                    error = %error,
                    "Failed to reconcile native recovery-set manifest"
                ),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};

    #[tokio::test]
    async fn recovery_set_waits_for_every_fan_out_child() {
        let mut control_plane = make_test_backup_model(100);
        control_plane.schedule_id = Some(5);
        control_plane.schedule_run_id = Some(50);
        control_plane.metadata = serde_json::json!({"engine": "control_plane"}).to_string();

        let mut service_backup = make_test_backup_model(101);
        service_backup.schedule_id = Some(5);
        service_backup.schedule_run_id = Some(50);
        service_backup.state = "running".to_string();
        service_backup.metadata =
            serde_json::json!({"engine": "postgres_pgdump", "service_id": 7}).to_string();

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![control_plane.clone()]])
                .append_query_results(vec![vec![control_plane, service_backup]])
                .into_connection(),
        );
        let service = make_scope_test_service(db);

        let outcome = service
            .publish_recovery_set_if_complete(100)
            .await
            .expect("live siblings should produce a typed pending outcome");

        assert_eq!(
            outcome,
            RecoverySetPublication::Pending {
                schedule_run_id: 50
            }
        );
    }

    #[tokio::test]
    async fn recovery_set_refuses_partial_fan_out_run() {
        let mut control_plane = make_test_backup_model(110);
        control_plane.schedule_id = Some(6);
        control_plane.schedule_run_id = Some(60);
        control_plane.metadata = serde_json::json!({"engine": "control_plane"}).to_string();

        let mut failed_service = make_test_backup_model(111);
        failed_service.schedule_id = Some(6);
        failed_service.schedule_run_id = Some(60);
        failed_service.state = "failed".to_string();
        failed_service.error_message = Some("container missing".to_string());
        failed_service.metadata =
            serde_json::json!({"engine": "postgres_pgdump", "service_id": 8}).to_string();

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![failed_service.clone()]])
                .append_query_results(vec![vec![control_plane, failed_service]])
                .into_connection(),
        );
        let service = make_scope_test_service(db);

        let outcome = service
            .publish_recovery_set_if_complete(111)
            .await
            .expect("failed siblings should produce a typed incomplete outcome");

        assert_eq!(
            outcome,
            RecoverySetPublication::Incomplete {
                schedule_run_id: 60,
                failed_backup_ids: vec![111],
            }
        );
    }

    #[tokio::test]
    async fn recovery_set_requires_a_control_plane_backup() {
        let mut service_backup = make_test_backup_model(120);
        service_backup.schedule_id = Some(7);
        service_backup.schedule_run_id = Some(70);
        service_backup.metadata =
            serde_json::json!({"engine": "redis", "service_id": 9}).to_string();

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![service_backup.clone()]])
                .append_query_results(vec![vec![service_backup]])
                .into_connection(),
        );
        let service = make_scope_test_service(db);

        let outcome = service
            .publish_recovery_set_if_complete(120)
            .await
            .expect("service-only schedules are valid but not whole-instance recovery sets");

        assert_eq!(
            outcome,
            RecoverySetPublication::NoControlPlane {
                schedule_run_id: 70
            }
        );
    }

    #[tokio::test]
    async fn recovery_set_requires_exact_expected_service_coverage() {
        let mut control_plane = make_test_backup_model(125);
        control_plane.schedule_id = Some(7);
        control_plane.schedule_run_id = Some(75);
        control_plane.metadata = serde_json::json!({
            "engine": "control_plane",
            "expected_service_ids": [9]
        })
        .to_string();

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![control_plane.clone()]])
                .append_query_results(vec![vec![control_plane]])
                .into_connection(),
        );
        let service = make_scope_test_service(db);

        let error = service
            .publish_recovery_set_if_complete(125)
            .await
            .expect_err("missing expected service backups must prevent publication");

        assert!(
            matches!(error, BackupError::Validation(message) if message.contains("coverage mismatch"))
        );
    }

    /// A control-plane-only run has no service backups and expects none: its
    /// coverage matches, so publication goes on to the destination (here the
    /// source row is missing, which stops it before any S3 call) instead of
    /// treating the run as incomplete or empty.
    #[tokio::test]
    async fn recovery_set_accepts_a_run_with_only_the_control_plane() {
        let mut control_plane = make_test_backup_model(140);
        control_plane.schedule_id = Some(9);
        control_plane.schedule_run_id = Some(90);
        control_plane.s3_source_id = 33;
        control_plane.metadata = serde_json::json!({
            "engine": "control_plane",
            "expected_service_ids": []
        })
        .to_string();

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![control_plane.clone()]])
                .append_query_results(vec![vec![control_plane]])
                .append_query_results(vec![Vec::<temps_entities::s3_sources::Model>::new()])
                .into_connection(),
        );
        let service = make_scope_test_service(db);

        let error = service
            .publish_recovery_set_if_complete(140)
            .await
            .expect_err("the mock has no S3 source to publish to");

        match error {
            BackupError::NotFound { resource, detail } => {
                assert_eq!(resource, "S3Source");
                assert!(detail.contains("33"), "{detail}");
            }
            other => panic!("expected the run to reach publication, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn recovery_set_publication_is_idempotent() {
        let mut control_plane = make_test_backup_model(130);
        control_plane.schedule_id = Some(8);
        control_plane.schedule_run_id = Some(80);
        control_plane.metadata = serde_json::json!({
            "engine": "control_plane",
            "recovery_set_published": true,
            "recovery_set_version": 2
        })
        .to_string();

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![control_plane.clone()]])
                .append_query_results(vec![vec![control_plane]])
                .into_connection(),
        );
        let service = make_scope_test_service(db);

        let outcome = service
            .publish_recovery_set_if_complete(130)
            .await
            .expect("already-published recovery sets should be a no-op");

        assert_eq!(
            outcome,
            RecoverySetPublication::AlreadyPublished {
                schedule_run_id: 80,
                backup_id: "uuid-130".to_string(),
            }
        );
    }

    // ── Manual control-plane backups (#2484) ────────────────────────────

    fn manual_backup(id: i32, state: &str, metadata: serde_json::Value) -> Backup {
        let mut backup = make_test_backup_model(id);
        backup.state = state.to_string();
        backup.metadata = metadata.to_string();
        backup
    }

    async fn publish_with_single_row(backup: Backup) -> RecoverySetPublication {
        let id = backup.id;
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![backup]])
                .into_connection(),
        );
        make_scope_test_service(db)
            .publish_recovery_set_if_complete(id)
            .await
            .expect("a manual backup yields a typed outcome")
    }

    /// Only a completed manual control-plane backup is published; nothing is
    /// read beyond the backup row for the others (the mock holds one result).
    #[tokio::test]
    async fn manual_backups_that_are_not_restorable_control_planes_are_left_alone() {
        let cases = [
            manual_backup(
                200,
                "failed",
                serde_json::json!({"engine": "control_plane"}),
            ),
            manual_backup(
                201,
                "running",
                serde_json::json!({"engine": "control_plane"}),
            ),
            manual_backup(
                202,
                "completed",
                serde_json::json!({"engine": "redis", "external_service_id": 3}),
            ),
            {
                let mut legacy = manual_backup(
                    203,
                    "completed",
                    serde_json::json!({"engine": "control_plane"}),
                );
                legacy.schedule_id = Some(4);
                legacy
            },
            {
                let mut unreadable = make_test_backup_model(204);
                unreadable.metadata = "not json".to_string();
                unreadable
            },
        ];
        for backup in cases {
            let id = backup.id;
            assert_eq!(
                publish_with_single_row(backup).await,
                RecoverySetPublication::NotScheduled,
                "backup {id}"
            );
        }
    }

    #[tokio::test]
    async fn published_manual_backup_is_not_published_again() {
        let backup = manual_backup(
            210,
            "completed",
            serde_json::json!({"engine": "control_plane", "recovery_set_published": true}),
        );
        assert_eq!(
            publish_with_single_row(backup).await,
            RecoverySetPublication::ManualAlreadyPublished {
                backup_id: "uuid-210".to_string()
            }
        );
    }

    struct RustfsFixture {
        _container: testcontainers::ContainerAsync<testcontainers::GenericImage>,
        test_db: temps_test_utils::TestDatabase,
        service: BackupService,
        client: S3Client,
        source: temps_entities::s3_sources::Model,
    }

    /// A RustFS bucket, a migrated database with an S3 source pointing at it,
    /// and a service over both. `None` when Docker is unavailable.
    async fn rustfs_fixture(bucket: &str) -> Option<RustfsFixture> {
        use temps_core::secret_string::SecretString;
        use testcontainers::runners::AsyncRunner;

        let docker = bollard::Docker::connect_with_local_defaults().ok()?;
        if let Err(error) = docker.ping().await {
            println!("Docker daemon not reachable, skipping test: {error}");
            return None;
        }
        let container = crate::test_rustfs::rustfs_container_request()
            .start()
            .await
            .expect("start RustFS");
        let port = container
            .get_host_port_ipv4(crate::test_rustfs::RUSTFS_S3_PORT)
            .await
            .expect("RustFS port");
        crate::test_rustfs::wait_for_rustfs_ready(port)
            .await
            .expect("RustFS healthy");
        let endpoint = format!("http://localhost:{port}");
        let config = aws_sdk_s3::config::Builder::new()
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
            .region(aws_sdk_s3::config::Region::new("us-east-1"))
            .credentials_provider(aws_sdk_s3::config::Credentials::new(
                crate::test_rustfs::RUSTFS_ACCESS_KEY,
                crate::test_rustfs::RUSTFS_SECRET_KEY,
                None,
                None,
                "test",
            ))
            .endpoint_url(&endpoint)
            .force_path_style(true)
            .http_client(crate::engines::v2_common::bundled_roots_http_client())
            .build();
        let client = S3Client::from_conf(config);
        client
            .create_bucket()
            .bucket(bucket)
            .send()
            .await
            .expect("create bucket");

        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .expect("test database");
        let server_config = temps_config::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            test_db.database_url.clone(),
            None,
            None,
        )
        .expect("server config");
        let service = BackupService::new(
            test_db.db.clone(),
            create_mock_external_service_manager(test_db.db.clone()),
            create_mock_alarm_service(),
            Arc::new(temps_config::ConfigService::new(
                Arc::new(server_config),
                test_db.db.clone(),
            )),
            Arc::new(
                temps_core::EncryptionService::new("test_encryption_key_1234567890ab")
                    .expect("encryption service"),
            ),
            Arc::new(NoopJobQueue),
        );
        let source = service
            .create_s3_source(CreateS3SourceRequest {
                name: "recovery-index-source".to_string(),
                bucket_name: bucket.to_string(),
                bucket_path: "/instance".to_string(),
                access_key_id: SecretString::new(crate::test_rustfs::RUSTFS_ACCESS_KEY),
                secret_key: crate::test_rustfs::RUSTFS_SECRET_KEY.into(),
                region: "us-east-1".to_string(),
                endpoint: Some(endpoint),
                force_path_style: Some(true),
                is_default: None,
                backing_service_id: None,
                worker_credentials: None,
                use_tls: None,
            })
            .await
            .expect("create S3 source");
        Some(RustfsFixture {
            _container: container,
            test_db,
            service,
            client,
            source,
        })
    }

    async fn read_index(fixture: &RustfsFixture) -> serde_json::Value {
        let body = fixture
            .client
            .get_object()
            .bucket(&fixture.source.bucket_name)
            .key("instance/backups/index.json")
            .send()
            .await
            .expect("index.json exists")
            .body
            .collect()
            .await
            .expect("read index body")
            .into_bytes();
        serde_json::from_slice(&body).expect("index.json is valid JSON")
    }

    fn index_backup_ids(index: &serde_json::Value) -> BTreeSet<String> {
        index["backups"]
            .as_array()
            .expect("backups array")
            .iter()
            .map(|entry| entry["backup_id"].as_str().expect("backup_id").to_string())
            .collect()
    }

    /// "Run backup" on the control plane leaves a completed row with no
    /// schedule run. Its completion event must publish the same manifest and
    /// index entry a scheduled run gets, so `temps backup restore` finds it.
    #[tokio::test]
    async fn integration_manual_control_plane_backup_is_published_to_the_index() {
        use sea_orm::{ActiveModelTrait, ActiveValue::Set, IntoActiveModel};

        let Some(fixture) = rustfs_fixture("manual-recovery-set").await else {
            return;
        };
        let db = fixture.test_db.db.clone();
        let user = temps_entities::users::ActiveModel {
            name: Set("Manual backup operator".into()),
            email: Set(format!("manual-backup-{}@example.invalid", Uuid::new_v4())),
            password_hash: Set(None),
            email_verified: Set(true),
            must_change_password: Set(false),
            mfa_enabled: Set(false),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert user");

        let backup_uuid = Uuid::new_v4().to_string();
        let artifact_key = format!("instance/backups/2026/01/02/{backup_uuid}/backup.sql.gz");
        let artifact = b"-- control plane dump\n".to_vec();
        fixture
            .client
            .put_object()
            .bucket(&fixture.source.bucket_name)
            .key(&artifact_key)
            .body(artifact.clone().into())
            .send()
            .await
            .expect("upload artifact");

        let mut row = make_test_backup_model(0);
        row.backup_id = backup_uuid.clone();
        row.name = "Manual backup".to_string();
        row.s3_source_id = fixture.source.id;
        row.s3_location = artifact_key.clone();
        row.created_by = user.id;
        row.size_bytes = None;
        row.metadata =
            serde_json::json!({"engine": "control_plane", "async_runner": true}).to_string();
        let mut active = row.into_active_model();
        active.id = sea_orm::ActiveValue::NotSet;
        let row = active.insert(db.as_ref()).await.expect("insert backup row");

        let outcome = fixture
            .service
            .publish_recovery_set_if_complete(row.id)
            .await
            .expect("publish manual backup");
        assert_eq!(
            outcome,
            RecoverySetPublication::ManualPublished {
                backup_id: backup_uuid.clone()
            }
        );

        let index = read_index(&fixture).await;
        let entry = index["backups"]
            .as_array()
            .expect("backups array")
            .iter()
            .find(|entry| entry["backup_id"] == backup_uuid.as_str())
            .expect("the manual backup is in index.json");
        assert_eq!(entry["location"], artifact_key.as_str());
        // A missing size is written as 0: the CLI parses it as a number.
        assert_eq!(entry["size_bytes"], 0);

        let metadata_key = format!("instance/backups/2026/01/02/{backup_uuid}/metadata.json");
        assert_eq!(entry["metadata_location"], metadata_key.as_str());
        let manifest: serde_json::Value = serde_json::from_slice(
            &fixture
                .client
                .get_object()
                .bucket(&fixture.source.bucket_name)
                .key(&metadata_key)
                .send()
                .await
                .expect("manifest exists")
                .body
                .collect()
                .await
                .expect("read manifest")
                .into_bytes(),
        )
        .expect("manifest is JSON");
        assert_eq!(manifest["recovery_set_version"], 2);
        assert_eq!(manifest["complete"], true);
        assert_eq!(manifest["backup_id"], backup_uuid.as_str());
        assert!(manifest["schedule_run_id"].is_null());
        assert_eq!(manifest["external_service_backups"], serde_json::json!([]));
        assert!(manifest["server_config_encrypted"].is_string());
        assert!(manifest["manifest_authentication"].is_string());
        {
            use sha2::{Digest, Sha256};
            assert_eq!(
                manifest["artifact_sha256"],
                hex::encode(Sha256::digest(&artifact)).as_str()
            );
        }

        let stored = temps_entities::backups::Entity::find_by_id(row.id)
            .one(db.as_ref())
            .await
            .expect("read row")
            .expect("row exists");
        let stored_metadata: serde_json::Value =
            serde_json::from_str(&stored.metadata).expect("metadata JSON");
        assert_eq!(stored_metadata["recovery_set_published"], true);
        assert_eq!(stored_metadata["engine"], "control_plane");

        // A second event for the same backup changes nothing.
        assert_eq!(
            fixture
                .service
                .publish_recovery_set_if_complete(row.id)
                .await
                .expect("republish"),
            RecoverySetPublication::ManualAlreadyPublished {
                backup_id: backup_uuid
            }
        );
    }

    /// Writers that update the index at the same moment (a scheduled run
    /// finishing while a manual backup does, or a deletion) must all land:
    /// no entry is lost and the index stays valid JSON.
    #[tokio::test]
    async fn integration_concurrent_index_updates_keep_every_entry() {
        let Some(fixture) = rustfs_fixture("concurrent-index").await else {
            return;
        };
        // Start from an existing index so every writer uses If-Match.
        let seed = make_test_backup_model(1);
        fixture
            .service
            .update_backup_index(&fixture.client, &fixture.source, &seed)
            .await
            .expect("seed index");

        const WRITERS: i32 = 12;
        let backups: Vec<Backup> = (100..100 + WRITERS)
            .map(|id| {
                let mut backup = make_test_backup_model(id);
                backup.backup_id = format!("concurrent-{id}");
                backup.s3_location = format!("instance/backups/{id}/backup.sql.gz");
                backup
            })
            .collect();
        let results = futures::future::join_all(backups.iter().map(|backup| {
            fixture
                .service
                .update_backup_index(&fixture.client, &fixture.source, backup)
        }))
        .await;
        for (backup, result) in backups.iter().zip(&results) {
            assert!(
                result.is_ok(),
                "writer for {} failed: {:?}",
                backup.backup_id,
                result
            );
        }

        let ids = index_backup_ids(&read_index(&fixture).await);
        let mut expected: BTreeSet<String> = backups
            .iter()
            .map(|backup| backup.backup_id.clone())
            .collect();
        expected.insert(seed.backup_id.clone());
        assert_eq!(ids, expected);

        // Concurrent removals and additions interleave the same way.
        let removals = backups.iter().take(4).map(|backup| {
            fixture.service.remove_backup_from_index(
                &fixture.client,
                &fixture.source,
                &backup.backup_id,
            )
        });
        let additions: Vec<Backup> = (200..204)
            .map(|id| {
                let mut backup = make_test_backup_model(id);
                backup.backup_id = format!("concurrent-{id}");
                backup
            })
            .collect();
        let (removed, added) = tokio::join!(
            futures::future::join_all(removals),
            futures::future::join_all(additions.iter().map(|backup| {
                fixture
                    .service
                    .update_backup_index(&fixture.client, &fixture.source, backup)
            }))
        );
        assert!(removed.iter().chain(added.iter()).all(Result::is_ok));
        let ids = index_backup_ids(&read_index(&fixture).await);
        for backup in backups.iter().take(4) {
            expected.remove(&backup.backup_id);
        }
        for backup in &additions {
            expected.insert(backup.backup_id.clone());
        }
        assert_eq!(ids, expected);
    }

    /// A completed manual control-plane backup row with its artifact in the
    /// fixture's bucket.
    async fn insert_manual_control_plane_backup(fixture: &RustfsFixture) -> Backup {
        use sea_orm::{ActiveModelTrait, ActiveValue::Set, IntoActiveModel};

        let db = fixture.test_db.db.clone();
        let user = temps_entities::users::ActiveModel {
            name: Set("Manual backup operator".into()),
            email: Set(format!("manual-backup-{}@example.invalid", Uuid::new_v4())),
            password_hash: Set(None),
            email_verified: Set(true),
            must_change_password: Set(false),
            mfa_enabled: Set(false),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert user");
        let backup_uuid = Uuid::new_v4().to_string();
        let artifact_key = format!("instance/backups/2026/01/02/{backup_uuid}/backup.sql.gz");
        fixture
            .client
            .put_object()
            .bucket(&fixture.source.bucket_name)
            .key(&artifact_key)
            .body(b"-- control plane dump\n".to_vec().into())
            .send()
            .await
            .expect("upload artifact");
        let mut row = make_test_backup_model(0);
        row.backup_id = backup_uuid;
        row.name = "Manual backup".to_string();
        row.s3_source_id = fixture.source.id;
        row.s3_location = artifact_key;
        row.created_by = user.id;
        row.metadata = serde_json::json!({"engine": "control_plane"}).to_string();
        let mut active = row.into_active_model();
        active.id = sea_orm::ActiveValue::NotSet;
        active.insert(db.as_ref()).await.expect("insert backup row")
    }

    async fn object_exists(fixture: &RustfsFixture, key: &str) -> bool {
        fixture
            .client
            .head_object()
            .bucket(&fixture.source.bucket_name)
            .key(key)
            .send()
            .await
            .is_ok()
    }

    /// A backup deleted while it is being published is never left in the
    /// index: publication checks the row before writing, and withdraws what
    /// it wrote when the row is gone or deleting afterwards.
    #[tokio::test]
    async fn integration_backup_deleted_during_publication_is_not_left_in_the_index() {
        use sea_orm::{ActiveModelTrait, ActiveValue::Set, IntoActiveModel};

        let Some(fixture) = rustfs_fixture("deleted-during-publication").await else {
            return;
        };
        let db = fixture.test_db.db.clone();

        // Deletion tombstoned the row after publication read it.
        let deleting = insert_manual_control_plane_backup(&fixture).await;
        let mut tombstone = deleting.clone().into_active_model();
        tombstone.state = Set("deleting".to_string());
        tombstone.update(db.as_ref()).await.expect("tombstone");
        let metadata: serde_json::Value =
            serde_json::from_str(&deleting.metadata).expect("metadata JSON");
        let published = fixture
            .service
            .publish_control_plane_manifest(&deleting, &metadata, None, Vec::new())
            .await
            .expect("publication of a deleting backup");
        assert!(!published, "a deleting backup is not published");
        let deleting_manifest =
            crate::engines::v2_common::derive_metadata_key(&deleting.s3_location);
        assert!(!object_exists(&fixture, &deleting_manifest).await);
        assert!(
            !object_exists(&fixture, "instance/backups/index.json").await,
            "no index entry was written"
        );

        // Deletion finished after publication wrote the index: the entry and
        // manifest are withdrawn, and other backups stay listed.
        let deleted = insert_manual_control_plane_backup(&fixture).await;
        let kept = insert_manual_control_plane_backup(&fixture).await;
        for backup in [&deleted, &kept] {
            assert_eq!(
                fixture
                    .service
                    .publish_recovery_set_if_complete(backup.id)
                    .await
                    .expect("publish"),
                RecoverySetPublication::ManualPublished {
                    backup_id: backup.backup_id.clone()
                }
            );
        }
        let deleted_manifest = crate::engines::v2_common::derive_metadata_key(&deleted.s3_location);
        assert!(object_exists(&fixture, &deleted_manifest).await);
        fixture
            .service
            .withdraw_published_backup(
                &fixture.client,
                &fixture.source,
                &deleted,
                &deleted_manifest,
            )
            .await
            .expect("withdraw");
        assert_eq!(
            index_backup_ids(&read_index(&fixture).await),
            BTreeSet::from([kept.backup_id.clone()])
        );
        assert!(!object_exists(&fixture, &deleted_manifest).await);
        assert!(
            object_exists(
                &fixture,
                &crate::engines::v2_common::derive_metadata_key(&kept.s3_location)
            )
            .await
        );
    }

    /// An index that exists but is not JSON is reported, never replaced:
    /// replacing it would drop every backup it lists.
    #[tokio::test]
    async fn integration_unreadable_index_is_left_unchanged() {
        let Some(fixture) = rustfs_fixture("unreadable-index").await else {
            return;
        };
        fixture
            .client
            .put_object()
            .bucket(&fixture.source.bucket_name)
            .key("instance/backups/index.json")
            .body(b"{\"backups\": [".to_vec().into())
            .send()
            .await
            .expect("write truncated index");
        let error = fixture
            .service
            .update_backup_index(&fixture.client, &fixture.source, &make_test_backup_model(9))
            .await
            .expect_err("a truncated index must not be overwritten");
        assert!(
            error
                .to_string()
                .contains("s3://unreadable-index/instance/backups/index.json is not valid JSON"),
            "{error}"
        );
        let body = fixture
            .client
            .get_object()
            .bucket(&fixture.source.bucket_name)
            .key("instance/backups/index.json")
            .send()
            .await
            .expect("index still exists")
            .body
            .collect()
            .await
            .expect("read index")
            .into_bytes();
        assert_eq!(&body[..], b"{\"backups\": [");
    }
}
