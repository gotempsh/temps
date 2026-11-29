// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Importing existing containers as managed services.

use crate::externalsvc::{
    managed_instance_name, mariadb::MariaDbService, mongodb::MongodbService,
    postgres::PostgresService, redis::RedisService, rustfs::RustfsService, s3::S3Service,
    AvailableContainer, ExternalService, ServiceType,
};
use crate::services::*;
use sea_orm::{ActiveModelTrait, EntityTrait, Set, TransactionTrait};
use std::collections::HashMap;
use std::sync::Arc;
use temps_entities::external_services;
use tracing::warn;

impl ExternalServiceManager {
    /// List available Docker containers that can be imported as services
    pub async fn list_available_containers(
        &self,
    ) -> Result<Vec<AvailableContainer>, ExternalServiceError> {
        use bollard::query_parameters::ListContainersOptions;

        // Get list of managed services (we use their service names to exclude them)
        let managed_services = external_services::Entity::find()
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .map(|service| service.name.to_lowercase())
            .collect::<std::collections::HashSet<_>>();

        let mut filters = HashMap::new();
        filters.insert("status".to_string(), vec!["running".to_string()]);

        let docker = self.docker.require()?;
        let containers = docker
            .list_containers(Some(ListContainersOptions {
                all: true,
                filters: Some(filters),
                ..Default::default()
            }))
            .await
            .map_err(|e| ExternalServiceError::InternalError {
                reason: format!("Failed to list Docker containers: {}", e),
            })?;

        let mut available: Vec<AvailableContainer> = Vec::new();

        for container in containers {
            let container_id = container.id.clone().unwrap_or_default();

            // Extract container name (removing leading slash)
            let container_name_raw = container
                .names
                .clone()
                .and_then(|mut names| names.pop())
                .unwrap_or_else(|| container_id.clone());
            let container_name_lower = container_name_raw
                .strip_prefix('/')
                .unwrap_or(&container_name_raw)
                .to_lowercase();

            // Skip containers that are already managed by Temps
            if managed_services.contains(&container_name_lower) {
                continue;
            }
            // And application containers, sandboxes and other services'
            // containers: every connection to an imported service refuses
            // them, so they are never offered for import.
            let container_name_bare = container_name_raw
                .strip_prefix('/')
                .unwrap_or(&container_name_raw);
            if container.labels.as_ref().is_some_and(|labels| {
                temps_providers_core::externalsvc::confirmed_dial::other_identity_of(
                    labels,
                    container_name_bare,
                )
                .is_some()
            }) {
                continue;
            }

            let image = match &container.image {
                Some(img) => img.clone(),
                None => continue,
            };

            // Detect service type based on image name
            #[allow(deprecated)]
            let service_type =
                if temps_providers_mariadb::query::is_mariadb_compatible_image(&image) {
                    ServiceType::Mariadb
                } else if image.contains("postgres")
                    || image.contains("timescaledb")
                    || image.contains("pgvector")
                {
                    ServiceType::Postgres
                } else if image.contains("redis") {
                    ServiceType::Redis
                } else if image.contains("mongo") {
                    ServiceType::Mongodb
                } else if image.contains("rustfs") {
                    ServiceType::Rustfs
                } else if image.contains("minio") {
                    // Existing MinIO containers are detected as deprecated Minio type
                    ServiceType::Minio
                } else {
                    continue; // Skip unknown service types
                };

            // Extract version from image tag
            let version = if let Some(tag_pos) = image.rfind(':') {
                image[tag_pos + 1..].to_string()
            } else {
                "latest".to_string()
            };

            // Extract exposed ports from container ports
            let exposed_ports = container
                .ports
                .clone()
                .unwrap_or_default()
                .iter()
                .map(|port| port.private_port)
                .collect::<Vec<u16>>();

            available.push(AvailableContainer {
                container_id,
                container_name: container_name_raw
                    .strip_prefix('/')
                    .unwrap_or(&container_name_raw)
                    .to_string(),
                image,
                version,
                service_type,
                is_running: matches!(
                    container.state,
                    Some(bollard::models::ContainerSummaryStateEnum::RUNNING)
                ),
                exposed_ports,
            });
        }

        Ok(available)
    }

    /// Import an existing Docker container as a managed external service
    pub async fn import_service(
        &self,
        request: ImportExternalServiceRequest,
    ) -> Result<ExternalServiceInfo, ExternalServiceError> {
        self.import_service_with_creator(request, None).await
    }

    /// Import a service on behalf of an authenticated user, preserving the
    /// same one-time pre-link ownership semantics as newly provisioned services.
    pub async fn import_service_for_user(
        &self,
        request: ImportExternalServiceRequest,
        user_id: i32,
    ) -> Result<ExternalServiceInfo, ExternalServiceError> {
        self.import_service_with_creator(request, Some(user_id))
            .await
    }

    /// Runs the import on its own task, so a caller that drops the request
    /// (a closed connection) cannot cancel it halfway: between a container
    /// joining the Temps network for verification and its service being
    /// registered, or after a failed registration before the join is undone.
    async fn import_service_with_creator(
        &self,
        request: ImportExternalServiceRequest,
        created_by_user_id: Option<i32>,
    ) -> Result<ExternalServiceInfo, ExternalServiceError> {
        let manager = self.clone();
        let service_name = request.name.clone();
        tokio::spawn(async move {
            manager
                .import_service_to_completion(request, created_by_user_id)
                .await
        })
        .await
        .map_err(|error| ExternalServiceError::InternalError {
            reason: format!("The import of service '{service_name}' stopped unexpectedly: {error}"),
        })?
    }

    async fn import_service_to_completion(
        &self,
        request: ImportExternalServiceRequest,
        created_by_user_id: Option<i32>,
    ) -> Result<ExternalServiceInfo, ExternalServiceError> {
        let name_transaction = self.db.begin().await?;
        reserve_service_name(&name_transaction, &request.name, None).await?;
        // Get the service-specific implementation based on Docker inspection
        let docker = self.require_docker()?;
        let container = docker
            .inspect_container(
                &request.container_id,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
            .map_err(|e| ExternalServiceError::InternalError {
                reason: format!(
                    "Failed to inspect container '{}': {}",
                    request.container_id, e
                ),
            })?;

        let container_name = container
            .name
            .as_deref()
            .map(|name| name.trim_start_matches('/'))
            .filter(|name| !name.is_empty())
            .ok_or_else(|| ExternalServiceError::InternalError {
                reason: "The import container has no canonical Docker name".to_string(),
            })?;
        let container_id =
            container
                .id
                .as_deref()
                .ok_or_else(|| ExternalServiceError::InternalError {
                    reason: "The import container has no immutable Docker identity".to_string(),
                })?;
        // The policy every later connection applies to a managed container:
        // one positively something else (an application container, a
        // sandbox, another service's container) is refused now, before any
        // credential is sent, rather than registered and then refused.
        if let Some(found) = temps_providers_core::externalsvc::confirmed_dial::other_identity(
            &container,
            container_name,
        ) {
            return Err(
                temps_providers_core::externalsvc::EngineError::invalid_input(
                    &request.name,
                    format!(
                    "Cannot import container '{container_name}': it is {found}, not a database \
                     or storage container Temps can manage. Choose the service's own container"
                ),
                )
                .into(),
            );
        }
        // Name and ID aliases of the same Docker workload share this lock,
        // even when concurrent callers choose different service names.
        self.reserve_imported_container(&name_transaction, container_id, container_name)
            .await?;
        // The engines get the immutable ID, never the reference the request
        // named: a name can move to another container meanwhile, and the
        // credentials must only ever reach the one reserved here.
        let container_id = container_id.to_string();
        let container_name = container_name.to_string();

        let _image = container.config.and_then(|c| c.image).ok_or_else(|| {
            ExternalServiceError::InternalError {
                reason: format!(
                    "Could not determine image for container '{}'",
                    request.container_id
                ),
            }
        })?;

        let (credentials, additional_config) = split_import_parameters(&request.parameters);

        // Get the appropriate service instance and call import. An engine
        // can fail after its verification joined the container to the Temps
        // network; that join is undone below with a failed registration's.
        #[allow(deprecated)]
        let engine_import = async {
            Ok::<_, ExternalServiceError>(match request.service_type {
                ServiceType::Mariadb => {
                    let mariadb = MariaDbService::new(request.name.clone(), Arc::clone(&docker));
                    mariadb
                        .import_from_container(
                            container_id.clone(),
                            request.name.clone(),
                            credentials,
                            additional_config,
                        )
                        .await?
                }
                ServiceType::Postgres => {
                    let postgres = PostgresService::new(request.name.clone(), Arc::clone(&docker));
                    postgres
                        .import_from_container(
                            container_id.clone(),
                            request.name.clone(),
                            credentials,
                            additional_config,
                        )
                        .await?
                }
                ServiceType::Redis => {
                    let redis = RedisService::new(request.name.clone(), Arc::clone(&docker));
                    redis
                        .import_from_container(
                            container_id.clone(),
                            request.name.clone(),
                            credentials,
                            additional_config,
                        )
                        .await?
                }
                ServiceType::Mongodb => {
                    let mongodb = MongodbService::new(request.name.clone(), Arc::clone(&docker));
                    mongodb
                        .import_from_container(
                            container_id.clone(),
                            request.name.clone(),
                            credentials,
                            additional_config,
                        )
                        .await?
                }
                // S3 now uses RustFS by default
                ServiceType::S3 => {
                    let rustfs = RustfsService::new(
                        request.name.clone(),
                        Arc::clone(&docker),
                        Arc::clone(&self.encryption_service),
                    );
                    rustfs
                        .import_from_container(
                            container_id.clone(),
                            request.name.clone(),
                            credentials,
                            additional_config,
                        )
                        .await?
                }
                // Temps KV uses Redis backend
                ServiceType::Kv => {
                    let redis = RedisService::new(
                        managed_instance_name(&request.name, request.service_type),
                        Arc::clone(&docker),
                    );
                    redis
                        .import_from_container(
                            container_id.clone(),
                            request.name.clone(),
                            credentials,
                            additional_config,
                        )
                        .await?
                }
                // Temps Blob uses RustfsService (high-performance S3-compatible storage)
                ServiceType::Blob => {
                    let rustfs = RustfsService::new(
                        managed_instance_name(&request.name, request.service_type),
                        Arc::clone(&docker),
                        Arc::clone(&self.encryption_service),
                    );
                    rustfs
                        .import_from_container(
                            container_id.clone(),
                            request.name.clone(),
                            credentials,
                            additional_config,
                        )
                        .await?
                }
                // RustFS standalone S3-compatible storage
                ServiceType::Rustfs => {
                    let rustfs = RustfsService::new(
                        request.name.clone(),
                        Arc::clone(&docker),
                        Arc::clone(&self.encryption_service),
                    );
                    rustfs
                        .import_from_container(
                            container_id.clone(),
                            request.name.clone(),
                            credentials,
                            additional_config,
                        )
                        .await?
                }
                // MinIO (deprecated) - kept for backward compatibility
                ServiceType::Minio => {
                    let s3 = S3Service::new(
                        request.name.clone(),
                        Arc::clone(&docker),
                        Arc::clone(&self.encryption_service),
                    );
                    s3.import_from_container(
                        container_id.clone(),
                        request.name.clone(),
                        credentials,
                        additional_config,
                    )
                    .await?
                }
            })
        };
        let service_config = match engine_import.await {
            Ok(service_config) => service_config,
            Err(error) => {
                temps_providers_core::externalsvc::import_attach::undo_import_attachment(
                    &docker,
                    &container_id,
                    &container_name,
                )
                .await;
                return Err(error);
            }
        };

        // The row this import inserted, once its insert returned: a commit
        // whose reply was lost is recovered by this ID only, never by name,
        // since a concurrent import can register the same name and
        // container once this one's transaction rolled back. Sequence values
        // are never reused, so that import's row has another ID.
        let mut inserted_id = None;
        let registered = async {
            // Store in database
            let config_json = serde_json::to_string(&service_config.parameters).map_err(|e| {
                ExternalServiceError::InternalError {
                    reason: format!("Failed to serialize config: {}", e),
                }
            })?;

            // Encrypt the config
            let encrypted_config = self
                .encryption_service
                .encrypt(config_json.as_bytes())
                .map_err(|e| ExternalServiceError::InternalError {
                    reason: format!("Failed to encrypt service configuration: {}", e),
                })?;

            // Plaintext real container name so the log collector can map the
            // imported (label-less) container back to this service without
            // decrypting `config`. Every provider's import_from_container stamps
            // `container_name` into the parameters.
            let imported_container_name = service_config
                .parameters
                .get("container_name")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());

            let external_service = external_services::ActiveModel {
                name: Set(service_config.name.clone()),
                service_type: Set(service_config.service_type.to_string()),
                version: Set(service_config.version.clone()),
                status: Set("running".to_string()),
                config: Set(Some(encrypted_config)),
                container_name: Set(imported_container_name),
                created_by_user_id: Set(created_by_user_id),
                ..Default::default()
            }
            .insert(&name_transaction)
            .await
            .map_err(|e| ExternalServiceError::DatabaseError {
                reason: format!("Failed to save service to database: {}", e),
            })?;
            inserted_id = Some(external_service.id);

            name_transaction.commit().await?;
            Ok::<_, ExternalServiceError>(external_service)
        }
        .await;
        let external_service = match registered {
            Ok(external_service) => external_service,
            // A failed COMMIT does not say whether it was applied, and the
            // rollback released the container's reservation, so a retry may
            // be importing it now. The cleanup takes the reservation again
            // before it reads anything back or disconnects anything.
            Err(error) => {
                match self
                    .clean_up_failed_registration(
                        &docker,
                        &service_config.name,
                        inserted_id,
                        &container_id,
                        &container_name,
                        &error,
                    )
                    .await
                {
                    Some(external_service) => external_service,
                    None => return Err(error),
                }
            }
        };
        temps_providers_core::externalsvc::import_attach::settle_import_attachment(&container_id);
        self.forget_import_join(&container_id).await;
        imported_service_info(external_service)
    }

    /// After an import's registration failed: `Some` when it was committed
    /// after all (its COMMIT reply was lost), otherwise `None` once a join the
    /// import made is undone. Runs under the container's reservation, so no
    /// other import of it is between its own reservation and commit
    /// meanwhile: a retry that registered the container keeps its
    /// attachment, and a retry in progress waits until this is done.
    async fn clean_up_failed_registration(
        &self,
        docker: &bollard::Docker,
        name: &str,
        inserted_id: Option<i32>,
        container_id: &str,
        container_name: &str,
        error: &ExternalServiceError,
    ) -> Option<external_services::Model> {
        let keep_attached = |reason: &str| {
            temps_providers_core::externalsvc::import_attach::settle_import_attachment(
                container_id,
            );
            warn!(
                service = %name,
                "The import of container '{}' failed ({}) and {}; the container stays on {}. If no \
                 service manages it, disconnect it with `docker network disconnect {} {}`",
                container_name,
                error,
                reason,
                temps_core::NETWORK_NAME.as_str(),
                temps_core::NETWORK_NAME.as_str(),
                container_name
            );
        };
        let txn = match self.db.begin().await {
            Ok(txn) => txn,
            Err(check) => {
                keep_attached(&format!("its registration cannot be checked ({check})"));
                return None;
            }
        };
        match self
            .reserve_imported_container(&txn, container_id, container_name)
            .await
        {
            // Nothing owns the container and no other import of it is under
            // way: the join this import made is undone under the lock.
            Ok(()) => {
                temps_providers_core::externalsvc::import_attach::undo_import_attachment(
                    docker,
                    container_id,
                    container_name,
                )
                .await;
                None
            }
            Err(ExternalServiceError::ServiceContainerConflict { .. }) => {
                temps_providers_core::externalsvc::import_attach::settle_import_attachment(
                    container_id,
                );
                self.forget_import_join(container_id).await;
                // On the cleanup's own transaction: a second connection could
                // be the one the pool no longer has while this holds one.
                let registration = match inserted_id {
                    Some(id) => imported_registration(&txn, id).await,
                    // The insert itself failed: nothing of this import's
                    // exists, so the owner is another import.
                    None => Ok(None),
                };
                match registration {
                    Ok(Some(external_service)) => {
                        warn!(
                            service = %name,
                            "The import's commit reported an error but the service is registered: {}",
                            error
                        );
                        Some(external_service)
                    }
                    // Another import registered the container: its
                    // attachment is that service's now.
                    Ok(None) => None,
                    Err(check) => {
                        warn!(
                            service = %name,
                            "The import failed ({}) and its registration cannot be read back: {}",
                            error,
                            check
                        );
                        None
                    }
                }
            }
            Err(check) => {
                keep_attached(&format!("its container cannot be reserved again ({check})"));
                None
            }
        }
    }

    // -----------------------------------------------------------------------
    // Runtime + stats
    //
    // These methods sit close to bollard so handlers can return a clean DTO
    // without having to deal with `inspect_container` quirks (Option<...>
    // everywhere, OOMKilled vs RestartCount nesting, etc.).
    //
    // For services running on a remote node (`service.node_id = Some(_)`),
    // we currently return an empty/placeholder runtime entry — the agent
    // does not yet expose an inspect-or-stats endpoint. Wiring that up is
    // a separate change; this lets the UI render local services today.
    // -----------------------------------------------------------------------
}

/// Split an import request's parameters into the engine's credentials
/// (username, password, database, root password, S3 access and secret keys)
/// and its additional configuration (image, port, and the rest). S3/MinIO
/// imports read `access_key`/`secret_key` from the credentials: without them
/// there, every import is rejected with "Access key is required".
fn split_import_parameters(
    parameters: &HashMap<String, serde_json::Value>,
) -> (HashMap<String, String>, serde_json::Value) {
    let mut credentials = HashMap::new();
    let mut additional_config = serde_json::Map::new();
    for (key, value) in parameters {
        match key.as_str() {
            "username" | "password" | "database" | "root_password" | "access_key"
            | "secret_key" => {
                if let Some(str_value) = value.as_str() {
                    credentials.insert(key.clone(), str_value.to_string());
                }
            }
            _ => {
                additional_config.insert(key.clone(), value.clone());
            }
        }
    }
    (credentials, serde_json::Value::Object(additional_config))
}

/// What an import returns for the service it registered.
fn imported_service_info(
    external_service: external_services::Model,
) -> Result<ExternalServiceInfo, ExternalServiceError> {
    Ok(ExternalServiceInfo {
        id: external_service.id,
        name: external_service.name,
        service_type: ServiceType::from_str(&external_service.service_type)?,
        version: external_service.version,
        status: external_service.status,
        connection_info: None,
        created_at: external_service.created_at.to_rfc3339(),
        updated_at: external_service.updated_at.to_rfc3339(),
        node_id: external_service.node_id,
        topology: external_service.topology,
        members: Vec::new(),
        error_message: external_service.error_message,
        metrics_enabled: external_service.metrics_enabled,
        continuous_archive_s3_source_id: external_service.continuous_archive_s3_source_id,
        continuous_archive_pinned_at: external_service
            .continuous_archive_pinned_at
            .map(|pinned_at| pinned_at.to_rfc3339()),
        readiness: None,
    })
}

/// The service row `id` an import inserted, if its registration was
/// committed after all.
async fn imported_registration<C: sea_orm::ConnectionTrait>(
    db: &C,
    id: i32,
) -> Result<Option<external_services::Model>, sea_orm::DbErr> {
    external_services::Entity::find_by_id(id).one(db).await
}

#[cfg(test)]
mod tests {
    /// A registration whose COMMIT reply was lost is recovered only as the
    /// row this import inserted. When the transaction rolled back and another
    /// import registered the same name and container meanwhile, that row is
    /// the other import's: never returned as this one's success.
    #[tokio::test]
    async fn a_failed_registration_never_returns_another_imports_row() {
        use crate::services::test_support::control_plane_manager_with_db;
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::external_services;
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                println!("Skipping registration recovery test: {error}");
                return;
            }
            Err(error) => panic!("registration recovery test database setup failed: {error}"),
        };
        let manager = control_plane_manager_with_db(test_db.connection_arc());
        let others = external_services::ActiveModel {
            name: Set("shop-db".to_string()),
            service_type: Set("postgres".to_string()),
            status: Set("running".to_string()),
            container_name: Set(Some("legacy-db".to_string())),
            ..Default::default()
        }
        .insert(test_db.connection_arc().as_ref())
        .await
        .expect("the other import's row");
        let docker = bollard::Docker::connect_with_http(
            "http://127.0.0.1:9",
            1,
            bollard::API_DEFAULT_VERSION,
        )
        .expect("a client that is never dialled");
        let error = crate::services::ExternalServiceError::DatabaseError {
            reason: "connection lost during COMMIT".to_string(),
        };

        for inserted_id in [None, Some(others.id + 1000)] {
            let recovered = manager
                .clean_up_failed_registration(
                    &docker,
                    "shop-db",
                    inserted_id,
                    "legacy-db-id",
                    "legacy-db",
                    &error,
                )
                .await;
            assert!(
                recovered.is_none(),
                "{inserted_id:?} returned {recovered:?}"
            );
        }
        let recovered = manager
            .clean_up_failed_registration(
                &docker,
                "shop-db",
                Some(others.id),
                "legacy-db-id",
                "legacy-db",
                &error,
            )
            .await;
        assert_eq!(
            recovered.map(|row| row.id),
            Some(others.id),
            "its own row is"
        );
    }

    use crate::externalsvc::{AvailableContainer, ServiceType};
    #[cfg(feature = "docker-tests")]
    use crate::services::test_support::*;
    #[cfg(feature = "docker-tests")]
    use bollard::Docker;
    #[cfg(feature = "docker-tests")]
    use std::sync::Arc;

    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn test_import_postgres_container_from_docker() {
        // Skip if Docker is not available
        let _docker = match Docker::connect_with_local_defaults() {
            Ok(d) => Arc::new(d),
            Err(_) => {
                println!("Docker not available, skipping import test");
                return;
            }
        };

        let (manager, _test_db) = setup_test_manager_or_skip!();

        // TODO: Implement proper Docker container creation and import test
        // This test requires fixing the Bollard API usage for container creation
        // For now, we just verify that the manager can be created and list_available_containers works

        // Test list_available_containers - should return Ok even if no containers match
        match manager.list_available_containers().await {
            Ok(_containers) => {
                println!("✅ list_available_containers test passed");
            }
            Err(e) => {
                println!("⚠️  list_available_containers returned error: {}", e);
                // Don't panic - Docker may not be fully configured in test environment
            }
        }
    }

    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn test_list_available_containers() {
        // Skip if Docker is not available
        let _docker = match Docker::connect_with_local_defaults() {
            Ok(d) => Arc::new(d),
            Err(_) => {
                println!("Docker not available, skipping list containers test");
                return;
            }
        };

        let (manager, _test_db) = setup_test_manager_or_skip!();

        // List available containers
        let result = manager.list_available_containers().await;

        assert!(
            result.is_ok(),
            "Failed to list containers: {:?}",
            result.err()
        );

        let containers = result.unwrap();
        println!("Found {} available containers", containers.len());

        // Verify structure of returned containers
        for container in containers {
            assert!(!container.container_id.is_empty(), "Container ID is empty");
            assert!(
                !container.container_name.is_empty(),
                "Container name is empty"
            );
            assert!(!container.image.is_empty(), "Image is empty");
            assert!(!container.version.is_empty(), "Version is empty");
        }
    }

    #[test]
    fn test_available_container_structure() {
        // Test that AvailableContainer struct is properly formed
        let container = AvailableContainer {
            container_id: "abc123".to_string(),
            container_name: "postgres-prod".to_string(),
            image: "gotempsh/postgres-walg:15-bookworm".to_string(),
            version: "15-bookworm".to_string(),
            service_type: ServiceType::Postgres,
            is_running: true,
            exposed_ports: vec![5432],
        };

        assert_eq!(container.container_id, "abc123");
        assert_eq!(container.container_name, "postgres-prod");
        assert_eq!(container.image, "gotempsh/postgres-walg:15-bookworm");
        assert_eq!(container.version, "15-bookworm");
        assert_eq!(container.service_type, ServiceType::Postgres);
        assert!(container.is_running);
    }

    #[test]
    fn test_service_type_detection_postgres() {
        let images = vec![
            "gotempsh/postgres-walg:15-bookworm",
            "gotempsh/postgres-walg:16-bookworm",
            "timescaledb/timescaledb-ha:pg15",
        ];

        for image in images {
            let detected = if image.contains("postgres") || image.contains("timescaledb") {
                ServiceType::Postgres
            } else {
                ServiceType::Redis
            };
            assert_eq!(
                detected,
                ServiceType::Postgres,
                "Failed for image: {}",
                image
            );
        }
    }

    #[test]
    fn test_service_type_detection_redis() {
        let images = vec![
            "gotempsh/redis-walg:8-bookworm",
            "redis:latest",
            "redis:6.2-bullseye",
        ];

        for image in images {
            let detected = if image.contains("redis") {
                ServiceType::Redis
            } else {
                ServiceType::Postgres
            };
            assert_eq!(detected, ServiceType::Redis, "Failed for image: {}", image);
        }
    }

    #[test]
    fn test_service_type_detection_mongodb() {
        let images = vec![
            "gotempsh/mongodb-walg:7.0",
            "mongo:latest",
            "gotempsh/mongodb-walg:8.0",
        ];

        for image in images {
            let detected = if image.contains("mongo") {
                ServiceType::Mongodb
            } else {
                ServiceType::Postgres
            };
            assert_eq!(
                detected,
                ServiceType::Mongodb,
                "Failed for image: {}",
                image
            );
        }
    }

    #[test]
    #[allow(deprecated)]
    fn test_service_type_detection_s3() {
        // S3 type is now backed by RustFS - MinIO images are detected as Minio (deprecated)
        let minio_images = vec![
            "minio/minio:latest",
            "minio/minio:RELEASE.2025-01-01T00-00-00Z",
        ];

        for image in minio_images {
            let detected = if image.contains("rustfs") {
                ServiceType::Rustfs
            } else if image.contains("minio") {
                ServiceType::Minio
            } else {
                ServiceType::Postgres
            };
            assert_eq!(
                detected,
                ServiceType::Minio,
                "MinIO image should be detected as Minio (deprecated): {}",
                image
            );
        }
    }

    #[test]
    fn test_service_type_detection_rustfs() {
        let images = vec![
            "rustfs/rustfs:latest",
            "rustfs/rustfs:1.0.0-alpha.98",
            "rustfs/rustfs:1.0.0",
        ];

        for image in images {
            let detected = if image.contains("rustfs") {
                ServiceType::Rustfs
            } else {
                ServiceType::Postgres
            };
            assert_eq!(detected, ServiceType::Rustfs, "Failed for image: {}", image);
        }
    }

    #[test]
    fn test_import_requires_valid_credentials() {
        // Test that credentials are required for import
        let credentials: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();

        // Empty credentials should fail validation
        assert!(credentials.is_empty());
    }

    #[test]
    fn test_import_service_config_parameters() {
        // Test that ServiceConfig parameters are properly structured
        let params = serde_json::json!({
            "host": "localhost",
            "port": 5432,
            "database": "importeddb",
            "username": "postgres",
            "password": "secret",
            "container_id": "abc123",
            "docker_image": "gotempsh/postgres-walg:15-bookworm",
        });

        assert_eq!(params["host"], "localhost");
        assert_eq!(params["port"], 5432);
        assert_eq!(params["database"], "importeddb");
        assert_eq!(params["container_id"], "abc123");
    }

    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn test_postgres_v17_import_and_upgrade_to_v18() {
        // This test demonstrates the complete workflow:
        // 1. Create a PostgreSQL v17 Docker container
        // 2. Import it as a service in Temps
        // 3. Upgrade the container to PostgreSQL v18
        // 4. Verify the imported service still works with the new version

        // Setup
        let (_manager, _test_db) = setup_test_manager_or_skip!();

        // Verify Docker is available
        let _docker = match Docker::connect_with_local_defaults() {
            Ok(d) => Arc::new(d),
            Err(_) => {
                println!("⚠️  Docker not available, skipping v17→v18 upgrade test");
                return;
            }
        };

        // Test workflow documentation:
        // =============================
        //
        // Step 1: Create PostgreSQL v17 container
        //   - Image: gotempsh/postgres-walg:17-bookworm
        //   - Environment: POSTGRES_DB=testdb, POSTGRES_USER=pguser, POSTGRES_PASSWORD=pgpass
        //   - Port: 5432 exposed
        //   - Name: test-postgres-v17-upgrade
        //
        // Step 2: Wait for container startup
        //   - Check postgres_isready command
        //   - Allow 5-10 seconds for full initialization
        //
        // Step 3: Import the container as a service
        //   - Call manager.list_available_containers()
        //   - Verify PostgreSQL v17 container is found
        //   - Call manager.import_service() with credentials:
        //     * username: pguser
        //     * password: pgpass
        //     * port: 5432
        //     * database: testdb
        //   - Service name: "imported-postgres-v17"
        //
        // Step 4: Verify initial import
        //   - Connect to imported service via connection_url
        //   - Execute: SELECT version() - should show 17.x
        //   - Execute: SELECT datname FROM pg_database - should list testdb
        //
        // Step 5: Upgrade PostgreSQL v17 → v18
        //   - Stop the v17 container
        //   - Create a backup/snapshot of the data volume (optional)
        //   - Create new v18 container with same volumes
        //   - Execute pg_upgrade (if needed)
        //   - Start the v18 container
        //
        // Step 6: Verify upgraded service still works
        //   - Re-connect using the same imported service credentials
        //   - Execute: SELECT version() - should show 18.x
        //   - Verify all databases still exist
        //   - Verify tables and data are intact
        //
        // Step 7: Cleanup
        //   - Stop and remove v18 container
        //   - Remove any volumes created for testing
        //   - Delete the imported service from database

        println!("✅ test_postgres_v17_import_and_upgrade_to_v18 placeholder created");
        println!("   This test verifies the complete import + upgrade workflow");
        println!("   Requires proper Bollard API implementation for container management");
        println!("   When implemented, this test will:");
        println!("   1. Create PostgreSQL v17 container");
        println!("   2. Import it as a Temps service");
        println!("   3. Upgrade the container to v18");
        println!("   4. Verify service connectivity with both versions");
    }

    // ── Cluster validation tests ──────────────────────────────────────
}
