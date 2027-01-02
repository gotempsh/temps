// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! S3 sources, CRUD, connection tests, client construction and bucket
//! verification.

use super::*;

impl BackupService {
    pub(super) async fn create_s3_client(&self, s3_source: &S3Source) -> Result<S3Client> {
        // Decrypt credentials before using them
        let decrypted_access_key = self
            .encryption_service
            .decrypt_string(&s3_source.access_key_id)
            .map_err(|e| anyhow::anyhow!("Failed to decrypt access key: {}", e))?;

        let decrypted_secret_key = self
            .encryption_service
            .decrypt_string(&s3_source.secret_key)
            .map_err(|e| anyhow::anyhow!("Failed to decrypt secret key: {}", e))?;

        // `None` for a long-lived credential — the third argument stays exactly
        // what it was for every operator-configured source. `Some` only for a
        // temporary one, which SigV4 rejects without its session token.
        let decrypted_session_token = temps_entities::s3_sources::decrypt_session_token(
            self.encryption_service.as_ref(),
            s3_source,
        )
        .map_err(|e| anyhow::anyhow!("Failed to decrypt session token: {}", e))?;

        let creds = aws_sdk_s3::config::Credentials::new(
            decrypted_access_key,
            decrypted_secret_key,
            decrypted_session_token,
            None,
            "backup-service",
        );

        // Default to path style for MinIO and other S3-compatible stores;
        // forced for an IP endpoint or a managed store, exactly as WAL-G
        // receives it.
        let config = crate::engines::v2_common::s3_config_builder(
            &s3_source.region,
            s3_source.effective_path_style(true).force_path_style,
            creds,
            s3_source.endpoint.as_deref(),
        )
        .build();

        Ok(S3Client::from_conf(config))
    }

    /// Create S3 client from request (before persistence)
    async fn create_s3_client_from_request(
        &self,
        request: &CreateS3SourceRequest,
    ) -> Result<S3Client, BackupError> {
        let creds = aws_sdk_s3::config::Credentials::new(
            request.access_key_id.expose().to_string(),
            request.secret_key.expose().to_string(),
            None,
            None,
            "backup-service",
        );

        let config = crate::engines::v2_common::s3_config_builder(
            &request.region,
            temps_core::s3_endpoint::effective_path_style(
                request.endpoint.as_deref(),
                request.force_path_style.unwrap_or(true),
                request.backing_service_id.is_some(),
            )
            .force_path_style,
            creds,
            request.endpoint.as_deref(),
        )
        // This client only verifies a destination while an operator
        // waits; bound it so an endpoint that never answers cannot hold
        // the request open.
        .timeout_config(
            aws_sdk_s3::config::timeout::TimeoutConfig::builder()
                .operation_timeout(crate::services::s3_probe::S3_PROBE_OPERATION_TIMEOUT)
                .build(),
        )
        .build();
        Ok(S3Client::from_conf(config))
    }

    /// Verify that the destination described by `request` is reachable and
    /// accepts its credentials, classifying the failure when it is not.
    async fn verify_s3_destination(
        &self,
        request: &CreateS3SourceRequest,
        on_missing: crate::services::s3_probe::MissingBucket,
    ) -> Result<(), BackupError> {
        let client = self.create_s3_client_from_request(request).await?;
        verify_s3_bucket(
            &client,
            request.endpoint.as_deref(),
            &request.region,
            &request.bucket_name,
            on_missing,
        )
        .await
    }

    /// List all S3 sources
    pub async fn list_s3_sources(
        &self,
    ) -> Result<Vec<temps_entities::s3_sources::Model>, BackupError> {
        let sources = temps_entities::s3_sources::Entity::find()
            .all(self.db.as_ref())
            .await?;

        debug!("Listed {} S3 sources", sources.len());
        Ok(sources)
    }

    /// Create a new S3 source
    pub async fn create_s3_source(
        &self,
        request: CreateS3SourceRequest,
    ) -> Result<temps_entities::s3_sources::Model, BackupError> {
        // Validate the request
        if request.name.is_empty() {
            return Err(BackupError::Validation(
                "S3 source name cannot be empty".into(),
            ));
        }
        let mut request = request;
        self.fill_from_backing_service(&mut request).await?;
        // Store, verify and hand out one string: the endpoint with its
        // scheme spelled out, so no client has to guess it.
        normalize_filled_endpoint(&mut request)?;

        if let Some(service_id) = request.backing_service_id {
            let backing_service = temps_entities::external_services::Entity::find_by_id(service_id)
                .one(self.db.as_ref())
                .await?
                .ok_or_else(|| {
                    BackupError::Validation(format!(
                        "Backing service {} does not exist",
                        service_id
                    ))
                })?;
            if !matches!(backing_service.service_type.as_str(), "rustfs" | "s3") {
                return Err(BackupError::Validation(format!(
                    "Service {} has type '{}' and cannot back an S3 destination",
                    service_id, backing_service.service_type
                )));
            }
        }

        // Test S3 connection and auto-create bucket before persisting
        self.verify_s3_destination(&request, crate::services::s3_probe::MissingBucket::Create)
            .await?;

        self.persist_verified_s3_source(request).await
    }

    /// Insert a source whose destination was already verified, deciding
    /// whether it becomes the default.
    ///
    /// The first source is automatically the default; later ones only when
    /// the request says so, which moves the default atomically. The decision
    /// and the insert run under [`lock_default_source_assignment`], so two
    /// sources created at the same time on an empty server cannot both
    /// decide to be the first (the second would then hit the single-default
    /// index and fail).
    pub(crate) async fn persist_verified_s3_source(
        &self,
        request: CreateS3SourceRequest,
    ) -> Result<temps_entities::s3_sources::Model, BackupError> {
        let txn = self.db.begin().await?;
        lock_default_source_assignment(&txn).await?;

        let existing_count = temps_entities::s3_sources::Entity::find()
            .count(&txn)
            .await?;
        let explicit_default = request.is_default.unwrap_or(false);
        let should_be_default = existing_count == 0 || explicit_default;

        if should_be_default && existing_count > 0 {
            // Clear existing default before inserting new default
            temps_entities::s3_sources::Entity::update_many()
                .col_expr(
                    temps_entities::s3_sources::Column::IsDefault,
                    sea_orm::sea_query::Expr::value(false),
                )
                .filter(temps_entities::s3_sources::Column::IsDefault.eq(true))
                .exec(&txn)
                .await?;
        }

        // Encrypt sensitive credentials and insert — shared with
        // `temps-cloud`'s Cloud-managed backup credential provisioning so the
        // encryption call site and the persisted row shape never drift.
        let source = temps_entities::s3_sources::insert_encrypted(
            &txn,
            &self.encryption_service,
            temps_entities::s3_sources::S3SourceCredentials {
                name: request.name.clone(),
                bucket_name: request.bucket_name,
                bucket_path: request.bucket_path,
                access_key_id: request.access_key_id.into_exposed(),
                secret_key: request.secret_key.into_exposed(),
                // An operator typing credentials into the S3 Sources form is
                // always configuring a long-lived credential. Temporary,
                // prefix-scoped credentials only ever arrive from Temps Cloud
                // via `CloudService::provision_managed_backup_source`, so this
                // path stores NULL for both and behaves exactly as before.
                session_token: None,
                credentials_expire_at: None,
                region: request.region,
                endpoint: request.endpoint,
                force_path_style: request.force_path_style,
            },
            should_be_default,
            false,
            request.backing_service_id,
        )
        .await
        .map_err(|error| match error {
            // The lock above serializes every writer of the default, so this
            // only fires if a writer that bypasses it races us. Still a
            // conflict the client can retry, not a server fault.
            temps_entities::s3_sources::S3SourceCredentialError::Database {
                ref source, ..
            } if is_single_default_violation(source) => BackupError::DefaultSourceConflict {
                name: request.name.clone(),
            },
            other => BackupError::Internal {
                message: format!("Failed to create S3 source '{}': {}", request.name, other),
            },
        })?;
        // ADR-102: `scoped` is the column's default; only the operator's
        // explicit choice widens it, in the same transaction.
        let source = match request.worker_credentials {
            Some(policy @ crate::handlers::backup_handler::WorkerCredentialsPolicy::AllowFull) => {
                let mut active = source.into_active_model();
                active.worker_credentials = sea_orm::Set(policy.as_column().to_string());
                active.update(&txn).await?
            }
            _ => source,
        };
        txn.commit().await?;

        debug!(
            "Created new S3 source: {} (is_default={})",
            source.name, source.is_default
        );
        Ok(source)
    }

    /// Test an S3 connection using stored (encrypted) credentials for an existing source.
    /// Returns `Ok(())` on success, or `BackupError::S3Unreachable` naming the
    /// endpoint and the classified cause on failure.
    pub async fn test_s3_source_connection(&self, id: i32) -> Result<(), BackupError> {
        let source = self.get_s3_source(id).await?;
        // The source's own client, so a temporary credential keeps its
        // session token, bounded like every other reachability check.
        let client = self
            .create_s3_client(&source)
            .await
            .map_err(|e| BackupError::Internal {
                message: format!("Failed to build S3 client for source {}: {}", id, e),
            })?;
        let client = S3Client::from_conf(
            client
                .config()
                .to_builder()
                .timeout_config(
                    aws_sdk_s3::config::timeout::TimeoutConfig::builder()
                        .operation_timeout(crate::services::s3_probe::S3_PROBE_OPERATION_TIMEOUT)
                        .build(),
                )
                .build(),
        );
        verify_s3_bucket(
            &client,
            source.endpoint.as_deref(),
            &source.region,
            &source.bucket_name,
            crate::services::s3_probe::MissingBucket::Fail,
        )
        .await?;
        debug!(
            "S3 connection test succeeded for source {} (bucket {})",
            id, source.bucket_name
        );
        Ok(())
    }

    /// Test an S3 connection using credentials from a prospective request (before persistence).
    /// Does NOT create the bucket — only attempts a list to verify access.
    pub async fn test_s3_connection_from_request(
        &self,
        request: &CreateS3SourceRequest,
    ) -> Result<(), BackupError> {
        // Test exactly what saving would store.
        let mut normalized = request.clone();
        self.fill_from_backing_service(&mut normalized).await?;
        normalize_filled_endpoint(&mut normalized)?;
        let request = &normalized;

        // A missing bucket is not a failure: the credentials work, and
        // creating the source creates the bucket.
        self.verify_s3_destination(request, crate::services::s3_probe::MissingBucket::Accept)
            .await
    }

    /// Complete a source request from its managed backing service: the
    /// endpoint the control plane reaches it at, its own key pair and the
    /// region, for whichever of these the request left out. Without a
    /// backing service, the key pair and region are required.
    pub(crate) async fn fill_from_backing_service(
        &self,
        request: &mut CreateS3SourceRequest,
    ) -> Result<(), BackupError> {
        let keys = missing_keys(request)?;
        let Some(service_id) = request.backing_service_id else {
            if keys {
                return Err(BackupError::Validation(format!(
                    "S3 source '{}' needs an access key ID and a secret key, or a \
                     backing_service_id naming the Temps-managed object store whose keys to use",
                    request.name
                )));
            }
            if request.region.trim().is_empty() {
                return Err(BackupError::Validation(format!(
                    "S3 source '{}' needs a region",
                    request.name
                )));
            }
            return Ok(());
        };
        if request.region.trim().is_empty() {
            request.region = MANAGED_STORE_REGION.to_string();
        }
        if !keys && request.endpoint.is_some() {
            return Ok(());
        }
        let use_tls = request.use_tls.unwrap_or(false);
        let manager = &self.external_service_manager;
        // The store's keys are read only when the request has none: a source
        // with its own keys needs just the store's address.
        let filled = if keys {
            manager
                .managed_s3_source_defaults(service_id, use_tls)
                .await
                .map(|defaults| {
                    (
                        defaults.endpoint,
                        Some((defaults.access_key_id, defaults.secret_key)),
                    )
                })
        } else {
            manager
                .managed_s3_source_endpoint(service_id, use_tls)
                .await
                .map(|endpoint| (endpoint, None))
        };
        let (endpoint, store_keys) = filled.map_err(|error| match error {
            temps_providers::ExternalServiceError::ServiceNotFound { id } => {
                BackupError::Validation(format!("Backing service {id} does not exist"))
            }
            temps_providers::ExternalServiceError::ParameterValidationFailed { reason, .. } => {
                BackupError::Validation(format!(
                    "Backing service {service_id} cannot supply S3 source '{}': {reason}",
                    request.name
                ))
            }
            other => BackupError::ExternalService(format!(
                "could not read backing service {service_id} for S3 source '{}': {other}",
                request.name
            )),
        })?;
        if request.endpoint.is_none() {
            request.endpoint = Some(endpoint);
        }
        if let Some((access_key_id, secret_key)) = store_keys {
            request.access_key_id = SecretString::new(access_key_id);
            request.secret_key = SecretString::new(secret_key);
        }
        debug!(
            source = %request.name,
            backing_service_id = service_id,
            keys_from_service = keys,
            "Filled the S3 source from its backing service"
        );
        Ok(())
    }

    /// Atomically make the given source the default. All other sources will be set to
    /// is_default=false in the same transaction. Also returns the source this
    /// one replaced, read under the same lock.
    pub async fn set_default_s3_source(
        &self,
        id: i32,
    ) -> Result<DefaultS3SourceChange, BackupError> {
        let txn = self.db.begin().await?;
        lock_default_source_assignment(&txn).await?;
        // Checked under the lock: a source deleted in the meantime must not
        // leave the install with the old default cleared and no new one.
        let source = temps_entities::s3_sources::Entity::find_by_id(id)
            .one(&txn)
            .await?
            .ok_or_else(|| s3_source_not_found(id))?;
        // Already the default: nothing is written, not even `updated_at`.
        if source.is_default {
            return Ok(DefaultS3SourceChange {
                previous: Some(source.clone()),
                source,
            });
        }
        let previous = temps_entities::s3_sources::Entity::find()
            .filter(temps_entities::s3_sources::Column::IsDefault.eq(true))
            .one(&txn)
            .await?;

        temps_entities::s3_sources::Entity::update_many()
            .col_expr(
                temps_entities::s3_sources::Column::IsDefault,
                sea_orm::sea_query::Expr::value(false),
            )
            .filter(temps_entities::s3_sources::Column::IsDefault.eq(true))
            .filter(temps_entities::s3_sources::Column::Id.ne(id))
            .exec(&txn)
            .await?;

        temps_entities::s3_sources::Entity::update_many()
            .col_expr(
                temps_entities::s3_sources::Column::IsDefault,
                sea_orm::sea_query::Expr::value(true),
            )
            .col_expr(
                temps_entities::s3_sources::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(Utc::now()),
            )
            .filter(temps_entities::s3_sources::Column::Id.eq(id))
            .exec(&txn)
            .await?;

        // Read back in the same transaction: after the commit, a concurrent
        // delete or set-default could already have changed the row.
        let updated = temps_entities::s3_sources::Entity::find_by_id(id)
            .one(&txn)
            .await?
            .ok_or_else(|| s3_source_not_found(id))?;
        txn.commit().await?;

        info!("S3 source {} is now the default", updated.name);
        Ok(DefaultS3SourceChange {
            source: updated,
            previous,
        })
    }

    /// Return the currently-default S3 source, if any.
    pub async fn get_default_s3_source(
        &self,
    ) -> Result<Option<temps_entities::s3_sources::Model>, BackupError> {
        let source = temps_entities::s3_sources::Entity::find()
            .filter(temps_entities::s3_sources::Column::IsDefault.eq(true))
            .one(self.db.as_ref())
            .await?;
        Ok(source)
    }

    /// Get an S3 source by ID
    pub async fn get_s3_source(
        &self,
        id: i32,
    ) -> Result<temps_entities::s3_sources::Model, BackupError> {
        temps_entities::s3_sources::Entity::find_by_id(id)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| s3_source_not_found(id))
    }

    /// Resolve every managed service that can be identified as the provider
    /// of an S3 destination. New sources carry an explicit FK; legacy sources
    /// are matched conservatively by their encrypted access/secret pair so an
    /// upgrade cannot reintroduce recursive self-backups.
    pub(super) async fn source_backing_service_ids(
        &self,
        source_id: i32,
    ) -> Result<HashSet<i32>, BackupError> {
        let source = self.get_s3_source(source_id).await?;
        if let Some(service_id) = source.backing_service_id {
            return Ok(HashSet::from([service_id]));
        }

        let candidates = temps_entities::external_services::Entity::find()
            .filter(temps_entities::external_services::Column::ServiceType.is_in(["rustfs", "s3"]))
            .all(self.db.as_ref())
            .await?;
        if candidates.is_empty() {
            return Ok(HashSet::new());
        }

        let access_key = self
            .encryption_service
            .decrypt_string(&source.access_key_id)
            .map_err(|error| BackupError::Internal {
                message: format!(
                    "Failed to resolve backing service for S3 source {}: access key could not be decrypted: {}",
                    source_id, error
                ),
            })?;
        let secret_key = self
            .encryption_service
            .decrypt_string(&source.secret_key)
            .map_err(|error| BackupError::Internal {
                message: format!(
                    "Failed to resolve backing service for S3 source {}: secret key could not be decrypted: {}",
                    source_id, error
                ),
            })?;

        let mut service_ids = HashSet::new();
        for candidate in candidates {
            let config = self
                .external_service_manager
                .get_service_config(candidate.id)
                .await
                .map_err(|error| BackupError::Internal {
                    message: format!(
                        "Failed to inspect managed storage service {} for S3 source {}: {}",
                        candidate.id, source_id, error
                    ),
                })?;
            let candidate_access = config
                .parameters
                .get("access_key")
                .and_then(serde_json::Value::as_str);
            let candidate_secret = config
                .parameters
                .get("secret_key")
                .and_then(serde_json::Value::as_str);
            if candidate_access == Some(access_key.as_str())
                && candidate_secret == Some(secret_key.as_str())
            {
                service_ids.insert(candidate.id);
            }
        }

        Ok(service_ids)
    }

    /// Delete an S3 source.
    ///
    /// Deleting the default source while others exist moves the default to
    /// the oldest remaining source, in the same transaction, and returns it
    /// in [`S3SourceDeletion::promoted_default`]. Refusing instead blocked
    /// declarative clients that delete several sources at once, and leaving
    /// no default would make every later "use the default destination"
    /// operation (automatic schedules for new services, pre-upgrade backups)
    /// fail until an operator noticed. The default was itself chosen
    /// implicitly when the first source was created, so the same rule picks
    /// the next one.
    pub async fn delete_s3_source(&self, id: i32) -> Result<S3SourceDeletion, BackupError> {
        // First check if source exists and is not in use
        let source = self.get_s3_source(id).await?;

        // Refuse to delete a Cloud-managed source. It was not created by an
        // operator and cannot be recreated by one; only Temps Cloud's own
        // disconnect cleanup (which does not go through this method) may
        // remove it.
        if source.managed_by_cloud {
            return Err(BackupError::Validation(format!(
                "S3 source '{}' is managed by Temps Cloud and cannot be deleted manually. \
                 Disconnect Temps Cloud to remove it.",
                source.name
            )));
        }

        // Check, delete and, when it was the default, hand the default on, as
        // one write under the same lock every default change takes. The
        // source row is locked first: inserting a backup or a schedule that
        // references it must take a key-share lock on that row, so none can
        // commit between the reference checks below and the delete (one that
        // did would be removed by the `ON DELETE CASCADE` on `backups`).
        let txn = self.db.begin().await?;
        lock_default_source_assignment(&txn).await?;
        let current = temps_entities::s3_sources::Entity::find_by_id(id)
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or_else(|| s3_source_not_found(id))?;

        // Refuse to delete if any backup schedule still references this source.
        let schedule_count = temps_entities::backup_schedules::Entity::find()
            .filter(temps_entities::backup_schedules::Column::S3SourceId.eq(id))
            .count(&txn)
            .await?;
        if schedule_count > 0 {
            return Err(BackupError::Validation(format!(
                "Cannot delete S3 source '{}': still referenced by {} backup schedule(s)",
                source.name, schedule_count
            )));
        }

        // Completed and failed backup records are retained as recovery evidence.
        // Deleting their source would cascade into `backups`, which is deliberately
        // prevented once a restore run references a backup. Check the direct
        // dependency up front so callers receive a stable validation error instead
        // of leaking a database foreign-key violation as HTTP 500.
        let backup_count = temps_entities::backups::Entity::find()
            .filter(temps_entities::backups::Column::S3SourceId.eq(id))
            .count(&txn)
            .await?;
        if backup_count > 0 {
            return Err(BackupError::Validation(format!(
                "Cannot delete S3 source '{}': still referenced by {} backup record(s)",
                source.name, backup_count
            )));
        }

        // Per-database dumps live in this source too; deleting it would leave
        // them undownloadable and their objects out of retention's reach.
        let database_backup_count = temps_entities::database_backups::Entity::find()
            .filter(temps_entities::database_backups::Column::S3SourceId.eq(id))
            .count(&txn)
            .await?;
        if database_backup_count > 0 {
            return Err(BackupError::Validation(format!(
                "Cannot delete S3 source '{}': still holds {} per-database backup(s); delete \
                 them from their projects first",
                source.name, database_backup_count
            )));
        }

        // A drive's files are in this source, and its record needs the source
        // to say where.
        let drive_count = temps_entities::drives::Entity::find()
            .filter(temps_entities::drives::Column::S3SourceId.eq(id))
            .count(&txn)
            .await?;
        if drive_count > 0 {
            return Err(BackupError::Validation(format!(
                "Cannot delete S3 source '{}': it still holds the files of {} drive(s); delete \
                 the drives first (their files stay in the bucket)",
                source.name, drive_count
            )));
        }

        // `is_default` as of the lock: a concurrent set-default may have moved
        // it since the read above.
        let was_default = current.is_default;
        let result = temps_entities::s3_sources::Entity::delete_by_id(id)
            .exec(&txn)
            .await?;
        let promoted_default = if was_default && result.rows_affected > 0 {
            let next = temps_entities::s3_sources::Entity::find()
                .order_by_asc(temps_entities::s3_sources::Column::Id)
                .one(&txn)
                .await?;
            match next {
                Some(next) => {
                    temps_entities::s3_sources::Entity::update_many()
                        .col_expr(
                            temps_entities::s3_sources::Column::IsDefault,
                            sea_orm::sea_query::Expr::value(true),
                        )
                        .col_expr(
                            temps_entities::s3_sources::Column::UpdatedAt,
                            sea_orm::sea_query::Expr::value(Utc::now()),
                        )
                        .filter(temps_entities::s3_sources::Column::Id.eq(next.id))
                        .exec(&txn)
                        .await?;
                    Some(PromotedDefaultSource {
                        id: next.id,
                        name: next.name,
                    })
                }
                None => None,
            }
        } else {
            None
        };
        txn.commit().await?;

        match &promoted_default {
            Some(next) => info!(
                deleted_source_id = id,
                promoted_source_id = next.id,
                "Deleted default S3 source '{}'; '{}' is now the default",
                source.name,
                next.name
            ),
            None => debug!("Deleted S3 source: {}", source.name),
        }
        Ok(S3SourceDeletion {
            deleted: result.rows_affected > 0,
            promoted_default,
        })
    }

    /// Resolve an optional `s3_source_id` into a concrete ID. If `Some`, returns it
    /// as-is (caller still validates existence). If `None`, returns the current default
    /// source. Returns `Validation` if no default has been configured.
    pub async fn resolve_s3_source_id(&self, requested: Option<i32>) -> Result<i32, BackupError> {
        if let Some(id) = requested {
            return Ok(id);
        }

        match self.get_default_s3_source().await? {
            Some(source) => Ok(source.id),
            None => Err(BackupError::Validation(
                "No S3 source specified and no default S3 source is configured. \
                 Create an S3 source or mark one as default first."
                    .to_string(),
            )),
        }
    }

    /// Update an S3 source
    pub async fn update_s3_source(
        &self,
        id: i32,
        request: crate::handlers::backup_handler::UpdateS3SourceRequest,
    ) -> Result<S3Source, BackupError> {
        use sea_orm::{ActiveModelTrait, EntityTrait, Set, TransactionTrait};

        let current = temps_entities::s3_sources::Entity::find_by_id(id)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| BackupError::NotFound {
                resource: "S3Source".to_string(),
                detail: "S3 source not found".to_string(),
            })?;

        // Refuse to edit a Cloud-managed source. Its credentials are rotated
        // by Temps Cloud's own provisioning path, not by an operator editing
        // this row by hand.
        if current.managed_by_cloud {
            return Err(BackupError::Validation(format!(
                "S3 source '{}' is managed by Temps Cloud and cannot be edited manually.",
                current.name
            )));
        }

        // Responses mask stored credentials as `***`, and an edit form sends
        // that value back for a field the operator did not retype. It means
        // "unchanged": storing it would replace a working credential.
        let is_unchanged_credential =
            |value: Option<&str>| value.is_none_or(|v| v.is_empty() || v == "***");
        let mut request = request;
        // An endpoint entered without a scheme, or a TLS choice made on its
        // own against the stored endpoint, is normalised before it is
        // compared, verified or stored. `Some("")` clears the endpoint.
        let endpoint_change = match (request.endpoint.as_deref(), request.use_tls) {
            (Some(raw), use_tls) => Some(normalize_request_endpoint(
                &current.name,
                Some(raw),
                use_tls,
            )?),
            (None, Some(use_tls)) => match current.endpoint.as_deref() {
                Some(stored) => {
                    let bare = stored.split_once("://").map_or(stored, |(_, rest)| rest);
                    Some(normalize_request_endpoint(
                        &current.name,
                        Some(bare),
                        Some(use_tls),
                    )?)
                }
                None => None,
            },
            (None, None) => None,
        };
        if is_unchanged_credential(request.access_key_id.as_ref().map(SecretString::expose)) {
            request.access_key_id = None;
        }
        if is_unchanged_credential(request.secret_key.as_ref().map(SecretString::expose)) {
            request.secret_key = None;
        }

        // A change to where or how the destination is reached is verified
        // exactly like a new destination, before anything is saved. A field
        // sent back with its stored value (an edit form resubmitting the
        // whole record for a rename, say) is not a change, so a temporarily
        // unreachable destination never blocks an unrelated edit.
        let decrypt = |field: &str, value: &str| {
            self.encryption_service
                .decrypt_string(value)
                .map_err(|error| BackupError::Internal {
                    message: format!(
                        "Failed to decrypt the {} of S3 source {} ('{}'): {}",
                        field, current.id, current.name, error
                    ),
                })
        };
        let differs = |supplied: &Option<String>, stored: &str| {
            supplied.as_deref().is_some_and(|value| value != stored)
        };
        // A stored credential is only decrypted when a replacement was
        // supplied, to compare them. One that cannot be decrypted any more
        // (a changed server key, damaged data) is being replaced, which is
        // exactly how an operator repairs it, so it counts as a change.
        let credential_changed = |supplied: Option<&str>, stored: &str| {
            supplied.is_some_and(
                |value| match self.encryption_service.decrypt_string(stored) {
                    Ok(stored) => value != stored,
                    Err(_) => true,
                },
            )
        };
        // Where the objects are, as opposed to how this instance signs in.
        let endpoint_changed = endpoint_change.as_ref().is_some_and(|endpoint| {
            endpoint
                .as_deref()
                .filter(|endpoint| !endpoint.trim().is_empty())
                .map(temps_core::s3_endpoint::endpoint_url)
                != current.endpoint_url()
        });
        let store_changed = differs(&request.bucket_name, &current.bucket_name)
            || differs(&request.region, &current.region)
            || endpoint_changed
            || request
                .force_path_style
                .is_some_and(|path_style| current.force_path_style != Some(path_style));
        // A source holding per-database dumps cannot move to another store
        // (credential rotations stay allowed). Checked here, before the
        // destination probe, to refuse early, and again under the source
        // row's lock when saving: a dump admitted during the probe would
        // otherwise upload to the old store.
        if store_changed {
            refuse_moving_database_backups(self.db.as_ref(), &current).await?;
            refuse_moving_drives(self.db.as_ref(), &current).await?;
        }
        let connection_changed = differs(&request.bucket_name, &current.bucket_name)
            || credential_changed(
                request.access_key_id.as_ref().map(SecretString::expose),
                &current.access_key_id,
            )
            || credential_changed(
                request.secret_key.as_ref().map(SecretString::expose),
                &current.secret_key,
            )
            || differs(&request.region, &current.region)
            // Compared as clients reach them: a legacy bare `minio:9000`
            // sent back as stored normalises to `http://minio:9000`, the
            // same destination, so it is not a change.
            || endpoint_change.as_ref().is_some_and(|endpoint| {
                endpoint
                    .as_deref()
                    .filter(|endpoint| !endpoint.trim().is_empty())
                    .map(temps_core::s3_endpoint::endpoint_url)
                    != current.endpoint_url()
            })
            || request
                .force_path_style
                .is_some_and(|path_style| current.force_path_style != Some(path_style));
        if connection_changed {
            let probe = CreateS3SourceRequest {
                name: current.name.clone(),
                bucket_name: request
                    .bucket_name
                    .clone()
                    .unwrap_or_else(|| current.bucket_name.clone()),
                bucket_path: current.bucket_path.clone(),
                access_key_id: match &request.access_key_id {
                    Some(access_key_id) => access_key_id.clone(),
                    None => SecretString::new(decrypt("access key ID", &current.access_key_id)?),
                },
                secret_key: match &request.secret_key {
                    Some(secret_key) => secret_key.clone(),
                    None => SecretString::new(decrypt("secret key", &current.secret_key)?),
                },
                region: request
                    .region
                    .clone()
                    .unwrap_or_else(|| current.region.clone()),
                endpoint: endpoint_change
                    .clone()
                    .unwrap_or_else(|| current.endpoint.clone()),
                use_tls: None,
                force_path_style: request.force_path_style.or(current.force_path_style),
                is_default: None,
                backing_service_id: current.backing_service_id,
                worker_credentials: None,
            };
            self.verify_s3_destination(&probe, crate::services::s3_probe::MissingBucket::Create)
                .await?;
        }

        let read_store = store_of(&current);
        let mut active = current.into_active_model();

        if let Some(name) = request.name {
            active.name = Set(name);
        }
        if let Some(bucket_name) = request.bucket_name {
            active.bucket_name = Set(bucket_name);
        }
        if let Some(bucket_path) = request.bucket_path {
            active.bucket_path = Set(bucket_path);
        }
        if let Some(access_key_id) = request.access_key_id {
            // Encrypt access key before storing
            let encrypted_access_key = self
                .encryption_service
                .encrypt_string(access_key_id.expose())
                .map_err(|e| BackupError::Internal {
                    message: format!("Failed to encrypt access key: {}", e),
                })?;
            active.access_key_id = Set(encrypted_access_key);
        }
        if let Some(secret_key) = request.secret_key {
            // Encrypt secret key before storing
            let encrypted_secret_key = self
                .encryption_service
                .encrypt_string(secret_key.expose())
                .map_err(|e| BackupError::Internal {
                    message: format!("Failed to encrypt secret key: {}", e),
                })?;
            active.secret_key = Set(encrypted_secret_key);
        }
        if let Some(region) = request.region {
            active.region = Set(region);
        }
        if let Some(endpoint) = endpoint_change {
            active.endpoint = Set(endpoint);
        }
        if let Some(force_path_style) = request.force_path_style {
            active.force_path_style = Set(Some(force_path_style));
        }
        if let Some(policy) = request.worker_credentials {
            active.worker_credentials = Set(policy.as_column().to_string());
        }

        active.updated_at = Set(chrono::Utc::now());

        // The save is checked under the source row's lock, as one step:
        // - Another edit may have moved the source to another store while
        //   this one was being checked. Writing this one's view of the store
        //   over it (an edit form sends every field back) would strand the
        //   dumps made there since, so it is refused.
        // - Admitting a dump inserts a `database_backups` row referencing the
        //   source, which takes a key-share lock on its row. A dump admitted
        //   before the lock is counted and refuses a move; one admitted after
        //   waits for the commit, then reads the new store when it runs.
        //
        // An edit that keeps the store takes the weaker no-key lock: it still
        // waits for any other edit of the source, but not for dump admission.
        let txn = self.db.begin().await?;
        let lock = if store_changed {
            sea_orm::sea_query::LockType::Update
        } else {
            sea_orm::sea_query::LockType::NoKeyUpdate
        };
        let locked = temps_entities::s3_sources::Entity::find_by_id(id)
            .lock(lock)
            .one(&txn)
            .await?
            .ok_or_else(|| s3_source_not_found(id))?;
        if store_of(&locked) != read_store {
            return Err(BackupError::Validation(format!(
                "S3 source '{}' was pointed at another bucket, endpoint, region or addressing \
                 style by another edit while this one was being checked, so nothing was saved; \
                 reload it and save again",
                locked.name
            )));
        }
        if store_changed {
            refuse_moving_database_backups(&txn, &locked).await?;
            refuse_moving_drives(&txn, &locked).await?;
        }
        let updated = active.update(&txn).await?;
        txn.commit().await?;
        Ok(updated)
    }
}

/// Where a source's objects are: its bucket, region, endpoint as clients
/// reach it, and addressing style.
fn store_of(
    source: &temps_entities::s3_sources::Model,
) -> (String, String, Option<String>, Option<bool>) {
    (
        source.bucket_name.clone(),
        source.region.clone(),
        source.endpoint_url(),
        source.force_path_style,
    )
}

/// Refuse to move `source` to another store while it holds per-database
/// dumps (pending and running ones included: a dump's row is inserted when it
/// is admitted). A dump records its key, not its store: moving the source
/// would send the dump's download, restore and delete to a store that does
/// not hold it, and a delete there "succeeds" while the dump stays behind
/// untracked.
async fn refuse_moving_database_backups<C: sea_orm::ConnectionTrait>(
    db: &C,
    source: &temps_entities::s3_sources::Model,
) -> Result<(), BackupError> {
    let database_backup_count = temps_entities::database_backups::Entity::find()
        .filter(temps_entities::database_backups::Column::S3SourceId.eq(source.id))
        .count(db)
        .await?;
    if database_backup_count > 0 {
        return Err(BackupError::Validation(format!(
            "Cannot point S3 source '{}' at another bucket, endpoint, region or \
             addressing style: it holds {} per-database backup(s) in bucket '{}'; \
             delete them from their projects first, or add the new destination as a \
             new source",
            source.name, database_backup_count, source.bucket_name
        )));
    }
    Ok(())
}

/// Refuse to move `source` to another store while drives keep their files in
/// it: every sandbox that uses one would find it empty, and files still being
/// uploaded would be split between two buckets.
async fn refuse_moving_drives<C: sea_orm::ConnectionTrait>(
    db: &C,
    source: &temps_entities::s3_sources::Model,
) -> Result<(), BackupError> {
    let drive_count = temps_entities::drives::Entity::find()
        .filter(temps_entities::drives::Column::S3SourceId.eq(source.id))
        .count(db)
        .await?;
    if drive_count > 0 {
        return Err(BackupError::Validation(format!(
            "Cannot point S3 source '{}' at another bucket, endpoint, region or \
             addressing style: {} drive(s) keep their files in bucket '{}'; \
             add the new destination as a new source",
            source.name, drive_count, source.bucket_name
        )));
    }
    Ok(())
}

/// What making an S3 source the default did.
#[derive(Debug, Clone)]
pub struct DefaultS3SourceChange {
    /// The source that is the default now.
    pub source: temps_entities::s3_sources::Model,
    /// The source that was the default before: the same one when nothing
    /// changed, `None` when there was no default.
    pub previous: Option<temps_entities::s3_sources::Model>,
}

/// What deleting an S3 source did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3SourceDeletion {
    /// A row was removed (false only if another request deleted it first).
    pub deleted: bool,
    /// The source that became the default because the deleted one was it.
    pub promoted_default: Option<PromotedDefaultSource>,
}

/// A source made the default because the previous default was deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromotedDefaultSource {
    pub id: i32,
    pub name: String,
}

/// Name of the unique index that allows at most one default source.
const SINGLE_DEFAULT_INDEX: &str = "idx_s3_sources_single_default";

/// Region given to a source backed by a Temps-managed store when none was
/// entered: the region RustFS and Garage answer to by default.
const MANAGED_STORE_REGION: &str = "us-east-1";

/// Whether the request left out its key pair (`true`), or gave both
/// (`false`). Exactly one of the two is refused: the other half cannot come
/// from anywhere else.
fn missing_keys(request: &CreateS3SourceRequest) -> Result<bool, BackupError> {
    match (
        request.access_key_id.expose().trim().is_empty(),
        request.secret_key.expose().trim().is_empty(),
    ) {
        (true, true) => Ok(true),
        (false, false) => Ok(false),
        _ => Err(BackupError::Validation(format!(
            "S3 source '{}' needs both an access key ID and a secret key, or neither when a \
             backing_service_id supplies them",
            request.name
        ))),
    }
}

/// The outcome of [`BackupService::test_s3_source_connection_from_service`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3SourceServiceReach {
    /// The credentials and bucket worked from the control plane, and the
    /// service's container opened a connection to the endpoint it uses.
    pub ok: bool,
    /// What each check found, naming the endpoint and where it ran.
    pub message: String,
    /// The endpoint the service's backups use.
    pub service_endpoint: Option<String>,
}

/// The endpoint a client uses for AWS S3 itself in `region`, when a source
/// has none.
fn aws_endpoint(region: &str) -> String {
    format!("https://s3.{region}.amazonaws.com")
}

impl BackupService {
    /// Test S3 source `id` from where backups of PostgreSQL service
    /// `service_id` run: the credentials and bucket from the control plane,
    /// as [`Self::test_s3_source_connection`] does, and a TCP connection to
    /// the endpoint WAL-G uses from inside the service's container, on its
    /// own node (a cluster's current primary member's). A store reachable
    /// from the control plane can still be out of reach of a worker's
    /// containers. Other engines upload from the control
    /// plane, which the plain test already checks, so they are refused.
    pub async fn test_s3_source_connection_from_service(
        &self,
        id: i32,
        service_id: i32,
    ) -> Result<S3SourceServiceReach, BackupError> {
        let source = self.get_s3_source(id).await?;
        let service = self
            .external_service_manager
            .get_service(service_id)
            .await
            .map_err(|error| service_lookup_error(service_id, error))?;
        require_container_upload(&service)?;
        let control_plane = self.test_s3_source_connection(id).await;
        // A cluster's backups upload from its primary member, on that
        // member's node.
        let upload = self
            .external_service_manager
            .backup_upload_container(service_id)
            .await
            .map_err(|error| service_lookup_error(service_id, error))?;
        let reach = self
            .external_service_manager
            .container_s3_endpoint(&source, upload.node_id)
            .await
            .map_err(|error| service_lookup_error(service_id, error))?;
        let service_endpoint = reach
            .endpoint(source.endpoint.as_deref())
            .unwrap_or_else(|| aws_endpoint(&source.region));
        // The probe would fail to resolve the overlay address; say why
        // instead, and what to do.
        self.external_service_manager
            .require_cluster_dns_for_backup(&source, &service)
            .await
            .map_err(|error| cluster_dns_check_error(service_id, error))?;
        let probe = self
            .external_service_manager
            .probe_from_service_container(service_id, &service_endpoint)
            .await
            .map_err(|error| service_lookup_error(service_id, error))?;
        Ok(service_reach_report(
            control_plane,
            &reach,
            &probe,
            &service_endpoint,
        ))
    }
}

/// Engines whose backups upload from inside the service's container
/// (WAL-G), so a check from that container means something.
const CONTAINER_UPLOAD_ENGINES: &[&str] = &["postgres"];

/// Refuse a check from a service whose backups do not upload from its
/// container: the control-plane test is the one that applies to it.
fn require_container_upload(
    service: &temps_entities::external_services::Model,
) -> Result<(), BackupError> {
    if CONTAINER_UPLOAD_ENGINES.contains(&service.service_type.as_str()) {
        return Ok(());
    }
    Err(BackupError::Validation(format!(
        "Cannot check the connection from service {} ('{}'): its '{}' backups upload from the \
         control plane, not from its container, so test the source without a service to check \
         the connection they use",
        service.id, service.name, service.service_type
    )))
}

/// The pre-check of a service's resolver, as the caller's error: a container
/// without the cluster resolver is a typed refusal; anything else is what
/// [`service_lookup_error`] makes of it.
fn cluster_dns_check_error(
    service_id: i32,
    error: temps_providers::ExternalServiceError,
) -> BackupError {
    match error {
        temps_providers::ExternalServiceError::ClusterDnsUnavailable {
            service_id,
            name,
            endpoint,
            reason,
        } => BackupError::ServiceClusterDnsUnavailable {
            service_id,
            service_name: name,
            endpoint,
            reason,
        },
        other => service_lookup_error(service_id, other),
    }
}

/// A service lookup or probe that failed, as the caller's error: a missing
/// service is a 404, a service that cannot be checked from a 400.
fn service_lookup_error(
    service_id: i32,
    error: temps_providers::ExternalServiceError,
) -> BackupError {
    match error {
        temps_providers::ExternalServiceError::ServiceNotFound { id } => BackupError::NotFound {
            resource: "ExternalService".to_string(),
            detail: format!("External service {id} not found"),
        },
        temps_providers::ExternalServiceError::ParameterValidationFailed { reason, .. } => {
            BackupError::Validation(format!(
                "Cannot check the connection from service {service_id}: {reason}"
            ))
        }
        refused if refused.refused_service_operation() => BackupError::ServiceOperationRefused {
            service_id,
            source: Box::new(refused),
        },
        other => BackupError::ExternalService(format!(
            "Could not check the connection from service {service_id}: {other}"
        )),
    }
}

/// Combine the control plane's check and the container's probe. Pure.
fn service_reach_report(
    control_plane: Result<(), BackupError>,
    reach: &temps_providers::ContainerS3Endpoint,
    probe: &temps_providers::ServiceContainerProbe,
    service_endpoint: &str,
) -> S3SourceServiceReach {
    let connected = probe.probe == temps_providers::externalsvc::tcp_probe::ConnectProbe::Connected;
    let mut parts = vec![match &control_plane {
        Ok(()) => "Credentials and bucket verified from the control plane.".to_string(),
        Err(error) => format!("From the control plane: {error}."),
    }];
    parts.push(format!("{}.", probe.summary));
    match reach {
        temps_providers::ContainerS3Endpoint::Overlay { .. } => parts.push(format!(
            "This service's backups reach the managed store by its internal name, \
             {service_endpoint}: a container cannot connect to a worker's address at the \
             store's published port."
        )),
        temps_providers::ContainerS3Endpoint::OverlayUnavailable { reason } => {
            parts.push(format!("The configured endpoint is used because {reason}"))
        }
        temps_providers::ContainerS3Endpoint::Configured => {}
    }
    S3SourceServiceReach {
        ok: control_plane.is_ok() && connected,
        message: parts.join(" "),
        service_endpoint: Some(service_endpoint.to_string()),
    }
}

/// Serialize every change to which source is the default (create, set
/// default, delete) for the rest of `txn`. Each of them reads the current
/// state and then writes based on it; without this, two writers both read
/// "no default yet" and the second fails on the single-default index.
/// The error every S3 source lookup returns for an ID that does not exist.
fn s3_source_not_found(id: i32) -> BackupError {
    BackupError::NotFound {
        resource: "S3Source".to_string(),
        detail: format!("S3 source {id} not found"),
    }
}

async fn lock_default_source_assignment(
    txn: &sea_orm::DatabaseTransaction,
) -> Result<(), BackupError> {
    sea_orm::ConnectionTrait::execute(
        txn,
        sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT pg_advisory_xact_lock(hashtext('temps.s3_sources.default'))",
        ),
    )
    .await?;
    Ok(())
}

/// Whether `error` is the single-default unique index rejecting a write.
fn is_single_default_violation(error: &sea_orm::DbErr) -> bool {
    matches!(
        error.sql_err(),
        Some(sea_orm::SqlErr::UniqueConstraintViolation(ref message))
            if message.contains(SINGLE_DEFAULT_INDEX)
    )
}

/// Spell out the scheme of the endpoint `request` holds once
/// [`BackupService::fill_from_backing_service`] ran, so a preview tests the
/// endpoint the saved source will use, including one taken from the backing
/// service.
fn normalize_filled_endpoint(request: &mut CreateS3SourceRequest) -> Result<(), BackupError> {
    request.endpoint =
        normalize_request_endpoint(&request.name, request.endpoint.as_deref(), request.use_tls)?;
    Ok(())
}

/// The endpoint a create/update request stores: with its scheme spelled out,
/// or `None` for AWS S3 itself.
fn normalize_request_endpoint(
    source_name: &str,
    endpoint: Option<&str>,
    use_tls: Option<bool>,
) -> Result<Option<String>, BackupError> {
    temps_core::s3_endpoint::normalize_endpoint_input(endpoint, use_tls).map_err(|error| {
        BackupError::InvalidS3Endpoint {
            source_name: source_name.to_string(),
            error,
        }
    })
}

/// Verify `bucket` through `client`, turning a failure into
/// [`BackupError::S3Unreachable`] that names the endpoint and the cause.
async fn verify_s3_bucket(
    client: &S3Client,
    raw_endpoint: Option<&str>,
    region: &str,
    bucket: &str,
    on_missing: crate::services::s3_probe::MissingBucket,
) -> Result<(), BackupError> {
    crate::services::s3_probe::check_bucket(client, bucket, on_missing)
        .await
        .map_err(|failure| {
            let endpoint = crate::services::s3_probe::display_endpoint(raw_endpoint, region);
            warn!(
                endpoint = %endpoint,
                bucket = %bucket,
                failure = failure.kind.slug(),
                cause = %failure.cause,
                "S3 destination could not be verified"
            );
            BackupError::S3Unreachable {
                endpoint,
                bucket: bucket.to_string(),
                kind: failure.kind,
                cause: explain_internal_endpoint(raw_endpoint, failure.cause),
            }
        })
}

/// `cause`, with a note when `endpoint` names an address in Temps' internal
/// zone (`<service>.temps.local`). Such a name resolves inside containers on
/// the overlay network, which is why backups use it, but not on the control
/// plane, which checks a source from where it runs: the check fails there
/// whatever state the store is in. The note says how to get that name used
/// without typing it. Pure.
pub(crate) fn explain_internal_endpoint(endpoint: Option<&str>, cause: String) -> String {
    let zone = temps_core::internal_access::INTERNAL_ZONE;
    let Some((host, _port)) =
        endpoint.and_then(temps_providers::externalsvc::tcp_probe::endpoint_host_port)
    else {
        return cause;
    };
    let name = host.trim_end_matches('.').to_ascii_lowercase();
    if name != zone && !name.ends_with(&format!(".{zone}")) {
        return cause;
    }
    format!(
        "{cause}. '{host}' is a Temps internal name: it resolves only inside containers on the \
         overlay network, not on the control plane, which checks the source. For a \
         Temps-managed object store, create the source with the store as its backing service \
         and no endpoint: the control plane then uses the store's own address, and database \
         containers on every node are given its internal name automatically"
    )
}

#[cfg(test)]
pub(super) mod tests;
