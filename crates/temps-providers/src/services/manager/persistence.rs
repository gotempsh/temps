// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Service row persistence, name and container reservation, and data-
//! preservation guards.

use crate::externalsvc::{ExternalService, ServiceConfig, ServiceType};
use crate::services::*;
use chrono::Utc;
use sea_orm::{
    sea_query::Expr, ActiveModelTrait, ColumnTrait, Condition, EntityTrait, QueryFilter,
    QuerySelect, Set,
};
use std::collections::HashMap;
use temps_entities::{external_services, service_members};

/// `value`, sent as a service's new `docker_image`, as the image it names: a
/// non-empty string, for every engine. Anything else (`null`, a number, a
/// blank string, an object) is a 400 before anything is saved, pulled or
/// stopped (#2555 review).
pub(super) fn docker_image_value(
    service_id: i32,
    value: &serde_json::Value,
) -> Result<&str, ExternalServiceError> {
    match value {
        serde_json::Value::String(image) if !image.trim().is_empty() => Ok(image),
        other => Err(ExternalServiceError::ParameterValidationFailed {
            service_id,
            reason: format!(
                "docker_image must be a non-empty string naming an image (for example \
                 \"redis:8\"), not {other}; nothing was saved and the service was not stopped"
            ),
        }),
    }
}

impl ExternalServiceManager {
    /// A service's parameters as the encrypted JSON its `config` column
    /// stores.
    pub(super) fn encrypt_parameters(
        &self,
        parameters: &HashMap<String, serde_json::Value>,
    ) -> Result<String, ExternalServiceError> {
        let config_json =
            serde_json::to_string(parameters).map_err(|e| ExternalServiceError::InternalError {
                reason: format!("Failed to serialize config to JSON: {}", e),
            })?;
        self.encryption_service
            .encrypt_string(&config_json)
            .map_err(|e| ExternalServiceError::InternalError {
                reason: format!("Failed to encrypt config: {}", e),
            })
    }

    /// Make sure the image an update moves `service` to may be used and is
    /// on this host, before the update is saved or the running container
    /// stopped, in this order:
    ///
    /// 1. `docker_image` is a non-empty string, for every engine (a number,
    ///    as `--set docker_image=8` sends, used to read as "no image", get
    ///    saved, and fail only once the container was stopped);
    /// 2. the engine accepts the configuration with it
    ///    ([`ExternalService::validate_config`]): an image outside its policy
    ///    is refused here and never pulled;
    /// 3. it is pulled: an image that cannot be (a tag that does not exist,
    ///    a registry refusing access) would otherwise leave the service down
    ///    while its row still says running.
    ///
    /// Each refusal is a validation error (400). Steps 2 and 3 are skipped
    /// for a remote or cluster service, whose own paths check and pull, and
    /// when the parameters name no image (the engine's default).
    pub(super) async fn ensure_new_image_available(
        &self,
        service: &external_services::Model,
        parameters: &HashMap<String, serde_json::Value>,
    ) -> Result<(), ExternalServiceError> {
        let Some(value) = parameters.get("docker_image") else {
            return Ok(());
        };
        let image = docker_image_value(service.id, value)?;
        if service.node_id.is_some() || service.topology == "cluster" {
            return Ok(());
        }
        let service_type = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service.id,
                service_type: service.service_type.clone(),
            }
        })?;
        let instance = self.create_service_instance_for_parameters(
            service.name.clone(),
            service_type,
            parameters,
        )?;
        let config = ServiceConfig {
            name: service.name.clone(),
            service_type,
            version: service.version.clone(),
            parameters: serde_json::to_value(parameters).map_err(|e| {
                ExternalServiceError::InternalError {
                    reason: format!(
                        "Failed to serialize parameters of service {}: {}",
                        service.id, e
                    ),
                }
            })?,
        };
        instance.validate_config(&config).map_err(|error| {
            ExternalServiceError::ParameterValidationFailed {
                service_id: service.id,
                reason: format!(
                    "image '{image}' cannot be used: {error}; nothing was saved or pulled and the service was not stopped"
                ),
            }
        })?;
        // What the engine creates the container from (MinIO's former Docker
        // Hub defaults become `quay.io/...`), and the local copies it falls
        // back to when that cannot be pulled: the same image the engine
        // would find is the one checked here.
        let effective = instance.effective_image(image);
        let docker = self.require_docker()?;
        let Err(reason) =
            crate::utils::pull_image_with_retry(docker.as_ref(), &effective, None).await
        else {
            return Ok(());
        };
        for local in instance.local_image_fallbacks(&effective) {
            if docker.inspect_image(&local).await.is_ok() {
                tracing::info!(
                    service_id = service.id,
                    image = %effective,
                    local = %local,
                    "Image of service {} cannot be pulled; the engine uses its local copy",
                    service.id
                );
                return Ok(());
            }
        }
        let named = if effective == image {
            format!("image '{image}'")
        } else {
            format!("image '{image}' (used as '{effective}')")
        };
        Err(ExternalServiceError::ParameterValidationFailed {
            service_id: service.id,
            reason: format!(
                "{named} is not available on this host ({reason}); nothing was saved and the service was not stopped"
            ),
        })
    }

    /// Refuse a change that recreates `service`'s local container with
    /// `parameters` when the new container would not see the data the
    /// current one uses. Read-only; a no-op when there is no container yet,
    /// or the service is remote or a cluster (whose paths guard themselves).
    pub(super) async fn ensure_recreate_keeps_data(
        &self,
        service: &external_services::Model,
        parameters: &HashMap<String, serde_json::Value>,
        operation: &str,
    ) -> Result<(), ExternalServiceError> {
        if service.node_id.is_some() || service.topology == "cluster" {
            return Ok(());
        }
        let service_type = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service.id,
                service_type: service.service_type.clone(),
            }
        })?;
        let instance = self.create_service_instance_for_parameters(
            service.name.clone(),
            service_type,
            parameters,
        )?;
        let config = ServiceConfig {
            name: service.name.clone(),
            service_type,
            version: service.version.clone(),
            parameters: serde_json::to_value(parameters).map_err(|e| {
                ExternalServiceError::InternalError {
                    reason: format!(
                        "Failed to serialize parameters of service {}: {}",
                        service.id, e
                    ),
                }
            })?,
        };
        // Imported services are never recreated, so there is nothing to check.
        let Some((engine, replacement)) = instance.recreate_plan(&config) else {
            // An engine outside the guard (Garage) is held to the storage it
            // states instead (#2555 review).
            if let Some(storage) = instance.unguarded_storage(&config) {
                return self
                    .ensure_unguarded_recreate_keeps_data(
                        service,
                        instance.as_ref(),
                        &storage,
                        operation,
                    )
                    .await;
            }
            return Ok(());
        };
        let docker = self.require_docker()?;
        crate::externalsvc::recreate_guard::preflight(
            docker.as_ref(),
            engine,
            &service.name,
            &instance.get_docker_container_name(),
            &replacement,
            operation,
        )
        .await
        .map_err(|e| {
            if e.is_refusal() {
                ExternalServiceError::DataSafetyRefusal {
                    service_id: service.id,
                    name: service.name.clone(),
                    reason: e.to_string(),
                }
            } else {
                ExternalServiceError::DockerError {
                    id: service.id,
                    reason: e.to_string(),
                }
            }
        })?;
        Ok(())
    }

    /// Refuse to rename a local service that already has Docker resources
    /// under its current name: its data volume cannot follow the rename, so
    /// the renamed service would come up empty (#1415 class).
    pub(super) async fn ensure_rename_keeps_data(
        &self,
        service: &external_services::Model,
        new_name: &str,
    ) -> Result<(), ExternalServiceError> {
        if service.node_id.is_some() {
            // Its resources are on a worker this process cannot inspect, and
            // they are named after the service just the same.
            return Err(ExternalServiceError::DataSafetyRefusal {
                service_id: service.id,
                name: service.name.clone(),
                reason: format!(
                    "renaming it to '{new_name}' would start it on new, empty storage on its \
                     worker node: its container and volume are named after the current name. \
                     Nothing was changed. Keep the current name, or back the service up and \
                     restore it into a new service with the name you want"
                ),
            });
        }
        let parameters = self.get_service_parameters(service.id).await?;
        let service_type = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service.id,
                service_type: service.service_type.clone(),
            }
        })?;
        let instance = self.create_service_instance_for_parameters(
            service.name.clone(),
            service_type,
            &parameters,
        )?;
        let refuse = |resource: String| ExternalServiceError::DataSafetyRefusal {
            service_id: service.id,
            name: service.name.clone(),
            reason: format!(
                "renaming it to '{new_name}' would start it on new, empty storage: its data is in \
                 Docker resource '{resource}', which is named after the current service name and \
                 cannot be renamed. Nothing was changed. Keep the current name, or back the \
                 service up and restore it into a new service with the name you want"
            ),
        };
        let Some(names) = instance.docker_resource_names() else {
            return Err(refuse(instance.get_docker_container_name()));
        };
        let docker = self.require_docker()?;
        for volume in names.volumes {
            match docker.inspect_volume(&volume).await {
                Ok(_) => return Err(refuse(volume)),
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 404, ..
                }) => {}
                Err(e) => {
                    return Err(ExternalServiceError::DockerError {
                        id: service.id,
                        reason: format!(
                            "Failed to check volume '{}' before renaming service {}: {}",
                            volume, service.id, e
                        ),
                    })
                }
            }
        }
        for container in names.containers {
            match docker
                .inspect_container(
                    &container,
                    None::<bollard::query_parameters::InspectContainerOptions>,
                )
                .await
            {
                Ok(_) => return Err(refuse(container)),
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 404, ..
                }) => {}
                Err(e) => {
                    return Err(ExternalServiceError::DockerError {
                        id: service.id,
                        reason: format!(
                            "Failed to check container '{}' before renaming service {}: {}",
                            container, service.id, e
                        ),
                    })
                }
            }
        }
        Ok(())
    }

    pub(super) async fn ensure_new_local_service_resources_unused(
        &self,
        service: &external_services::Model,
    ) -> Result<(), ExternalServiceError> {
        if service.node_id.is_some() {
            return Ok(());
        }
        let parameters = self.get_service_parameters(service.id).await?;
        let service_type = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service.id,
                service_type: service.service_type.clone(),
            }
        })?;
        let instance = self.create_service_instance_for_parameters(
            service.name.clone(),
            service_type,
            &parameters,
        )?;
        let names = instance.docker_resource_names().ok_or_else(|| {
            ExternalServiceError::InternalError {
                reason: format!("Cannot safely create service '{}': its engine does not report owned Docker resources", service.name),
            }
        })?;
        let docker = self.require_docker()?;
        for container in names.containers {
            match docker
                .inspect_container(
                    &container,
                    None::<bollard::query_parameters::InspectContainerOptions>,
                )
                .await
            {
                Ok(_) => {
                    return Err(ExternalServiceError::ServiceResourceConflict {
                        name: service.name.clone(),
                        resource: container,
                    })
                }
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 404, ..
                }) => {}
                Err(error) => {
                    return Err(ExternalServiceError::DockerError {
                        id: service.id,
                        reason: format!(
                            "Failed to inspect new service '{}' container '{container}': {error}",
                            service.name
                        ),
                    })
                }
            }
        }
        // A stale volume must not become a new service's data by name alone.
        for volume in names.volumes {
            match docker.inspect_volume(&volume).await {
                Ok(_) => {
                    return Err(ExternalServiceError::ServiceResourceConflict {
                        name: service.name.clone(),
                        resource: volume,
                    })
                }
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 404, ..
                }) => {}
                Err(error) => {
                    return Err(ExternalServiceError::DockerError {
                        id: service.id,
                        reason: format!(
                            "Failed to inspect new service '{}' volume '{volume}': {error}",
                            service.name
                        ),
                    })
                }
            }
        }
        Ok(())
    }

    pub(super) async fn reserve_imported_container(
        &self,
        txn: &sea_orm::DatabaseTransaction,
        container_id: &str,
        container_name: &str,
    ) -> Result<(), ExternalServiceError> {
        use sea_orm::ConnectionTrait;
        txn.execute(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT pg_advisory_xact_lock(hashtextextended('external-service-container:' || $1, 0))",
            [container_id.into()],
        ))
        .await?;
        let canonical_owner = Expr::cust_with_values(
            "CASE service_type WHEN 'postgres' THEN 'postgres-' WHEN 'redis' THEN 'redis-' WHEN 'kv' THEN 'redis-' WHEN 'mariadb' THEN 'mariadb-' WHEN 'mongodb' THEN 'temps-mongodb-' WHEN 'rustfs' THEN 'rustfs-' WHEN 'blob' THEN 'rustfs-' WHEN 's3' THEN 'rustfs-' WHEN 'minio' THEN 'minio-' ELSE NULL END || name = $1",
            [container_name],
        );
        let minio_owner = Expr::cust_with_values(
            "service_type = 's3' AND 'minio-' || name = $1",
            [container_name],
        );
        // Only the two built-in services have historical aliases. Arbitrary
        // user names must not claim another service's prefixed workload.
        let legacy_builtin_owner = Expr::cust_with_values(
            "(service_type = 'blob' AND name = 'temps-blob' AND $1 = 'rustfs-blob-temps-blob') OR (service_type IN ('kv', 'redis') AND name = 'temps-kv' AND $1 = 'redis-kv-temps-kv')",
            [container_name],
        );
        let registered_owners = external_services::Entity::find()
            .filter(external_services::Column::NodeId.is_null())
            .filter(
                Condition::any()
                    .add(external_services::Column::ContainerName.eq(container_name))
                    .add(canonical_owner)
                    .add(minio_owner)
                    .add(legacy_builtin_owner),
            );
        if let Some(existing) = registered_owners.clone().one(txn).await? {
            return Err(ExternalServiceError::ServiceContainerConflict {
                container: container_name.to_string(),
                existing_service_id: existing.id,
            });
        }
        // A clone's active run owns its canonical container before its
        // service row is registered. An alias import must not adopt it in
        // that interval. Join its template in one bounded ownership query.
        let restore = txn.query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT r.id FROM restore_runs r JOIN external_services s ON s.id = r.source_service_id WHERE r.status IN ('pending', 'running') AND r.target_service_name IS NOT NULL AND ((CASE s.service_type WHEN 'postgres' THEN 'postgres-' WHEN 'redis' THEN 'redis-' WHEN 'kv' THEN 'redis-' WHEN 'mariadb' THEN 'mariadb-' WHEN 'mongodb' THEN 'temps-mongodb-' WHEN 'rustfs' THEN 'rustfs-' WHEN 'blob' THEN 'rustfs-' WHEN 's3' THEN 'rustfs-' WHEN 'minio' THEN 'minio-' ELSE NULL END || r.target_service_name) = $1 OR (s.service_type = 's3' AND 'minio-' || r.target_service_name = $1)) LIMIT 1",
            [container_name.into()],
        )).await?;
        if let Some(restore) = restore {
            return Err(ExternalServiceError::ServiceContainerRestoreConflict {
                container: container_name.to_string(),
                restore_run_id: restore.try_get("", "id")?,
            });
        }
        // Registration commits its service row before the run becomes
        // terminal. Recheck after the active-run snapshot to cover that
        // handoff when a differently named import uses a different name lock.
        if let Some(existing) = registered_owners.one(txn).await? {
            return Err(ExternalServiceError::ServiceContainerConflict {
                container: container_name.to_string(),
                existing_service_id: existing.id,
            });
        }
        // Imports made before the plaintext ownership column existed may
        // retain their actual container name only in encrypted parameters.
        // Stream this compatibility check; do not load all service configs.
        {
            use futures::TryStreamExt;
            let mut legacy = external_services::Entity::find()
                .filter(external_services::Column::NodeId.is_null())
                .filter(external_services::Column::ContainerName.is_null())
                .filter(external_services::Column::Config.is_not_null())
                .stream(txn)
                .await?;
            while let Some(service) = legacy.try_next().await? {
                let config = service.config.as_deref().unwrap_or_default();
                let plaintext =
                    self.encryption_service
                        .decrypt_string(config)
                        .map_err(|error| ExternalServiceError::DecryptionFailed {
                            service_id: service.id,
                            param_name: "config".to_string(),
                            reason: format!("Cannot verify existing container ownership: {error}"),
                        })?;
                let parameters: serde_json::Value =
                    serde_json::from_str(&plaintext).map_err(|error| {
                        ExternalServiceError::InternalError {
                            reason: format!(
                                "Cannot verify container ownership for service {}: {error}",
                                service.id
                            ),
                        }
                    })?;
                if parameters
                    .get("container_name")
                    .and_then(|value| value.as_str())
                    .is_some_and(|name| {
                        name.trim_start_matches('/') == container_name || name == container_id
                    })
                {
                    return Err(ExternalServiceError::ServiceContainerConflict {
                        container: container_name.to_string(),
                        existing_service_id: service.id,
                    });
                }
            }
        }
        if let Some(member) = service_members::Entity::find()
            .filter(service_members::Column::NodeId.is_null())
            .filter(service_members::Column::ContainerName.eq(container_name))
            .one(txn)
            .await?
        {
            return Err(ExternalServiceError::ServiceContainerConflict {
                container: container_name.to_string(),
                existing_service_id: member.service_id,
            });
        }
        Ok(())
    }

    pub(super) async fn ensure_unambiguous_service_name(
        &self,
        service: &external_services::Model,
    ) -> Result<(), ExternalServiceError> {
        if let Some(existing) = external_services::Entity::find()
            .filter(external_services::Column::Name.eq(&service.name))
            .filter(external_services::Column::Id.ne(service.id))
            .one(self.db.as_ref())
            .await?
        {
            return Err(ExternalServiceError::AmbiguousServiceName {
                service_id: service.id,
                name: service.name.clone(),
                existing_service_id: existing.id,
            });
        }
        Ok(())
    }

    /// Load a cluster's parameters, generating and persisting its SCRAM
    /// secrets (see `ClusterAuthSecrets`) if it has none yet.
    ///
    /// Returns the (decrypted) parameters including the secrets, the secrets
    /// themselves, and whether they were generated by this call — which means
    /// the cluster predates SCRAM auth and its running members still have to
    /// be upgraded with [`Self::upgrade_cluster_auth`].
    /// Preserve infrastructure credentials when saving a stale configuration.
    /// Every existing-service config writer uses the same row lock as generation.
    pub(super) async fn persist_service_config(
        &self,
        service_id: i32,
        active: external_services::ActiveModel,
    ) -> Result<external_services::Model, ExternalServiceError> {
        let txn = begin_bounded_transaction(
            &self.db,
            service_id,
            "saving the configuration of",
            SERVICE_LOCK_TIMEOUT,
        )
        .await?;
        let updated = match self
            .persist_service_config_in_transaction(service_id, active, &txn)
            .await
        {
            Ok(updated) => updated,
            Err(error) => {
                // Roll back now: leaving it to Drop keeps the row lock and
                // the name's advisory lock until the connection is recycled.
                let error = lock_timeout_or_database_error(
                    service_id,
                    "saving the configuration of",
                    SERVICE_LOCK_TIMEOUT,
                    error,
                );
                return Err(rollback_before_error(txn, error).await);
            }
        };
        txn.commit().await?;
        Ok(updated)
    }

    /// Refuse a service name that is already taken or reserved, without
    /// keeping any lock: the check runs in a short transaction that is rolled
    /// back before this returns, so callers can go on to Docker work.
    pub(super) async fn ensure_service_name_available(
        &self,
        service_id: i32,
        name: &str,
    ) -> Result<(), ExternalServiceError> {
        let txn = begin_bounded_transaction(
            &self.db,
            service_id,
            "checking the new name of",
            SERVICE_LOCK_TIMEOUT,
        )
        .await?;
        if let Err(error) = reserve_service_name(&txn, name, Some(service_id)).await {
            let error = lock_timeout_or_database_error(
                service_id,
                "checking the new name of",
                SERVICE_LOCK_TIMEOUT,
                error,
            );
            return Err(rollback_before_error(txn, error).await);
        }
        txn.rollback().await?;
        Ok(())
    }

    async fn persist_service_config_in_transaction(
        &self,
        service_id: i32,
        mut active: external_services::ActiveModel,
        txn: &sea_orm::DatabaseTransaction,
    ) -> Result<external_services::Model, ExternalServiceError> {
        if let sea_orm::ActiveValue::Set(name) = &active.name {
            reserve_service_name(txn, name, Some(service_id)).await?;
        }
        let current = external_services::Entity::find_by_id(service_id)
            .lock_exclusive()
            .one(txn)
            .await?
            .ok_or(ExternalServiceError::ServiceNotFound { id: service_id })?;
        let parse =
            |encrypted: &str| -> Result<HashMap<String, serde_json::Value>, ExternalServiceError> {
                let json = self
                    .encryption_service
                    .decrypt_string(encrypted)
                    .map_err(|e| ExternalServiceError::InternalError {
                        reason: format!("Failed to decrypt service config: {e}"),
                    })?;
                let value: serde_json::Value = serde_json::from_str(&json).map_err(|e| {
                    ExternalServiceError::InternalError {
                        reason: format!(
                            "Failed to parse service config for service {service_id}: {e}"
                        ),
                    }
                })?;
                // Older services can store valid non-object JSON. It has no
                // cluster credentials to preserve and may be replaced safely.
                Ok(value
                    .as_object()
                    .map(|map| map.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                    .unwrap_or_default())
            };
        if let Some(encrypted) = current.config.as_deref() {
            let stored = parse(encrypted)?;
            let auth =
                crate::externalsvc::postgres_cluster::ClusterAuthSecrets::from_parameters(&stored)
                    .map_err(|e| ExternalServiceError::ParameterValidationFailed {
                        service_id,
                        reason: e.to_string(),
                    })?;
            let proposed = match &active.config {
                sea_orm::ActiveValue::Set(Some(value))
                | sea_orm::ActiveValue::Unchanged(Some(value)) => Some(parse(value)?),
                _ if auth.is_some() => {
                    return Err(ExternalServiceError::ParameterValidationFailed {
                        service_id,
                        reason: "Cluster credentials cannot be removed".to_string(),
                    })
                }
                _ => None,
            };
            if let Some(mut parameters) = proposed {
                // The overlay address and its order are merged here, under
                // the lock: a copy read before a later observation of the
                // address was stored does not write the older one back.
                let kept =
                    super::service_addresses::keep_later_observed_address(&stored, &mut parameters);
                if let Some(kept) = &kept {
                    tracing::info!(
                        service_id,
                        stored_observed = %super::service_addresses::describe(kept),
                        "kept the stored overlay address, observed after the one in the \
                         configuration being saved"
                    );
                }
                let mut changed = kept.is_some();
                if let Some(node_id) = current.node_id {
                    let refused = super::service_addresses::keep_address_inside_node_subnet(
                        txn,
                        node_id,
                        &stored,
                        &mut parameters,
                    )
                    .await?;
                    if let Some(refused) = refused {
                        tracing::warn!(
                            service_id,
                            node_id,
                            address = %refused,
                            "refused to store an overlay address outside the node's overlay \
                             subnet; the stored address is kept"
                        );
                        changed = true;
                    }
                }
                if let Some(auth) = auth {
                    auth.insert_into(&mut parameters);
                    if cluster_auth_version(&stored) >= CLUSTER_INFRA_AUTH_VERSION {
                        parameters.insert(
                            CLUSTER_AUTH_VERSION_KEY.to_string(),
                            stored[CLUSTER_AUTH_VERSION_KEY].clone(),
                        );
                    }
                    changed = true;
                }
                if changed {
                    active.config = Set(Some(self.encrypt_parameters(&parameters)?));
                }
            }
        }
        Ok(active.update(txn).await?)
    }

    pub(super) async fn store_inferred_parameters(
        &self,
        service_id: i32,
        _service_instance: &dyn ExternalService,
        inferred_params: HashMap<String, String>,
    ) -> Result<(), ExternalServiceError> {
        // Get current parameters
        let mut current_params = self.get_service_parameters(service_id).await?;

        // Only merge parameters that are truly auto-generated/inferred
        // Skip user-facing parameters like docker_image, host, database, etc.
        for (key, value) in inferred_params {
            if Self::is_inferred_parameter(&key) {
                current_params.insert(key, serde_json::Value::String(value));
            }
        }

        // Serialize updated config to JSON and encrypt
        let encrypted_config = self.encrypt_parameters(&current_params)?;

        // Update service config
        let service = self.get_service(service_id).await?;
        let mut service_update: external_services::ActiveModel = service.into();
        service_update.config = Set(Some(encrypted_config));
        service_update.updated_at = Set(Utc::now());
        self.persist_service_config(service_id, service_update)
            .await?;

        Ok(())
    }

    pub(super) fn is_inferred_parameter(key: &str) -> bool {
        // Only truly inferred/auto-generated parameters should be merged here.
        // User-provided parameters (docker_image, etc.) should NOT be overwritten by inferred values.
        // Inferred parameters are those auto-generated by the init() method:
        // - Actual port mappings/addresses after container creation
        // - Connection strings derived from the deployed service
        // - Auto-generated passwords (when not provided or invalid)
        // - Other runtime-determined values
        matches!(
            key,
            // Only include truly inferred values
            "port"
                | "connection_string"
                | "local_address"
                | "inferred_port"
                | "password"
                | "root_password"
                // Overlay ("temps-overlay") IP reported by the agent for a
                // remote service container. Changes every time the container
                // is recreated, so it must be refreshed like `port` rather
                // than treated as user-provided config.
                | "compute_ip"
                // When the agent observed that IP (or, unstamped, when it
                // was received), so an older report cannot replace it.
                | "compute_ip_observed"
                | "compute_ip_received_at"
                // S3/MinIO server kind (`rustfs`/`minio`) that `init()`
                // resolved from the image metadata for a service created
                // without one; an explicit value comes back unchanged.
                | "server"
                // Garage's admin API port: when the requested one is taken,
                // `provision` starts the container on a replacement, and
                // health checks and bucket operations must follow it.
                | "admin_port"
                // RustFS's console port, moved by `init` like its API port
                // when the requested one is held by another process. Left
                // as requested, every later save found the container off the
                // stored port and recreated a healthy service for nothing
                // (#2555 review).
                | "console_port"
        )
    }

    // Add this new helper method
    pub(super) fn generate_slug(name: &str) -> String {
        name.to_lowercase()
            .chars()
            .filter_map(|c| {
                if c.is_alphanumeric() {
                    Some(c)
                } else if c.is_whitespace() {
                    Some('-')
                } else {
                    None
                }
            })
            .collect()
    }

    /// Convert HashMap<String, serde_json::Value> to HashMap<String, String>
    pub(in crate::services) fn params_to_strings(
        params: &HashMap<String, serde_json::Value>,
    ) -> HashMap<String, String> {
        params
            .iter()
            .map(|(k, v)| {
                let v_str = match v {
                    serde_json::Value::String(s) => s.clone(),
                    serde_json::Value::Number(n) => n.to_string(),
                    serde_json::Value::Bool(b) => b.to_string(),
                    serde_json::Value::Null => String::new(),
                    _ => v.to_string(),
                };
                (k.clone(), v_str)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_support::*;
    use sea_orm::TransactionTrait;
    use std::sync::Arc;
    use temps_entities::external_services;

    /// A manager on a fake Docker API where no image exists or can be
    /// pulled, with the calls it received.
    async fn manager_without_images() -> (ExternalServiceManager, temps_docker_capture::FakeDocker)
    {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        fake.respond(
            temps_docker_capture::Method::POST,
            "/images/create",
            404,
            serde_json::json!({ "message": "manifest for temps-missing:9 not found: manifest unknown" }),
        );
        fake.respond(
            temps_docker_capture::Method::GET,
            "/images/",
            404,
            serde_json::json!({ "message": "No such image: temps-missing:9" }),
        );
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let manager = ExternalServiceManager::new(
            db.clone(),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "image-availability-test",
            )),
            Arc::new(fake.docker()),
            Arc::new(temps_dns::DnsRegistry::new(db)),
        );
        (manager, fake)
    }

    fn image(value: serde_json::Value) -> HashMap<String, serde_json::Value> {
        HashMap::from([("docker_image".to_string(), value)])
    }

    /// Review of #2555: an update to an image tag that is not on the host
    /// and cannot be pulled was saved, the running container stopped, and
    /// only then the pull failed: the service stayed down while its row
    /// said running. The image is pulled first now, and a failed pull is
    /// refused as invalid without stopping, removing or creating anything.
    #[tokio::test]
    async fn an_image_that_cannot_be_pulled_is_refused_before_anything_stops() {
        let (manager, fake) = manager_without_images().await;
        let service = external_services::Model {
            service_type: "redis".to_string(),
            ..encrypted_service_model(7, serde_json::json!({}))
        };

        let error = manager
            .ensure_new_image_available(&service, &image(serde_json::json!("temps-missing:9")))
            .await
            .expect_err("an unpullable image is refused");

        match error {
            ExternalServiceError::ParameterValidationFailed { service_id, reason } => {
                assert_eq!(service_id, 7);
                assert!(reason.contains("temps-missing:9"), "{reason}");
                assert!(reason.contains("not stopped"), "{reason}");
            }
            other => panic!("expected a validation error, got {other:?}"),
        }
        let touched: Vec<String> = fake
            .calls()
            .into_iter()
            .filter(|call| call.path.contains("/containers"))
            .map(|call| call.to_string())
            .collect();
        assert!(touched.is_empty(), "no container was touched: {touched:?}");

        // A remote service pulls on its own node: nothing is asked here.
        let remote = external_services::Model {
            node_id: Some(3),
            ..service
        };
        let calls_before = fake.calls().len();
        manager
            .ensure_new_image_available(&remote, &image(serde_json::json!("temps-missing:9")))
            .await
            .expect("a remote service is not checked on this host");
        assert_eq!(fake.calls().len(), calls_before);
    }

    /// Review of #2555: the check pulled the requested name, while MinIO
    /// creates its container from `quay.io/minio/minio:<tag>` for a former
    /// Docker Hub default and retags a local Docker Hub copy when the quay.io
    /// one cannot be pulled. MinIO no longer publishes either, so an image
    /// the engine would use from the host was refused. The engine's image is
    /// checked now, with the local copies it falls back to.
    #[tokio::test]
    async fn a_minio_image_the_engine_finds_on_the_host_is_accepted() {
        const TAG: &str = "RELEASE.2025-04-22T22-12-26Z";
        // The parameters an update of a MinIO service checks: its backend
        // picks the engine.
        let minio_image = |reference: String| {
            HashMap::from([
                ("backend".to_string(), serde_json::json!("minio")),
                ("docker_image".to_string(), serde_json::json!(reference)),
            ])
        };
        let minio = external_services::Model {
            service_type: "s3".to_string(),
            ..encrypted_service_model(7, serde_json::json!({}))
        };

        // Asked for the Docker Hub spelling; the host holds the quay.io image
        // the container is created from.
        let (manager, fake) = manager_without_images().await;
        fake.respond(
            temps_docker_capture::Method::GET,
            &format!("/images/quay.io/minio/minio:{TAG}/json"),
            200,
            serde_json::json!({ "Id": "sha256:minio" }),
        );
        manager
            .ensure_new_image_available(&minio, &minio_image(format!("minio/minio:{TAG}")))
            .await
            .expect("the quay.io image the engine uses is on the host");

        // Asked for the quay.io image; the host holds it only under the
        // Docker Hub spelling, which the engine retags.
        let (manager, fake) = manager_without_images().await;
        fake.respond(
            temps_docker_capture::Method::GET,
            &format!("/images/minio/minio:{TAG}/json"),
            200,
            serde_json::json!({ "Id": "sha256:minio" }),
        );
        manager
            .ensure_new_image_available(&minio, &minio_image(format!("quay.io/minio/minio:{TAG}")))
            .await
            .expect("the local Docker Hub copy the engine retags is accepted");

        // On a host with neither, it is refused, naming the image used.
        let (manager, _fake) = manager_without_images().await;
        let error = manager
            .ensure_new_image_available(&minio, &minio_image(format!("minio/minio:{TAG}")))
            .await
            .expect_err("no copy of the image is on the host");
        assert!(
            matches!(
                &error,
                ExternalServiceError::ParameterValidationFailed { reason, .. }
                    if reason.contains(&format!("used as 'quay.io/minio/minio:{TAG}'"))
            ),
            "{error:?}"
        );
    }

    /// Review of #2555: the pull ran before the engine's own image policy,
    /// so an image PostgreSQL refuses (`postgres:18` is not on its allowed
    /// list) was pulled onto the host first. And `docker_image` sent as a
    /// number (`--set docker_image=8`) read as "no image", was saved, and
    /// failed only once the container was stopped. Both are refused as
    /// invalid with no Docker call at all, for a remote service too.
    #[tokio::test]
    async fn a_disallowed_or_malformed_image_is_refused_before_any_pull() {
        let (manager, fake) = manager_without_images().await;
        let postgres = encrypted_service_model(7, serde_json::json!({}));

        let disallowed = manager
            .ensure_new_image_available(&postgres, &image(serde_json::json!("postgres:18")))
            .await
            .expect_err("an image outside the engine's policy is refused");
        match disallowed {
            ExternalServiceError::ParameterValidationFailed { service_id, reason } => {
                assert_eq!(service_id, 7);
                assert!(reason.contains("postgres:18"), "{reason}");
                assert!(reason.contains("is not supported"), "{reason}");
                assert!(reason.contains("nothing was saved or pulled"), "{reason}");
            }
            other => panic!("expected a validation error, got {other:?}"),
        }

        let remote = external_services::Model {
            node_id: Some(3),
            ..postgres.clone()
        };
        for service in [&postgres, &remote] {
            for malformed in [
                serde_json::json!(null),
                serde_json::json!(8),
                serde_json::json!(""),
                serde_json::json!("  "),
                serde_json::json!({ "image": "redis:8" }),
            ] {
                let error = manager
                    .ensure_new_image_available(service, &image(malformed.clone()))
                    .await
                    .expect_err("a docker_image that is not an image name is refused");
                assert!(
                    matches!(
                        &error,
                        ExternalServiceError::ParameterValidationFailed { reason, .. }
                            if reason.contains("non-empty string")
                    ),
                    "{malformed}: {error:?}"
                );
            }
        }

        assert!(
            fake.calls().is_empty(),
            "nothing was pulled or inspected: {:?}",
            fake.calls()
        );
    }

    #[tokio::test]
    async fn test_slug_generation() {
        // Test the slug generation logic
        assert_eq!(
            ExternalServiceManager::generate_slug("My Service Name"),
            "my-service-name"
        );
        assert_eq!(
            ExternalServiceManager::generate_slug("Service@#$123"),
            "service123"
        );
        assert_eq!(
            ExternalServiceManager::generate_slug("   Spaces   Everywhere   "),
            "---spaces---everywhere---"
        );
    }

    /// `initialize_plugin_service` runs on every boot, so the write-back it
    /// performs must be able to correct the port without touching anything
    /// the operator configured. `store_inferred_parameters` merges only keys
    /// this predicate accepts — if `docker_image` or the credentials ever
    /// leaked into it, a restart would silently overwrite operator config.
    #[test]
    fn write_back_corrects_the_port_and_leaves_operator_config_alone() {
        assert!(
            ExternalServiceManager::is_inferred_parameter("port"),
            "the port must be written back, or health_probe keeps reading a stale one"
        );
        assert!(
            ExternalServiceManager::is_inferred_parameter("admin_port"),
            "a Garage admin port moved by provisioning must be written back"
        );
        assert!(
            ExternalServiceManager::is_inferred_parameter("console_port"),
            "a RustFS console port moved by init must be written back"
        );

        for operator_set in ["docker_image", "access_key", "secret_key", "host", "region"] {
            assert!(
                !ExternalServiceManager::is_inferred_parameter(operator_set),
                "'{operator_set}' is operator-facing and must survive a plugin re-init"
            );
        }
    }

    /// Saves service 9's configuration over `stored`, as `proposed` (read
    /// before `stored` was written), and returns the parameters written.
    async fn save_over(
        stored: serde_json::Value,
        proposed: serde_json::Value,
    ) -> HashMap<String, serde_json::Value> {
        save_over_on(None, stored, proposed).await
    }

    /// Review of #2555: when another process held the requested RustFS
    /// console port, `init` published the console on a fallback port but the
    /// requested one stayed stored, so every identical save found the
    /// container off the stored port and recreated a healthy service, still
    /// answering 200. The port the container publishes is stored, as its API
    /// port is: the stored and returned value is the real binding, and a
    /// save of it finds nothing to apply.
    #[tokio::test]
    async fn a_console_port_moved_by_init_is_stored_as_published() {
        let stored = serde_json::json!({
            "port": "9100",
            "console_port": "9101",
            "access_key": "operator-access",
        });
        let row = encrypted_service_model(9, stored);
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![row.clone()], vec![row.clone()]])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 0,
                }])
                .append_query_results([vec![row.clone()], vec![row.clone()]])
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db.clone());
        let instance = crate::externalsvc::postgres::PostgresService::new(
            "unused".to_string(),
            Arc::new(bollard::Docker::connect_with_http_defaults().expect("a client")),
        );
        manager
            .store_inferred_parameters(
                9,
                &instance,
                HashMap::from([
                    ("port".to_string(), "9100".to_string()),
                    ("console_port".to_string(), "9102".to_string()),
                    ("access_key".to_string(), "engine-default".to_string()),
                ]),
            )
            .await
            .expect("stored");
        let encryption = Arc::clone(&manager.encryption_service);
        drop(manager);
        let log = Arc::try_unwrap(db)
            .unwrap_or_else(|_| panic!("test database still has owners"))
            .into_transaction_log();
        let written: serde_json::Value = log
            .iter()
            .flat_map(|transaction| transaction.statements().to_vec())
            .filter(|statement| statement.sql.starts_with("UPDATE"))
            .flat_map(|statement| statement.values.map(|values| values.0).unwrap_or_default())
            .find_map(|value| match value {
                sea_orm::Value::String(Some(text)) => encryption.decrypt_string(&text).ok(),
                _ => None,
            })
            .map(|json| serde_json::from_str(&json).expect("json"))
            .expect("the configuration is written");
        assert_eq!(
            written["console_port"], "9102",
            "the published console port"
        );
        assert_eq!(
            written["access_key"], "operator-access",
            "operator config kept"
        );
    }

    /// [`save_over`] for a service on `node` (a worker), whose overlay
    /// subnet is read while the configuration is saved.
    async fn save_over_on(
        node: Option<temps_entities::nodes::Model>,
        stored: serde_json::Value,
        proposed: serde_json::Value,
    ) -> HashMap<String, serde_json::Value> {
        let mut row = encrypted_service_model(9, stored);
        row.node_id = node.as_ref().map(|node| node.id);
        let mut mock = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 0,
            }])
            .append_query_results([vec![row.clone()]]);
        if let Some(node) = node {
            mock = mock.append_query_results([vec![node]]);
        }
        let db = Arc::new(
            mock.append_query_results([vec![row.clone()]])
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db.clone());
        let proposed: HashMap<String, serde_json::Value> =
            serde_json::from_value(proposed).unwrap();
        let mut active: external_services::ActiveModel = row.into();
        active.config = Set(Some(manager.encrypt_parameters(&proposed).unwrap()));
        manager.persist_service_config(9, active).await.unwrap();
        let encryption = Arc::clone(&manager.encryption_service);
        drop(manager);
        let db = Arc::try_unwrap(db).unwrap_or_else(|_| panic!("test database still has owners"));
        let log = db.into_transaction_log();
        let update = log[0]
            .statements()
            .iter()
            .find(|s| s.sql.starts_with("UPDATE"))
            .cloned()
            .expect("the configuration is written");
        update
            .values
            .expect("the update binds its values")
            .0
            .into_iter()
            .find_map(|value| match value {
                sea_orm::Value::String(Some(text)) => encryption.decrypt_string(&text).ok(),
                _ => None,
            })
            .map(|json| serde_json::from_str(&json).unwrap())
            .expect("an encrypted configuration is written")
    }

    /// A configuration read before a later observation of the service's
    /// overlay address was stored (a create's answer that waited while a
    /// heartbeat stored seq 3, a settings save) does not write its older
    /// address and order back: the pair stored under the row lock is kept,
    /// and the rest of the configuration is saved.
    #[tokio::test]
    async fn a_save_keeps_an_overlay_address_observed_after_the_copy_it_carries() {
        let written = save_over(
            serde_json::json!({
                "compute_ip": "10.0.4.251",
                "compute_ip_observed": "test-agent-boot/3",
                "port": "5432",
            }),
            serde_json::json!({
                "compute_ip": "10.0.4.252",
                "compute_ip_observed": "test-agent-boot/2",
                "port": "5433",
            }),
        )
        .await;
        assert_eq!(written["compute_ip"], "10.0.4.251");
        assert_eq!(written["compute_ip_observed"], "test-agent-boot/3");
        assert_eq!(written["port"], "5433", "the rest is saved");

        // No order at all (a copy read before any was recorded) does not
        // replace a recorded one either.
        let written = save_over(
            serde_json::json!({
                "compute_ip": "10.0.4.251",
                "compute_ip_observed": "test-agent-boot/3",
            }),
            serde_json::json!({ "compute_ip": "10.0.4.250", "port": "5433" }),
        )
        .await;
        assert_eq!(written["compute_ip"], "10.0.4.251");
        assert_eq!(written["compute_ip_observed"], "test-agent-boot/3");
    }

    /// A worker's overlay address outside its node's current subnet (a
    /// create answered while the subnet was reallocated) is not stored: the
    /// stored address and its order are kept, the rest is saved.
    #[tokio::test]
    async fn a_save_never_stores_an_overlay_address_outside_the_nodes_subnet() {
        let node = temps_entities::nodes::Model {
            compute_cidr: Some("10.0.4.0/24".to_string()),
            ..nodes_test_model(4)
        };
        let written = save_over_on(
            Some(node),
            serde_json::json!({
                "compute_ip": "10.0.4.251",
                "compute_ip_observed": "test-agent-boot/3",
            }),
            serde_json::json!({
                "compute_ip": "10.0.9.5",
                "compute_ip_observed": "test-agent-boot/4",
                "port": "5433",
            }),
        )
        .await;
        assert_eq!(written["compute_ip"], "10.0.4.251");
        assert_eq!(written["compute_ip_observed"], "test-agent-boot/3");
        assert_eq!(written["port"], "5433", "the rest is saved");
    }

    /// A newer observation (a create answered after what is stored) is
    /// written, as is one confirming the stored pair, and an address with
    /// no order stored is replaced by any.
    #[tokio::test]
    async fn a_save_writes_an_overlay_address_observed_after_the_stored_one() {
        let written = save_over(
            serde_json::json!({
                "compute_ip": "10.0.4.251",
                "compute_ip_observed": "test-agent-boot/3",
            }),
            serde_json::json!({
                "compute_ip": "10.0.4.252",
                "compute_ip_observed": "test-agent-boot/4",
            }),
        )
        .await;
        assert_eq!(written["compute_ip"], "10.0.4.252");
        assert_eq!(written["compute_ip_observed"], "test-agent-boot/4");

        let written = save_over(
            serde_json::json!({ "compute_ip": "10.0.4.251" }),
            serde_json::json!({
                "compute_ip": "10.0.4.252",
                "compute_ip_received_at": "2030-03-17T17:46:40Z",
            }),
        )
        .await;
        assert_eq!(written["compute_ip"], "10.0.4.252");
        assert_eq!(written["compute_ip_received_at"], "2030-03-17T17:46:40Z");
    }

    #[tokio::test]
    async fn imported_container_reservation_rejects_existing_owner_before_validation() {
        let existing = encrypted_service_model(17, serde_json::json!({}));
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .append_query_results([vec![existing]])
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db.clone());
        let txn = db.begin().await.unwrap();
        let error = manager
            .reserve_imported_container(&txn, "immutable-container-id", "postgres-test")
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ExternalServiceError::ServiceContainerConflict {
                existing_service_id: 17,
                ..
            }
        ));
        txn.rollback().await.unwrap();
        drop(manager);
        let db = Arc::try_unwrap(db).unwrap_or_else(|_| panic!("test database still has owners"));
        let log = db.into_transaction_log();
        let statements = log[0].statements();
        let lock = statements
            .iter()
            .position(|s| s.sql.contains("pg_advisory_xact_lock"))
            .unwrap();
        let owner = statements
            .iter()
            .position(|s| s.sql.contains("SELECT") && s.sql.contains("external_services"))
            .unwrap();
        assert!(lock < owner);
        assert!(statements.iter().all(|s| !s.sql.contains("INSERT")));
    }

    #[tokio::test]
    async fn imported_container_reservation_refuses_an_unregistered_clone() {
        let owner =
            std::collections::BTreeMap::from([("id".to_string(), sea_orm::Value::Int(Some(41)))]);
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .append_query_results([Vec::<external_services::Model>::new()])
                .append_query_results([vec![owner]])
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db.clone());
        let txn = db.begin().await.unwrap();
        let error = manager
            .reserve_imported_container(&txn, "owned-clone-id", "postgres-copy")
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ExternalServiceError::ServiceContainerRestoreConflict {
                restore_run_id: 41,
                ..
            }
        ));
        txn.rollback().await.unwrap();
    }

    #[tokio::test]
    async fn imported_container_reservation_rechecks_registration_after_clone_handoff() {
        let owner = encrypted_service_model(23, serde_json::json!({}));
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .append_query_results([Vec::<external_services::Model>::new()])
                .append_query_results([
                    Vec::<std::collections::BTreeMap<String, sea_orm::Value>>::new(),
                ])
                .append_query_results([vec![owner]])
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db.clone());
        let txn = db.begin().await.unwrap();
        let error = manager
            .reserve_imported_container(&txn, "owned-clone-id", "postgres-copy")
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ExternalServiceError::ServiceContainerConflict {
                existing_service_id: 23,
                ..
            }
        ));
        txn.rollback().await.unwrap();
    }
}
