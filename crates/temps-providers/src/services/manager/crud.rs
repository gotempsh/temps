// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Create, read, list, update and delete of managed services.

use super::lifecycle::TlsLockHeld;
use super::remote::expected_remote_container_name;
use crate::externalsvc::{
    legacy_managed_instance_names, ExternalService, ManagedS3BackendKind,
    ManagedS3BackendSelection, ServiceConfig, ServiceType,
};
use crate::parameter_strategies;
use crate::services::*;
use chrono::Utc;
use sea_orm::{
    sea_query::Expr, ActiveModelTrait, ColumnTrait, Condition, EntityTrait, PaginatorTrait,
    QueryFilter, QueryOrder, QuerySelect, Set, TransactionTrait,
};
use temps_entities::{
    backup_schedule_services, backup_schedules, external_service_backups, external_services,
    postgres_major_upgrades, project_services, service_members,
};
use tracing::{debug, error, info, warn};

fn generated_schedule_loses_last_target(
    generated_kind: Option<&str>,
    remaining_targets: u64,
) -> bool {
    generated_kind.is_some() && remaining_targets == 0
}

/// The operator's container behind an imported service, as import stamped it
/// into the stored parameters. Managed services have no such parameter.
pub(super) fn imported_container_name(
    parameters: &std::collections::HashMap<String, serde_json::Value>,
) -> Option<&str> {
    parameters
        .get("container_name")
        .and_then(|name| name.as_str())
        .filter(|name| !name.is_empty())
}

/// Why an image upgrade of `service` is refused for its topology, or `None`
/// for a standalone service. The upgrade replaces the one container named
/// after the service; any other topology has members instead, and the
/// engine would create an empty server beside them (#2555 review).
fn non_standalone_upgrade_refusal(service: &external_services::Model) -> Option<String> {
    (service.topology != "standalone").then(|| {
        format!(
            "service '{}' is a {} service: an image upgrade replaces a single standalone \
             container and would start an empty server beside its members. Nothing was \
             changed; upgrade a cluster's members through the cluster",
            service.name, service.topology
        )
    })
}

/// What an update may do with a saved edit ([`update_preflight`]).
#[derive(Debug, PartialEq, Eq)]
enum UpdatePreflight {
    /// Save it and recreate the container from it.
    Apply,
    /// It changes only the image: apply it as an upgrade.
    Upgrade,
    /// Refuse it, before anything is saved, for this reason.
    Refuse(String),
}

/// Whether an update of `service` that changes its image (`image_changed`)
/// and/or anything else (`other_change`) can be applied by this request.
/// Every saved edit recreates one standalone container, which a cluster is
/// not, so a cluster refuses any. A new image goes through the upgrade, on
/// its own (#2555 review).
fn update_preflight(
    service: &external_services::Model,
    image_changed: bool,
    other_change: bool,
    engine_upgrades: bool,
) -> UpdatePreflight {
    if service.topology != "standalone" && (image_changed || other_change) {
        return UpdatePreflight::Refuse(format!(
            "service '{}' is a {} service: saving an edit here recreates a single standalone \
             container from it, which would start an empty server beside its members. Change a \
             cluster through its own actions (members, upgrade)",
            service.name, service.topology
        ));
    }
    // An engine without an upgrade (MariaDB, Garage) applies a new image by
    // recreating its container from `init`, data kept: routing the edit to
    // an upgrade it refuses answered 400 after the image was pulled (#2555
    // review). That recreate runs on this server's Docker, so a worker's
    // image edit is still refused.
    if image_changed && !engine_upgrades {
        return match service.node_id {
            Some(node_id) => {
                UpdatePreflight::Refuse(worker_image_change_refusal(&service.name, node_id))
            }
            None => UpdatePreflight::Apply,
        };
    }
    match (image_changed, other_change) {
        (true, true) => UpdatePreflight::Refuse(format!(
            "a new image for service '{}' is applied by the upgrade action, which checks that the \
             data carries over and records the image only once the container runs it; change the \
             image on its own (or through the upgrade action), then the other settings",
            service.name
        )),
        (true, false) => UpdatePreflight::Upgrade,
        (false, _) => UpdatePreflight::Apply,
    }
}

/// Whether an upgrade that failed with `error` still saved the new image:
/// it ran, and only stopping the replacement of a stopped service failed.
fn upgrade_was_saved(error: &ExternalServiceError) -> bool {
    matches!(
        error,
        ExternalServiceError::Engine { source, .. }
            if matches!(source.as_ref(), EngineError::UpgradedButNotStopped { .. })
    )
}

/// Why an image change of a service on a worker node is refused: the
/// engines replace containers on this server's Docker only.
fn worker_image_change_refusal(service_name: &str, node_id: i32) -> String {
    format!(
        "Service '{service_name}' runs on worker node {node_id}, and an image change replaces \
         its container on this server's Docker, where it has none. Nothing was changed; take a \
         backup, create a service with the new image on the node and restore into it"
    )
}

/// A creation request resolved before anything is written; see
/// [`ExternalServiceManager::validate_create_request`].
struct CreationPlan {
    strategy: Box<dyn parameter_strategies::ParameterStrategy>,
    /// The validated backend of an S3-compatible service.
    backend_selection: Option<ManagedS3BackendSelection>,
    /// The request's parameters with environment overrides normalized, before
    /// optional values are generated.
    parameters: std::collections::HashMap<String, serde_json::Value>,
}

impl ExternalServiceManager {
    pub async fn get_service_by_name(
        &self,
        name_param: &str,
    ) -> Result<external_services::Model, ExternalServiceError> {
        let service = external_services::Entity::find()
            .filter(external_services::Column::Name.eq(name_param))
            .one(self.db.as_ref())
            .await?;

        service.ok_or(ExternalServiceError::ServiceNotFoundByName {
            name: name_param.to_string(),
        })
    }

    pub async fn get_service_by_slug(
        &self,
        slug_param: &str,
    ) -> Result<external_services::Model, ExternalServiceError> {
        let service = external_services::Entity::find()
            .filter(external_services::Column::Slug.eq(slug_param))
            .one(self.db.as_ref())
            .await?;

        service.ok_or(ExternalServiceError::ServiceNotFoundBySlug {
            slug: slug_param.to_string(),
        })
    }

    pub async fn create_service(
        &self,
        request: CreateExternalServiceRequest,
    ) -> Result<ExternalServiceInfo, ExternalServiceError> {
        self.create_service_with_creator(request, None).await
    }

    pub async fn create_service_for_user(
        &self,
        request: CreateExternalServiceRequest,
        user_id: i32,
    ) -> Result<ExternalServiceInfo, ExternalServiceError> {
        self.create_service_with_creator(request, Some(user_id))
            .await
    }

    async fn create_service_with_creator(
        &self,
        request: CreateExternalServiceRequest,
        created_by_user_id: Option<i32>,
    ) -> Result<ExternalServiceInfo, ExternalServiceError> {
        info!("Creating new external service");

        let mut request = request;
        if request.topology == "cluster" {
            request.members = resolve_cluster_members(&request.name, &request.members)?;
        }

        self.ensure_local_placement_allowed(&request)?;

        // A cluster spanning the control plane and workers needs a
        // control-plane address the workers can reach. Cluster creation runs
        // in the background, so check it here, before any row exists, and
        // answer the request with the remedy instead of a half-built cluster.
        if request.topology == "cluster" {
            validate_cluster_member_count(&request.name, request.members.len())?;
        }
        if request.topology == "cluster"
            && Self::cluster_spans_control_plane_and_workers(&request.members)
        {
            self.control_plane_member_address(&request.name).await?;
        }

        let service_slug = Self::generate_slug(&request.name);

        let CreationPlan {
            strategy,
            backend_selection,
            mut parameters,
        } = Self::plan_creation(&request)?;
        strategy
            .auto_generate_missing(&mut parameters)
            .map_err(|reason| ExternalServiceError::InternalError { reason })?;

        // Store the validated, normalised backend selection rather than the
        // raw request, so every later read sees one canonical shape.
        if let Some(selection) = backend_selection.as_ref() {
            selection.write_into_parameters(&mut parameters);
        }

        // Serialize parameters to JSON and encrypt
        let encrypted_config = self.encrypt_parameters(&parameters)?;

        let topology = request.topology.clone();
        let topology_for_txn = topology.clone();
        // ADR 093: new PostgreSQL services (standalone local, and clusters) offer TLS.
        let default_tls_mode = super::server_tls::default_tls_mode_for_new_service(
            request.service_type,
            &topology,
            request.node_id,
            &parameters,
        );

        // Start transaction
        let service = self
            .db
            .transaction::<_, external_services::Model, ExternalServiceError>(|txn| {
                Box::pin(async move {
                    reserve_service_name(txn, &request.name, None).await?;
                    // Create service record with encrypted config
                    let new_service = external_services::ActiveModel {
                        name: Set(request.name.clone()),
                        slug: Set(Some(service_slug.clone())),
                        service_type: Set(request.service_type.to_string()),
                        version: Set(request.version.clone()),
                        status: Set("pending".to_string()),
                        config: Set(Some(encrypted_config)),
                        node_id: Set(request.node_id),
                        topology: Set(topology_for_txn),
                        // Monitoring is on by default for every new service. For DB
                        // engines (postgres/redis/mongodb) the metrics poller picks up
                        // any service with this flag set — zero extra footprint, no
                        // restart. For OTLP-push engines (rustfs/s3) the create handler
                        // provisions the ingest key right after creation. The entity
                        // default stays `false` so existing rows and out-of-band inserts
                        // are unaffected.
                        metrics_enabled: Set(true),
                        // Explicit setup completes the legacy enrollment decision;
                        // existing instance-wide schedules still apply.
                        default_backup_provisioned: Set(true),
                        created_by_user_id: Set(created_by_user_id),
                        created_at: Set(Utc::now()),
                        updated_at: Set(Utc::now()),
                        ..Default::default()
                    };

                    let service = new_service.insert(txn).await?;
                    super::server_tls::record_initial_tls_mode(txn, service.id, default_tls_mode)
                        .await?;

                    Ok(service)
                })
            })
            .await
            .map_err(ExternalServiceError::from)?;

        // Initialize the service
        if topology == "cluster" {
            // Cluster creation is async — update status to "creating" and spawn background task.
            // The frontend polls GET /external-services/{id} to track progress.
            let mut service_update: external_services::ActiveModel = service.clone().into();
            service_update.status = Set("creating".to_string());
            service_update.update(self.db.as_ref()).await?;

            // `self.clone()`, not `ExternalServiceManager::new(...)`: the clone
            // shares this instance's `reconciler_shutdowns` map, so a role
            // reconciler spawned inside `initialize_cluster` stays reachable by
            // `stop_role_reconciler` on the real, shared manager later. See the
            // struct's doc comment.
            let manager = self.clone();
            let db = self.db.clone();
            let service_id = service.id;
            let members = request.members.clone();

            tokio::spawn(async move {
                let result = manager.initialize_cluster(service_id, &members).await;

                match result {
                    Ok(()) => {
                        info!(
                            "Cluster service {} initialized successfully (background)",
                            service_id
                        );
                        // Status already set to "running" inside initialize_cluster
                    }
                    Err(e) => {
                        error!(
                            "Background cluster creation failed for service {}: {}",
                            service_id, e
                        );

                        // Update service status to "failed" with error message
                        let update_result: Result<_, sea_orm::DbErr> = async {
                            let mut svc: external_services::ActiveModel =
                                external_services::Entity::find_by_id(service_id)
                                    .one(db.as_ref())
                                    .await?
                                    .ok_or(sea_orm::DbErr::RecordNotFound(
                                        "Service not found during rollback".to_string(),
                                    ))?
                                    .into();
                            svc.status = Set("failed".to_string());
                            svc.error_message = Set(Some(e.to_string()));
                            svc.updated_at = Set(Utc::now());
                            svc.update(db.as_ref()).await?;
                            Ok(())
                        }
                        .await;

                        if let Err(db_err) = update_result {
                            error!(
                                "Failed to update service {} status to 'failed': {}",
                                service_id, db_err
                            );
                        }
                    }
                }
            });

            // Return immediately with "creating" status
            self.get_service_info(service.id).await
        } else {
            // Standalone: initialize in a task of its own and wait for it
            // here. The task, not this request, owns the creation: a client
            // that goes away (a closed page, a dropped connection, a client
            // timeout) cancels only the wait, so the service still ends
            // `running`, or rolled back like any other failed initialization
            // -- never `pending` with nobody working on it (#2503).
            let manager = self.clone();
            let service_id = service.id;
            let creation =
                tokio::spawn(async move { manager.finish_standalone_creation(service).await });
            match creation.await {
                Ok(result) => result,
                Err(join_error) => Err(ExternalServiceError::InitializationFailed {
                    id: service_id,
                    reason: format!("the creation task stopped before it finished: {join_error}"),
                }),
            }
        }
    }

    /// Initialize a newly inserted standalone service, rolling it back when
    /// initialization fails. Runs in its own task (see the caller): every
    /// await below, the rollback included, completes even when the request
    /// that started the creation is cancelled.
    async fn finish_standalone_creation(
        &self,
        service: external_services::Model,
    ) -> Result<ExternalServiceInfo, ExternalServiceError> {
        // The flag says whether
        // initialization got past the check that none of the service's
        // container and volume names were in use, so that whatever a
        // failure leaves under those names was created by this call.
        let init_result = match self
            .ensure_new_local_service_resources_unused(&service)
            .await
        {
            Err(error) => Err((error, false)),
            Ok(()) => {
                // Before its first container, which looks the name up.
                self.claim_healthcheck_container(service.id).await;
                self.initialize_service(service.id)
                    .await
                    .map_err(|error| (error, true))
            }
        };

        if let Err((e, created_resources)) = init_result {
            error!(
                "Service initialization failed for service {}: {}. Rolling back database record.",
                service.id, e
            );

            // A start that failed after `init()` leaves the container
            // (and its volumes) behind, and a retry under the same name
            // would meet it. Removed while the row still holds the
            // parameters the engine needs to name them. Local only: a
            // remote service's resources are its worker's.
            let leftover = if created_resources && service.node_id.is_none() {
                self.remove_unstarted_service_resources(&service)
                    .await
                    .err()
            } else {
                None
            };

            if let Err(delete_err) = external_services::Entity::delete_by_id(service.id)
                .exec(self.db.as_ref())
                .await
            {
                error!(
                    "Failed to clean up service {} after initialization failure: {}",
                    service.id, delete_err
                );
            }

            let failure = Self::creation_failure(service.id, e);
            if let Some((container, cleanup_error)) = leftover {
                return Err(ExternalServiceError::InitializationFailed {
                    id: service.id,
                    reason: format!(
                        "{failure}; removing its container '{container}' and volumes failed too ({cleanup_error}), so remove them before creating service '{}' again",
                        service.name
                    ),
                });
            }
            return Err(failure);
        }

        self.get_service_info(service.id).await
    }

    /// Refuse a standalone service that would run on this server when this
    /// server runs no workloads, before any database state is written. A
    /// cluster with only remote members is fine: that path spawns containers
    /// on worker nodes only, and `initialize_cluster` catches any local member
    /// in a cluster created with mixed placement.
    fn ensure_local_placement_allowed(
        &self,
        request: &CreateExternalServiceRequest,
    ) -> Result<(), ExternalServiceError> {
        if request.node_id.is_none()
            && request.topology != "cluster"
            && !self.local_workloads_enabled
        {
            return Err(ExternalServiceError::LocalWorkloadsDisabled {
                name: request.name.clone(),
            });
        }
        Ok(())
    }

    /// Check a creation request the way [`Self::create_service`] does before
    /// it writes anything: the engine is creatable here, the service would
    /// run where workloads are allowed, and its parameters are valid for its
    /// engine. Writes nothing and starts nothing, so a caller creating several
    /// resources at once can refuse a bad request before creating any of
    /// them. Name and container conflicts are still only known at creation.
    pub fn validate_create_request(
        &self,
        request: &CreateExternalServiceRequest,
    ) -> Result<(), ExternalServiceError> {
        self.ensure_local_placement_allowed(request)?;
        Self::plan_creation(request).map(|_| ())
    }

    /// Resolve what a creation request runs and validate its parameters,
    /// without writing anything: the strategy follows the engine that will
    /// run, not the stored service type (an S3 service on Garage is
    /// configured like Garage).
    fn plan_creation(
        request: &CreateExternalServiceRequest,
    ) -> Result<CreationPlan, ExternalServiceError> {
        // Every container and volume is named after the service, so a name
        // Docker will not accept is the caller's mistake to fix, not a 500
        // from the daemon half way through creation (#2455).
        parameter_strategies::validate_service_name(&request.name).map_err(|reason| {
            ExternalServiceError::ParameterValidationFailed {
                service_id: 0,
                reason,
            }
        })?;
        #[allow(deprecated)]
        if request.service_type == ServiceType::Minio {
            return Err(ExternalServiceError::ParameterValidationFailed {
                service_id: 0,
                reason:
                    "MinIO service creation is deprecated; create an S3 or RustFS service instead"
                        .to_string(),
            });
        }

        let backend_selection =
            if matches!(request.service_type, ServiceType::S3 | ServiceType::Blob) {
                let parameter_value = serde_json::to_value(&request.parameters).map_err(|e| {
                    ExternalServiceError::InternalError {
                        reason: format!("Failed to inspect managed S3 backend parameters: {}", e),
                    }
                })?;
                let backend_selection =
                    ManagedS3BackendSelection::from_parameters(&parameter_value).map_err(|e| {
                        ExternalServiceError::ParameterValidationFailed {
                            service_id: 0,
                            reason: e.to_string(),
                        }
                    })?;
                backend_selection
                    .validate_for_service_create()
                    .map_err(|e| ExternalServiceError::ParameterValidationFailed {
                        service_id: 0,
                        reason: e.to_string(),
                    })?;
                Some(backend_selection)
            } else {
                None
            };

        // The strategy key follows the engine that will run, not the stored
        // service type: an S3 service on Garage is configured like Garage.
        #[allow(deprecated)]
        let strategy_key = match backend_selection
            .as_ref()
            .map(|selection| selection.backend)
        {
            Some(ManagedS3BackendKind::Minio) if request.service_type == ServiceType::S3 => {
                ServiceType::Minio.to_string()
            }
            Some(ManagedS3BackendKind::Minio) => {
                return Err(ExternalServiceError::ParameterValidationFailed {
                    service_id: 0,
                    reason: "managed S3 backend 'minio' is only supported for S3 services; use the default 'rustfs' backend for Blob services".to_string(),
                });
            }
            Some(ManagedS3BackendKind::Garage) if request.service_type == ServiceType::Blob => {
                // The built-in Blob service is wired to RustFS by its plugin,
                // which would reinitialize a Garage-backed service as RustFS
                // on every boot.
                return Err(ExternalServiceError::ParameterValidationFailed {
                    service_id: 0,
                    reason: "managed S3 backend 'garage' is only supported for S3 services; the built-in Blob service runs on the default 'rustfs' backend".to_string(),
                });
            }
            Some(ManagedS3BackendKind::Garage) => ManagedS3BackendKind::Garage.as_str().to_string(),
            Some(ManagedS3BackendKind::Rustfs) | None => request.service_type.to_string(),
        };

        // Get the parameter strategy for the selected backend defaults. The
        // stored service type remains the requested S3-compatible type.
        let strategy = parameter_strategies::get_strategy(&strategy_key).ok_or(
            ExternalServiceError::InvalidServiceType {
                id: 0,
                service_type: strategy_key.clone(),
            },
        )?;

        // Validate required parameters
        strategy
            .validate_for_creation(&request.parameters)
            .map_err(|reason| ExternalServiceError::ParameterValidationFailed {
                service_id: 0,
                reason,
            })?;

        let mut parameters = request.parameters.clone();
        Self::normalize_env_overrides_for_creation(
            &strategy_key,
            &request.topology,
            &mut parameters,
        )?;
        Ok(CreationPlan {
            strategy,
            backend_selection,
            parameters,
        })
    }

    /// Remove the container and volumes a new local service's failed start
    /// left behind. Only called once `ensure_new_local_service_resources_unused`
    /// found none of their names in use, so everything under them was
    /// created by the failed call. On failure, returns the container's name
    /// with the error, for the caller's message.
    async fn remove_unstarted_service_resources(
        &self,
        service: &external_services::Model,
    ) -> Result<(), (String, ExternalServiceError)> {
        let service_type = ServiceType::from_str(&service.service_type).map_err(|_| {
            (
                service.name.clone(),
                ExternalServiceError::InvalidServiceType {
                    id: service.id,
                    service_type: service.service_type.clone(),
                },
            )
        })?;
        let parameters = self
            .get_service_parameters(service.id)
            .await
            .map_err(|error| (service.name.clone(), error))?;
        let instance = self
            .create_service_instance_for_parameters(service.name.clone(), service_type, &parameters)
            .map_err(|error| (service.name.clone(), error))?;
        let container = instance.get_docker_container_name();
        instance.remove().await.map_err(|error| {
            (
                container.clone(),
                ExternalServiceError::from_engine(service.id, error, |reason| {
                    ExternalServiceError::DeletionFailed {
                        id: service.id,
                        reason,
                    }
                }),
            )
        })?;
        info!(
            service_id = service.id,
            container = %container,
            "Removed the container and volumes of a service whose start failed"
        );
        Ok(())
    }

    /// The error to return when a new service failed to initialize and its
    /// record was rolled back. A resource conflict keeps its own variant, and
    /// a parameter validation failure stays one, under this service's ID:
    /// the caller has a value to fix, not a failed start to retry.
    fn creation_failure(service_id: i32, error: ExternalServiceError) -> ExternalServiceError {
        match error {
            ExternalServiceError::ServiceResourceConflict { .. } => error,
            ExternalServiceError::ParameterValidationFailed { reason, .. } => {
                ExternalServiceError::ParameterValidationFailed { service_id, reason }
            }
            other => ExternalServiceError::InitializationFailed {
                id: service_id,
                reason: other.to_string(),
            },
        }
    }

    pub async fn get_service_config(
        &self,
        service_id: i32,
    ) -> Result<ServiceConfig, ExternalServiceError> {
        let service = self.get_service(service_id).await?;
        let service_type = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service_id,
                service_type: service.service_type.clone(),
            }
        })?;

        let parameters = self.get_service_parameters(service_id).await?;
        let config = ServiceConfig {
            name: service.name.clone(),
            service_type,
            version: service.version,
            parameters: serde_json::to_value(parameters).map_err(|e| {
                ExternalServiceError::InternalError {
                    reason: format!("Failed to serialize parameters: {}", e),
                }
            })?,
        };

        Ok(config)
    }

    /// Store a metrics ingest key + internal URL into the service's encrypted
    /// config blob and restart the container so the OTLP env vars take effect.
    ///
    /// Both are persisted in the config (`metrics_ingest_key` and
    /// `metrics_ingest_url`) so any future container recreate (upgrade,
    /// restart) automatically picks them up without re-provisioning.
    pub async fn store_and_apply_ingest_key(
        &self,
        service_id: i32,
        ingest_key: String,
        ingest_url: String,
    ) -> Result<(), ExternalServiceError> {
        let service = self.get_service(service_id).await?;
        self.ensure_unambiguous_service_name(&service).await?;
        // Merge the key + URL into the existing encrypted params.
        let mut params = self.get_service_parameters(service_id).await?;
        params.insert(
            "metrics_ingest_key".to_string(),
            serde_json::Value::String(ingest_key),
        );
        params.insert(
            "metrics_ingest_url".to_string(),
            serde_json::Value::String(ingest_url),
        );

        let config_json =
            serde_json::to_string(&params).map_err(|e| ExternalServiceError::InternalError {
                reason: format!("Failed to serialize config: {}", e),
            })?;
        let encrypted = self
            .encryption_service
            .encrypt_string(&config_json)
            .map_err(|e| ExternalServiceError::InternalError {
                reason: format!("Failed to encrypt config: {}", e),
            })?;

        external_services::Entity::update(external_services::ActiveModel {
            id: sea_orm::Set(service_id),
            config: sea_orm::Set(Some(encrypted)),
            ..Default::default()
        })
        .exec(self.db.as_ref())
        .await
        .map_err(|e| ExternalServiceError::InternalError {
            reason: format!("Failed to save ingest key: {}", e),
        })?;

        // Now recreate the container — it will read metrics_ingest_key from config.
        let service = self.get_service(service_id).await?;
        let service_type = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service_id,
                service_type: service.service_type.clone(),
            }
        })?;
        let config = self.get_service_config(service_id).await?;
        let instance = self.create_service_instance_for_parameter_value(
            service.name.clone(),
            service_type,
            &config.parameters,
        )?;
        instance.apply_ingest_key(config).await.map_err(|error| {
            ExternalServiceError::from_engine(service_id, error, |e| {
                ExternalServiceError::InternalError {
                    reason: format!("Failed to restart container with ingest key: {}", e),
                }
            })
        })
    }

    /// Force-recreate a service's container so a CMD-baked config change
    /// (currently: `shared_preload_libraries`) takes effect immediately,
    /// rather than waiting for the next unrelated restart to happen to also
    /// pick it up via drift-reconciliation.
    ///
    /// Unlike `store_and_apply_ingest_key`, this doesn't persist anything new
    /// into the service's config — the desired state is already derivable
    /// from the container's own image — it just drives the engine's
    /// `force_recreate` (see `ExternalService::force_recreate`) with a
    /// properly hydrated config so the recreate step has what it needs.
    ///
    /// Holds the service's TLS lock from reading its TLS mode through the
    /// recreate (ADR 093): a mode change finishing in between would
    /// otherwise be undone by a recreate with the mode read before it.
    pub async fn force_recreate_service_container(
        &self,
        service_id: i32,
    ) -> Result<(), ExternalServiceError> {
        let always = || async { Ok::<(), std::convert::Infallible>(()) };
        match self
            .force_recreate_service_container_if(service_id, always)
            .await
        {
            Ok(result) => result,
            Err(never) => match never {},
        }
    }

    /// [`Self::force_recreate_service_container`] for a caller whose
    /// permission must still hold once the service's lock is taken:
    /// `still_allowed` runs after any other change of the service finished
    /// and before anything is read or recreated. Its error is returned as
    /// is, outside the recreate's own result.
    pub async fn force_recreate_service_container_if<E, Fut>(
        &self,
        service_id: i32,
        still_allowed: impl FnOnce() -> Fut,
    ) -> Result<Result<(), ExternalServiceError>, E>
    where
        Fut: std::future::Future<Output = Result<(), E>>,
    {
        // Before the container's recreate lock, in the order a TLS mode
        // change takes them.
        let tls_lock = self.service_tls_locks.for_service(service_id).await;
        let held = tls_lock.lock().await;
        still_allowed().await?;
        Ok(self
            .force_recreate_service_container_locked(service_id, held)
            .await)
    }

    async fn force_recreate_service_container_locked(
        &self,
        service_id: i32,
        _held: TlsLockHeld<'_>,
    ) -> Result<(), ExternalServiceError> {
        let service = self.get_service(service_id).await?;
        self.ensure_unambiguous_service_name(&service).await?;
        let service_type = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service_id,
                service_type: service.service_type.clone(),
            }
        })?;
        let mut config = self.get_service_config(service_id).await?;
        let instance = self.create_service_instance_for_parameter_value(
            service.name.clone(),
            service_type,
            &config.parameters,
        )?;
        // ADR 093: a recreate keeps (or applies) the service's server TLS.
        let parameters = self.get_service_parameters(service_id).await?;
        let tls_parameters = self.server_tls_parameters(&service, &parameters).await?;
        if let Some(object) = config.parameters.as_object_mut() {
            object.extend(tls_parameters);
        }
        instance.force_recreate(config).await.map_err(|error| {
            ExternalServiceError::from_engine(service_id, error, |e| {
                ExternalServiceError::InternalError {
                    reason: format!("Failed to recreate container: {}", e),
                }
            })
        })?;

        // A recreated container gets a new Docker IP, so the previously
        // published A record now points at nothing. Re-publish it.
        if let Err(e) = self.register_standalone_service_dns(service_id).await {
            warn!(
                service_id,
                error = %e,
                "Failed to refresh internal DNS record after recreating service container"
            );
        }

        Ok(())
    }

    pub async fn list_services(&self) -> Result<Vec<ExternalServiceInfo>, ExternalServiceError> {
        let services = external_services::Entity::find()
            .order_by_desc(external_services::Column::CreatedAt)
            .all(self.db.as_ref())
            .await?;

        let mut result = Vec::new();
        for service in services {
            result.push(self.get_service_info(service.id).await?);
        }

        Ok(result)
    }

    pub async fn list_services_paginated(
        &self,
        page: u64,
        page_size: u64,
    ) -> Result<Vec<ExternalServiceInfo>, ExternalServiceError> {
        let services = external_services::Entity::find()
            .order_by_desc(external_services::Column::CreatedAt)
            .paginate(self.db.as_ref(), page_size)
            .fetch_page(temps_core::config::page_index(page))
            .await?;

        let mut result = Vec::new();
        for service in services {
            result.push(self.get_service_info(service.id).await?);
        }

        Ok(result)
    }

    /// List services linked to at least one project visible to the caller, plus
    /// services the caller has just created but has not linked yet.
    ///
    /// `hidden_project_ids` comes from the registered `ProjectAccessChecker`.
    /// The left join and creator condition apply access filtering before
    /// pagination, so restricted callers cannot enumerate another user's
    /// unlinked service or receive sparse/misleading pages. `DISTINCT` prevents
    /// a service linked to multiple visible projects from appearing twice.
    pub async fn list_project_accessible_services_paginated(
        &self,
        page: u64,
        page_size: u64,
        hidden_project_ids: &[i32],
        creator_user_id: i32,
    ) -> Result<Vec<ExternalServiceInfo>, ExternalServiceError> {
        let linked_to_visible_project = if hidden_project_ids.is_empty() {
            Condition::all().add(project_services::Column::ServiceId.is_not_null())
        } else {
            Condition::all().add(
                project_services::Column::ProjectId.is_not_in(hidden_project_ids.iter().copied()),
            )
        };
        let creator_owned_and_unlinked = Condition::all()
            .add(external_services::Column::CreatedByUserId.eq(creator_user_id))
            .add(project_services::Column::ServiceId.is_null());
        let query = external_services::Entity::find()
            .left_join(project_services::Entity)
            .filter(
                Condition::any()
                    .add(linked_to_visible_project)
                    .add(creator_owned_and_unlinked),
            )
            .distinct()
            .order_by_desc(external_services::Column::CreatedAt);

        let services = query
            .paginate(self.db.as_ref(), page_size)
            .fetch_page(temps_core::config::page_index(page))
            .await
            .map_err(|error| ExternalServiceError::DatabaseError {
                reason: format!("failed to list project-accessible external services: {error}"),
            })?;

        let mut result = Vec::with_capacity(services.len());
        for service in services {
            result.push(self.get_service_info(service.id).await?);
        }

        Ok(result)
    }

    pub async fn get_service_details(
        &self,
        service_id: i32,
    ) -> Result<ExternalServiceDetails, ExternalServiceError> {
        let service_info = self.get_service_info(service_id).await?;
        let mut parameters = self.get_service_parameters(service_id).await?;
        // Hide structured sub-blocks from the flat Configuration card. The
        // `resources` block ({memory_mb, nano_cpus, ...}) is surfaced via
        // its own panel + endpoint; if it stays in this map the React
        // `<dl>` renders the object directly and crashes the page.
        parameters.remove("resources");
        super::service_addresses::hide_observation(&mut parameters);
        let service_type =
            ServiceType::from_str(&service_info.service_type.to_string()).map_err(|_| {
                ExternalServiceError::InvalidServiceType {
                    id: service_id,
                    service_type: service_info.service_type.to_string(),
                }
            })?;

        // Schema only — resolved statically so a service's detail page still
        // renders on a process with no local Docker daemon.
        let parameter_schema = Self::parameter_schema_for(service_type, &parameters)?;
        let sensitive_parameters = Self::mask_sensitive_parameter_values(&mut parameters);

        Ok(ExternalServiceDetails {
            service: service_info,
            parameter_schema,
            current_parameters: Some(parameters),
            sensitive_parameters,
        })
    }

    /// Decrypt a single sensitive service parameter for an explicit reveal request.
    ///
    /// Normal detail responses are always masked. Keeping plaintext access in this
    /// narrowly-scoped service method makes it possible for the HTTP layer to apply
    /// authorization and write an audit event for every reveal.
    pub async fn get_sensitive_parameter_value(
        &self,
        service_id: i32,
        param_name: &str,
    ) -> Result<String, ExternalServiceError> {
        if !Self::is_sensitive_parameter(param_name) {
            return Err(ExternalServiceError::ParameterNotSensitive {
                service_id,
                param_name: param_name.to_string(),
            });
        }

        let parameters = self.get_service_parameters(service_id).await?;
        let value =
            parameters
                .get(param_name)
                .ok_or_else(|| ExternalServiceError::ParameterNotFound {
                    service_id,
                    param_name: param_name.to_string(),
                })?;

        Ok(match value {
            serde_json::Value::String(value) => value.clone(),
            other => other.to_string(),
        })
    }

    /// Change a service's Docker image. Holds the service's lock from reading
    /// its parameters through writing them back, as [`Self::update_service`]
    /// does: the upgrade stores its snapshot of every parameter, so a port
    /// edit applied in between would otherwise be undone.
    pub async fn upgrade_service(
        &self,
        service_id: i32,
        new_docker_image: String,
    ) -> Result<ExternalServiceInfo, ExternalServiceError> {
        let lock = self.service_tls_locks.for_service(service_id).await;
        let held = lock.lock().await;
        self.upgrade_service_holding(service_id, new_docker_image, &held)
            .await
    }

    /// [`Self::upgrade_service`] for a caller whose permission must still
    /// hold once the service's lock is taken: `still_allowed` runs after any
    /// start, recreate or other change of the service has finished and
    /// before anything is read, so a caller whose access was revoked while
    /// waiting (an unlinked project) changes nothing. Its error is returned
    /// as is, outside the upgrade's own result.
    pub async fn upgrade_service_if<E, Fut>(
        &self,
        service_id: i32,
        new_docker_image: String,
        still_allowed: impl FnOnce() -> Fut,
    ) -> Result<Result<ExternalServiceInfo, ExternalServiceError>, E>
    where
        Fut: std::future::Future<Output = Result<(), E>>,
    {
        let lock = self.service_tls_locks.for_service(service_id).await;
        let held = lock.lock().await;
        still_allowed().await?;
        Ok(self
            .upgrade_service_holding(service_id, new_docker_image, &held)
            .await)
    }

    async fn upgrade_service_holding(
        &self,
        service_id: i32,
        new_docker_image: String,
        held: &TlsLockHeld<'_>,
    ) -> Result<ExternalServiceInfo, ExternalServiceError> {
        self.upgrade_service_from(service_id, new_docker_image, None, None, held)
            .await
    }

    /// [`Self::upgrade_service_holding`] whose new configuration starts from
    /// `edited` (an update's merged parameters) instead of the stored ones;
    /// `None` starts from what is stored. `running_image` is the image the
    /// container runs when it is not the stored one (an image saved and
    /// never applied): the upgrade goes from it, not from the stored image
    /// to itself (#2555 review).
    async fn upgrade_service_from(
        &self,
        service_id: i32,
        new_docker_image: String,
        running_image: Option<String>,
        edited: Option<HashMap<String, serde_json::Value>>,
        _held: &TlsLockHeld<'_>,
    ) -> Result<ExternalServiceInfo, ExternalServiceError> {
        info!(
            "Upgrading service {} to Docker image {}",
            service_id, new_docker_image
        );
        self.ensure_no_active_upgrade(service_id).await?;

        let service = self.get_service(service_id).await?;
        // The engines replace the container on this server's Docker. A
        // service on a worker node has none here, and an engine that finds
        // no container creates one: an empty server beside the real one.
        if let Some(node_id) = service.node_id {
            return Err(ExternalServiceError::UpgradeRejected {
                id: service_id,
                reason: worker_image_change_refusal(&service.name, node_id),
            });
        }
        // The engines' upgrade replaces one standalone container. A cluster
        // has none under the service's name, so the engine would create an
        // empty server beside its members (#2555 review).
        if let Some(reason) = non_standalone_upgrade_refusal(&service) {
            return Err(ExternalServiceError::UpgradeRejected {
                id: service_id,
                reason,
            });
        }
        self.ensure_unambiguous_service_name(&service).await?;
        let mut old_parameters = self.get_service_parameters(service_id).await?;
        if let Some(running) = running_image {
            old_parameters.insert(
                "docker_image".to_string(),
                serde_json::Value::String(running),
            );
        }

        // Get old configuration
        let old_config = ServiceConfig {
            name: service.name.clone(),
            service_type: ServiceType::from_str(&service.service_type).map_err(|_| {
                ExternalServiceError::InvalidServiceType {
                    id: service_id,
                    service_type: service.service_type.clone(),
                }
            })?,
            version: service.version.clone(),
            parameters: serde_json::to_value(&old_parameters).map_err(|e| {
                ExternalServiceError::InternalError {
                    reason: format!("Failed to serialize old parameters: {}", e),
                }
            })?,
        };

        // Create new configuration with updated Docker image
        let mut new_parameters = edited.unwrap_or_else(|| old_parameters.clone());
        new_parameters.insert(
            "docker_image".to_string(),
            serde_json::Value::String(new_docker_image.clone()),
        );
        // Checked (an image the engine allows) and pulled before the
        // container is stopped: an image that cannot be used must not leave
        // the service down, whether the upgrade was asked for directly or
        // through an image edit (#2555 review).
        self.ensure_new_image_available(&service, &new_parameters)
            .await?;

        let new_config = ServiceConfig {
            name: service.name.clone(),
            service_type: ServiceType::from_str(&service.service_type).map_err(|_| {
                ExternalServiceError::InvalidServiceType {
                    id: service_id,
                    service_type: service.service_type.clone(),
                }
            })?,
            version: service.version.clone(),
            parameters: serde_json::to_value(&new_parameters).map_err(|e| {
                ExternalServiceError::InternalError {
                    reason: format!("Failed to serialize new parameters: {}", e),
                }
            })?,
        };

        // Create service instance
        let service_type_enum = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service_id,
                service_type: service.service_type.clone(),
            }
        })?;
        let service_instance = self.create_service_instance_for_parameter_value(
            service.name.clone(),
            service_type_enum,
            &new_config.parameters,
        )?;

        // An explicit image change is a lifecycle operation: it may replace
        // the container (an `upgrade` outside this scope only loads the
        // configuration and leaves the container as found). A stopped
        // service's container is replaced as one that was stopped.
        let was_stopped = service.status == "stopped";
        // A same-version rejection becomes the `UpgradeRejected` variant the
        // handler matches on.
        crate::externalsvc::with_service_was_stopped(
            was_stopped,
            service_instance.upgrade(old_config, new_config.clone()),
        )
        .await
        .map_err(|e| match e {
            EngineError::UpgradeRejected(rejected) => ExternalServiceError::UpgradeRejected {
                id: service_id,
                reason: rejected.to_string(),
            },
            other => ExternalServiceError::from_engine(service_id, other, |e| {
                ExternalServiceError::InitializationFailed {
                    id: service_id,
                    reason: format!("Upgrade failed: {}", e),
                }
            }),
        })?;

        self.finish_image_upgrade(
            &service,
            service_instance.as_ref(),
            &new_docker_image,
            &new_parameters,
            was_stopped,
        )
        .await?;

        self.get_service_info(service_id).await
    }

    /// Whether an update of `service` has anything to apply, and whether
    /// it is an image change (`Some(image_changed)`), or `None` when it is
    /// to be answered untouched.
    ///
    /// Nothing differs from what is stored (neither `image_changed` nor
    /// `other_change`): the service is returned as it is, for every kind and
    /// topology, without stopping, recreating or saving anything, unless its
    /// container does not run what is stored. An earlier edit that was saved
    /// but not applied is then applied by sending it again, never answered as
    /// done. A container created from another image than the stored one is
    /// an image change again: it goes to the upgrade, or the recreate of an
    /// engine without one, with their check that the container runs the
    /// image afterwards; a start would reuse the container on its old image
    /// and answer 200 (#2555 review).
    async fn edit_to_apply(
        &self,
        service: &external_services::Model,
        stored_params: &HashMap<String, serde_json::Value>,
        image_changed: bool,
        other_change: bool,
    ) -> Result<Option<(bool, Option<String>)>, ExternalServiceError> {
        if image_changed || other_change {
            return Ok(Some((image_changed, None)));
        }
        Ok(self
            .stored_configuration_unapplied(service, stored_params)
            .await?
            .map(|drift| (drift.image, drift.running_image)))
    }

    /// For an image edit of `service` (stored with `stored`, edited to
    /// `parameters`): whether its engine applies a new image through its
    /// upgrade ([`ExternalService::supports_upgrade`]). Refused, before
    /// anything is written, for an imported service: its container is the
    /// operator's, which Temps never recreates, so a new image would be
    /// saved and reported while the old one keeps running (#2555 review).
    fn image_edit_upgrades(
        &self,
        service: &external_services::Model,
        stored: &HashMap<String, serde_json::Value>,
        parameters: &HashMap<String, serde_json::Value>,
    ) -> Result<bool, ExternalServiceError> {
        if let Some(container) = service
            .container_name
            .as_deref()
            .or_else(|| imported_container_name(stored))
        {
            return Err(ExternalServiceError::ParameterValidationFailed {
                service_id: service.id,
                reason: format!(
                    "'docker_image' of service '{}' cannot be changed: it was imported from \
                     container '{container}', which is the operator's and which Temps never \
                     recreates, so it would keep running its current image. Change the image of \
                     that container itself; nothing was changed",
                    service.name
                ),
            });
        }
        let service_type = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service.id,
                service_type: service.service_type.clone(),
            }
        })?;
        Ok(self
            .service_metadata(service.id, &service.name, service_type, parameters)?
            .supports_upgrade())
    }

    /// Record an image upgrade the engine finished: only once the container
    /// runs the image (as the engine spells it) and, for a service that was
    /// running, is running. A service that was stopped stays stopped (a
    /// replacement the engine started is stopped again) and keeps its status.
    /// The replacement is then attached to the overlay and published under
    /// `<service>.temps.local` again, as every other recreate does (#2555
    /// review).
    pub(super) async fn finish_image_upgrade(
        &self,
        service: &external_services::Model,
        service_instance: &dyn ExternalService,
        new_docker_image: &str,
        new_parameters: &HashMap<String, serde_json::Value>,
        was_stopped: bool,
    ) -> Result<(), ExternalServiceError> {
        let service_id = service.id;
        // Never saved or reported as done unless the container runs it (as
        // the engine spells the image it creates containers from), and, for
        // a service that was running, is running.
        let container_name = service_instance.get_docker_container_name();
        // Kept, not returned yet: a stopped service is stopped again below
        // whether or not the image could be verified, so a failed inspection
        // never leaves a replacement serving behind a `stopped` record
        // (#2555 review).
        let verified = self
            .ensure_container_runs_image(
                service.id,
                &service.name,
                &container_name,
                &service_instance.effective_image(new_docker_image),
                !was_stopped,
            )
            .await;
        // A stopped service stays stopped: a replacement the engine started
        // is stopped again, and its status is not touched. Unless it really
        // stopped: one that is still running (or cannot be shown not to be)
        // is recorded as the running service it is, so it is never serving
        // while reported stopped (#2555 review).
        let mut not_stopped = false;
        let was_stopped = if was_stopped {
            if let Err(error) = service_instance.stop().await {
                warn!(
                    service_id,
                    container = %container_name,
                    error = %error,
                    "Could not stop the upgraded container of a stopped service"
                );
            }
            let still_running = self.container_may_be_running(&container_name).await;
            if still_running {
                warn!(
                    service_id,
                    container = %container_name,
                    "The upgraded container of a stopped service is still running; \
                     recording the service as running"
                );
                not_stopped = true;
            }
            !still_running
        } else {
            false
        };
        if let Err(error) = verified {
            // Nothing is saved: the image is not confirmed. A replacement of
            // a stopped service that may still be running is recorded as
            // failed, so it is not reported stopped while it serves.
            if not_stopped {
                self.record_state(
                    service_id,
                    "failed",
                    &format!(
                        "its upgrade to image '{new_docker_image}' could not be verified \
                         ({error}), and its container '{container_name}' could not be shown \
                         stopped, so it may be serving; it is recorded failed until it is \
                         stopped or started"
                    ),
                )
                .await;
            }
            return Err(error);
        }

        // Update the service configuration in the database with the new Docker image
        let encrypted_config = self.encrypt_parameters(new_parameters)?;

        // Update service config in database: `running`, or `starting` until
        // the readiness gate confirms the new image can serve a real request.
        // The gate reads the stored ports and credentials, which an image
        // upgrade does not change. A stopped service keeps its status.
        let gate = if was_stopped {
            None
        } else {
            self.readiness_gate_for(service).await?
        };
        let mut service_update: external_services::ActiveModel = service.clone().into();
        service_update.config = Set(Some(encrypted_config));
        let readiness = if was_stopped {
            None
        } else {
            Self::apply_started_status(service, &mut service_update, gate.as_deref())
        };
        service_update.updated_at = Set(Utc::now());
        self.persist_service_config(service_id, service_update)
            .await?;
        if let (Some(gate), Some(attempt)) = (gate, readiness) {
            self.spawn_readiness_watch(service_id, gate, attempt, true);
        }

        // The replacement has a new address: attach it to the overlay and
        // publish `<service>.temps.local` again, as every other recreate
        // does. Best-effort, like them.
        if let Err(e) = self.register_standalone_service_dns(service_id).await {
            warn!(
                service_id,
                error = %e,
                "Failed to refresh internal DNS record after upgrading service container"
            );
        }

        // Saved and recorded as it is, but not what was asked for: a stopped
        // service that is now serving. Reported as a failure, never as a
        // success, so it is audited and shown as such (#2555 review).
        if not_stopped {
            return Err(ExternalServiceError::Engine {
                service_id: Some(service_id),
                source: Box::new(EngineError::UpgradedButNotStopped {
                    service: service.name.clone(),
                    container: container_name,
                }),
            });
        }

        Ok(())
    }

    /// Whether container `container_name` may be running now: `false` only
    /// when Docker shows it stopped or gone. A failed inspection proves
    /// nothing, so it counts as running.
    pub(super) async fn container_may_be_running(&self, container_name: &str) -> bool {
        let Ok(docker) = self.require_docker() else {
            return true;
        };
        match docker
            .inspect_container(
                container_name,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
        {
            Ok(info) => info
                .state
                .as_ref()
                .and_then(|state| state.running)
                .unwrap_or(true),
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => false,
            Err(_) => true,
        }
    }

    /// Refuse to record an image change of service `service_id` that its
    /// container `container_name` does not run: an engine's `upgrade` that
    /// returned without replacing the container (one that found nothing to
    /// do, or was told not to) must not be saved and audited as applied,
    /// which would also make a retry answer "already selected".
    pub(super) async fn ensure_container_runs_image(
        &self,
        service_id: i32,
        service_name: &str,
        container_name: &str,
        image: &str,
        must_be_running: bool,
    ) -> Result<(), ExternalServiceError> {
        let docker = self.require_docker()?;
        let inspected = docker
            .inspect_container(
                container_name,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
            .ok();
        let created = inspected
            .as_ref()
            .and_then(|info| info.config.as_ref())
            .and_then(|config| config.image.clone());
        let running = inspected
            .as_ref()
            .and_then(|info| info.state.as_ref())
            .and_then(|state| state.running)
            .unwrap_or(false);
        let found = match created {
            Some(created) if created == image => {
                if running || !must_be_running {
                    return Ok(());
                }
                format!("'{created}' but is not running")
            }
            Some(created) => format!("'{created}'"),
            None => "nothing that could be inspected".to_string(),
        };
        Err(ExternalServiceError::InitializationFailed {
            id: service_id,
            reason: format!(
                "the image change of service '{service_name}' to '{image}' finished, but its \
                 container '{container_name}' runs {found}; the new image was not saved"
            ),
        })
    }

    /// Update a service's parameters, name or image and apply them.
    ///
    /// One update at a time per service, from reading its parameters
    /// through applying them, and never while a start, recreate, upgrade or
    /// TLS change holds the service. Otherwise a second update saved while
    /// the first one's container is still being replaced is overwritten when
    /// the first stores what its `init` inferred (its own port), and the
    /// second then applies the first one's configuration and succeeds.
    pub async fn update_service(
        &self,
        service_id: i32,
        request: UpdateExternalServiceRequest,
    ) -> Result<ExternalServiceInfo, ExternalServiceError> {
        let lock = self.service_tls_locks.for_service(service_id).await;
        let held = lock.lock().await;
        self.update_service_holding(service_id, request, &held)
            .await
            .map_err(|failure| failure.error)
    }

    /// [`Self::update_service`] for a caller whose permission must still
    /// hold once the service's lock is taken: `still_allowed` runs after any
    /// start, recreate or other change of the service has finished and
    /// before anything is read, so a caller whose access was revoked while
    /// waiting (an unlinked project) changes nothing. Its error is returned
    /// as is, outside the update's own result. A failed update says whether
    /// its configuration was saved before it failed
    /// ([`ServiceUpdateFailure::committed`]), so the caller audits every
    /// update that changed what is stored.
    pub async fn update_service_if<E, Fut>(
        &self,
        service_id: i32,
        request: UpdateExternalServiceRequest,
        still_allowed: impl FnOnce() -> Fut,
    ) -> Result<Result<ExternalServiceInfo, ServiceUpdateFailure>, E>
    where
        Fut: std::future::Future<Output = Result<(), E>>,
    {
        let lock = self.service_tls_locks.for_service(service_id).await;
        let held = lock.lock().await;
        still_allowed().await?;
        Ok(self
            .update_service_holding(service_id, request, &held)
            .await)
    }

    async fn update_service_holding(
        &self,
        service_id: i32,
        request: UpdateExternalServiceRequest,
        held: &TlsLockHeld<'_>,
    ) -> Result<ExternalServiceInfo, ServiceUpdateFailure> {
        // Refused before anything is saved: applying the change waits for no
        // upgrade, so checking only then would store a port or image the
        // running upgrade then overwrites, and report the edit as not applied.
        self.ensure_no_active_upgrade(service_id).await?;
        let service = self.get_service(service_id).await?;
        self.ensure_unambiguous_service_name(&service).await?;

        // The stored parameters name the engine an S3/Blob service runs, so
        // they are read first: the update rules follow the engine, exactly
        // as they do at creation.
        let mut existing_params = self.get_service_parameters(service_id).await?;
        // The engine never changes on update (`backend` is read-only), so the
        // pre-merge snapshot identifies the pre-rename container.
        let stored_params = existing_params.clone();
        let strategy_key = Self::update_strategy_key(&service.service_type, &existing_params);
        let strategy = parameter_strategies::get_strategy(&strategy_key).ok_or(
            ExternalServiceError::InvalidServiceType {
                id: service_id,
                service_type: strategy_key.clone(),
            },
        )?;

        // Prepare update parameters (merge docker_image if provided)
        let mut update_params = request.parameters.clone();
        // Detail responses use "***" for sensitive parameters. Treat that
        // sentinel as "leave unchanged" so opening and saving an edit form
        // cannot replace a real credential with the mask.
        update_params.retain(|name, value| {
            !(Self::is_sensitive_parameter(name)
                && value.as_str().is_some_and(|value| value == "***"))
        });
        // Environment overrides follow their own per-type policy and merge
        // semantics (see `env_overrides::merge_update`; `***` on a secret
        // keeps it), so they are taken out before the read-only and
        // updateable-keys checks below.
        let env_update = update_params.remove(crate::env_overrides::ENV_OVERRIDES_PARAMETER);
        // A client doing read-modify-write sends back every parameter it
        // read, read-only ones included. Sending a read-only value unchanged
        // is not an attempt to change it, so it is dropped here instead of
        // failing the whole update below.
        // Ports are stored as strings, the way creation stores them, and the
        // engines' configurations read them as strings: a number sent here
        // used to be stored as is and break every later read of the service.
        stringify_numeric_ports(&mut update_params);
        // The address's observation order is never the client's to set; an
        // older detail response may still carry a stale copy.
        super::service_addresses::hide_observation(&mut update_params);
        drop_unchanged_fixed_parameters(
            &mut update_params,
            &existing_params,
            &strategy.updateable_keys(),
        );
        if let Some(docker_image) = &request.docker_image {
            info!(
                "Updating service {} with new Docker image: {}",
                service_id, docker_image
            );
            update_params.insert(
                "docker_image".to_string(),
                serde_json::Value::String(docker_image.clone()),
            );
        }

        // A new image is a non-empty string for every engine, checked on
        // the request itself: an engine's merge may drop a `null`, which
        // would then save the service without the image it asked for.
        if let Some(image) = update_params
            .get("docker_image")
            .filter(|image| stored_params.get("docker_image") != Some(*image))
        {
            super::persistence::docker_image_value(service_id, image)?;
        }

        // Validate that only updateable parameters are being changed
        strategy
            .validate_for_update(&update_params)
            .map_err(|reason| ExternalServiceError::ParameterValidationFailed {
                service_id,
                reason,
            })?;

        // What the caller asked to change: the submitted values that differ
        // from what is stored. The edit is classified from these, never from
        // the merged parameters, where an engine's own invalidation (MinIO
        // drops the stored `server` kind with a new image) would read as a
        // second edit (#2555 review).
        let submitted_changes = submitted_changes(&update_params, &stored_params);

        // Merge the updates into the parameters read above
        let previous_replica_set = existing_params.get("replica_set").cloned();
        strategy
            .merge_updates(&mut existing_params, update_params)
            .map_err(|reason| ExternalServiceError::ParameterValidationFailed {
                service_id,
                reason,
            })?;
        if let Some(env_update) = env_update {
            Self::apply_env_overrides_update(
                service_id,
                &strategy_key,
                &service.topology,
                service.node_id,
                &mut existing_params,
                &env_update,
            )?;
        }
        // Decided before anything is saved: whether this request may apply
        // the edit at all, for this topology and kind (#2555 review).
        let renamed = request
            .name
            .as_deref()
            .is_some_and(|new_name| new_name != service.name);
        let env_changed = existing_params.get(crate::env_overrides::ENV_OVERRIDES_PARAMETER)
            != stored_params.get(crate::env_overrides::ENV_OVERRIDES_PARAMETER);
        let image_changed = submitted_changes.contains("docker_image");
        let other_change =
            renamed || env_changed || submitted_changes.iter().any(|key| key != "docker_image");
        // A request that changes nothing stored is answered untouched,
        // unless its container does not run what is stored
        // ([`Self::edit_to_apply`]).
        let Some((image_changed, running_image)) = self
            .edit_to_apply(&service, &stored_params, image_changed, other_change)
            .await?
        else {
            return Ok(self.get_service_info(service_id).await?);
        };
        let engine_upgrades = !image_changed
            || self.image_edit_upgrades(&service, &stored_params, &existing_params)?;
        match update_preflight(&service, image_changed, other_change, engine_upgrades) {
            UpdatePreflight::Refuse(reason) => {
                return Err(ExternalServiceError::UpdateRefused {
                    id: service_id,
                    reason,
                }
                .into());
            }
            // A new image goes through the guarded upgrade, never through
            // the stop/init/start below: that path recreated a worker's
            // container on this server and restarted a MongoDB on its old
            // image while answering 200. The upgrade refuses a worker and a
            // cluster, checks the data carries over, and records the image
            // only once the container runs it.
            // The upgrade starts from the merged parameters, so what the
            // engine's merge invalidated with the new image (MinIO's stored
            // `server` kind) is not brought back from the stored ones.
            UpdatePreflight::Upgrade => {
                let image = existing_params
                    .get("docker_image")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                return self
                    .upgrade_service_from(
                        service_id,
                        image,
                        running_image,
                        Some(existing_params),
                        held,
                    )
                    .await
                    .map_err(|error| {
                        if upgrade_was_saved(&error) {
                            ServiceUpdateFailure::after_commit(error)
                        } else {
                            error.into()
                        }
                    });
            }
            UpdatePreflight::Apply => {}
        }
        self.refuse_edits_that_cannot_apply(
            &service,
            &stored_params,
            &existing_params,
            previous_replica_set.as_ref(),
        )
        .await?;

        // Serialize and encrypt the merged parameters
        let encrypted_config = self.encrypt_parameters(&existing_params)?;

        // Fail fast on a taken name, before anything is stopped. This is a
        // short transaction that is rolled back before any Docker work: the
        // name lock is never held across a container call. The save below
        // reserves the name again, atomically with the write.
        if let Some(new_name) = request.name.as_deref() {
            // A rename renames every container and volume too, so the new
            // name has to be one Docker accepts (#2455). Resending the
            // current name is not a rename: a service stored under a name
            // that predates the rule stays editable.
            if new_name != service.name {
                parameter_strategies::validate_service_name(new_name).map_err(|reason| {
                    ExternalServiceError::ParameterValidationFailed { service_id, reason }
                })?;
            }
            self.ensure_service_name_available(service_id, new_name)
                .await?;
        }

        // Update service config (and optionally name/slug) in database.
        // `name` was previously accepted by the request but silently dropped;
        // applying it here keeps the API contract honest.
        let mut service_update: external_services::ActiveModel = service.clone().into();
        service_update.config = Set(Some(encrypted_config));
        // Set when the rename moves the service off a running container that
        // is identified by its pre-rename name.
        let mut pre_rename_instance: Option<Box<dyn ExternalService>> = None;
        if let Some(new_name) = request.name {
            if new_name != service.name {
                // Reserving a database name does not grant ownership of an
                // existing Docker resource. Refuse a rename destination before
                // stopping the original service or persisting its new identity.
                // Every resource is named after the service, and Docker cannot
                // rename a volume: a rename would start the service on a new,
                // empty volume and leave its data behind under the old name.
                self.ensure_rename_keeps_data(&service, &new_name).await?;
                let mut renamed_service = service.clone();
                renamed_service.name = new_name.clone();
                self.ensure_new_local_service_resources_unused(&renamed_service)
                    .await?;
                // The running container is identified by the service's
                // current (pre-rename) name (see create_service_instance).
                // initialize_service() below rebuilds its stop-then-recreate
                // instance from whatever name is in the DB at that point --
                // once the rename is saved, it looks for a container under
                // the *new* name, finds nothing, and the still-running old
                // container is left holding the host port, so the new
                // container's start fails with "port is already allocated".
                // Build the instance for the pre-rename identity now (so a
                // failure to build it stops nothing), and stop it after the
                // rename is saved and before initialize_service().
                let service_type_enum =
                    ServiceType::from_str(&service.service_type).map_err(|_| {
                        ExternalServiceError::InvalidServiceType {
                            id: service_id,
                            service_type: service.service_type.clone(),
                        }
                    })?;
                // The stored parameters pick the engine, so a Garage service
                // stops `garage-<old>` rather than a `rustfs-<old>` that
                // does not exist.
                pre_rename_instance = Some(self.create_service_instance_for_parameters(
                    service.name.clone(),
                    service_type_enum,
                    &stored_params,
                )?);
            }
            let new_slug = Self::generate_slug(&new_name);
            service_update.name = Set(new_name);
            service_update.slug = Set(Some(new_slug));
        }
        service_update.updated_at = Set(Utc::now());
        // The container the apply replaces, read before anything is saved:
        // when it cannot be read, a failure could not be rolled back, so the
        // update is refused with nothing saved or stopped (#2555 review).
        let mut target = service.clone();
        if let sea_orm::ActiveValue::Set(name) = &service_update.name {
            target.name = name.clone();
        }
        let snapshot = self
            .snapshot_before_apply(&target, &existing_params)
            .await?;
        snapshot.ensure_known(service_id, &service.name)?;
        // The save reserves the name and writes the row in one short
        // transaction, so a name taken since the check above is refused
        // before the original container is stopped.
        self.persist_service_config(service_id, service_update)
            .await?;
        // Saved: from here a failure leaves the new configuration stored,
        // except an edited host port that was not applied, which is set back.
        match self
            .apply_saved_update(
                service_id,
                pre_rename_instance,
                &stored_params,
                snapshot,
                held,
            )
            .await
        {
            Ok(info) => Ok(info),
            Err(failure) => Err(self
                .settle_failed_update(&service, &stored_params, failure)
                .await),
        }
    }

    /// Refuse, before anything is saved or stopped, an edit of `service` from
    /// `stored_params` to `existing_params` that its container cannot take:
    /// a port edit on a worker, a port an imported container does not
    /// publish, or a recreate (a port, enabling a replica set) that would
    /// not carry its data over.
    async fn refuse_edits_that_cannot_apply(
        &self,
        service: &external_services::Model,
        stored_params: &HashMap<String, serde_json::Value>,
        existing_params: &HashMap<String, serde_json::Value>,
        previous_replica_set: Option<&serde_json::Value>,
    ) -> Result<(), ExternalServiceError> {
        // A worker service is applied by stopping its container and asking
        // its agent to create it again under the same name, which keeps the
        // stopped container and its port: a port edit can never be applied
        // there. Refused before anything is saved or stopped, until workers
        // have a replacement flow (#2555 review).
        if let (Some(node_id), Some(port)) = (
            service.node_id,
            parameter_strategies::changed_port_parameter(stored_params, existing_params),
        ) {
            return Err(ExternalServiceError::UpdateRefused {
                id: service.id,
                reason: format!(
                    "service '{}' runs on worker node {node_id}, where changing its '{port}' is \
                     not supported yet: its container would be kept on the previous port. \
                     Nothing was changed",
                    service.name
                ),
            });
        }
        // An imported service's container is the operator's: its port is
        // the one that container publishes, never one Temps would have to
        // recreate it on (#2555 review).
        if let Some(port) =
            parameter_strategies::changed_port_parameter(stored_params, existing_params)
        {
            self.ensure_imported_port_is_live(service, existing_params, port)
                .await?;
        }
        if let Some(port) =
            parameter_strategies::changed_port_parameter(stored_params, existing_params)
        {
            // So does an edited host port (#2454). Refused here, before it is
            // saved, so an edit the container cannot take is reported as
            // refused instead of stored and never applied.
            self.ensure_recreate_keeps_data(
                service,
                existing_params,
                &format!("changing its '{port}'"),
            )
            .await?;
        }
        // A new image applied by recreating the container (an engine
        // without an upgrade): checked against the engine's image policy and
        // pulled before anything is saved or stopped, so an image that
        // cannot be used never leaves the service down or stored with an
        // image it does not run (#2555 review).
        if existing_params.get("docker_image") != stored_params.get("docker_image") {
            self.ensure_new_image_available(service, existing_params)
                .await?;
            // Recreated on the derived volume: refused while its data is
            // elsewhere, as for a host port (#2555 review).
            self.ensure_recreate_keeps_data(service, existing_params, "changing its image")
                .await?;
        }
        // Enabling a MongoDB replica set also means a new container (the
        // flag is on its command line): refuse before saving when the data
        // would not come along, rather than report a setting that can't apply.
        let replica_set_enabled = existing_params
            .get("replica_set")
            .and_then(|v| v.as_str())
            .is_some_and(|v| !v.is_empty());
        if replica_set_enabled && existing_params.get("replica_set") != previous_replica_set {
            self.ensure_recreate_keeps_data(service, existing_params, "enabling its replica set")
                .await?;
        }
        Ok(())
    }

    /// Refuse an edit of host port parameter `parameter` of `service` to a
    /// value its container does not publish, when the service is imported:
    /// its container (the recorded `container_name`) is the operator's, so
    /// Temps never recreates it on another port, and a port it does not
    /// publish is one something else may answer on. The port can only be
    /// set to the one that container publishes now. A service Temps created
    /// is not checked here (#2555 review).
    async fn ensure_imported_port_is_live(
        &self,
        service: &external_services::Model,
        parameters: &HashMap<String, serde_json::Value>,
        parameter: &str,
    ) -> Result<(), ExternalServiceError> {
        let Some(container) = parameters
            .get("container_name")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty() && service.node_id.is_none())
        else {
            return Ok(());
        };
        let refused = |reason: String| ExternalServiceError::UpdateRefused {
            id: service.id,
            reason,
        };
        let requested = parameters
            .get(parameter)
            .and_then(|value| match value {
                serde_json::Value::String(port) => port.trim().parse::<u16>().ok(),
                serde_json::Value::Number(port) => {
                    port.as_u64().and_then(|port| u16::try_from(port).ok())
                }
                _ => None,
            })
            .ok_or_else(|| {
                refused(format!(
                    "'{parameter}' of imported service '{}' is not a port number",
                    service.name
                ))
            })?;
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
        let Some((container_port, _)) = instance
            .credentialed_ports()
            .into_iter()
            .find(|(_, stored_as)| *stored_as == parameter)
        else {
            return Err(refused(format!(
                "'{parameter}' is not a port imported service '{}' publishes",
                service.name
            )));
        };
        let docker = self.require_docker()?;
        let info = docker
            .inspect_container(
                container,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
            .map_err(|error| {
                refused(format!(
                    "its container '{container}' could not be inspected to confirm the port it \
                     publishes: {error}"
                ))
            })?;
        let published = crate::externalsvc::published_host_ports(&info, &container_port);
        if published.contains(&requested) {
            return Ok(());
        }
        let live = if published.is_empty() {
            "publishes nothing for it".to_string()
        } else {
            format!(
                "publishes it on host port {}",
                published
                    .iter()
                    .map(u16::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        Err(refused(format!(
            "service '{}' is imported, and its container '{container}' is the operator's: Temps \
             does not recreate it on another port. For {container_port}/tcp it {live}; '{parameter}' \
             can only be set to the port it publishes",
            service.name
        )))
    }

    /// After an update failed with `error`: when it is an edited host port
    /// that was not applied (the container was kept, or left, on its previous
    /// port; a worker reports it so), store the previous ports
    /// (`stored_params`, as read before the update) again, still under the
    /// service's lock, and report [`EngineError::PortChangeRolledBack`]
    /// naming them. Otherwise the service would stay stored with a port its
    /// container is not bound to, and everything that connects with its
    /// credentials, or hands them to a deployment, would go to whatever
    /// listens there (#2555 review). Any other change of the update stays
    /// saved. A later update can try the port again. A local service's
    /// failure was already rolled back by
    /// [`Self::initialize_service_reverting`], whatever it was.
    pub(super) async fn set_unapplied_ports_back(
        &self,
        service_id: i32,
        stored_params: &HashMap<String, serde_json::Value>,
        mut error: ExternalServiceError,
    ) -> ExternalServiceError {
        let ExternalServiceError::Engine { source, .. } = &mut error else {
            return error;
        };
        let EngineError::HostPortNotApplied {
            service,
            container,
            ports,
            reason,
        } = source.as_mut()
        else {
            return error;
        };
        match self
            .put_previous_ports_back(service_id, stored_params)
            .await
        {
            super::apply_rollback::PortsPutBack::Restored(restored) => {
                ExternalServiceError::Engine {
                    service_id: Some(service_id),
                    source: Box::new(EngineError::PortChangeRolledBack {
                        service: std::mem::take(service),
                        container: std::mem::take(container),
                        restored,
                        restored_image: None,
                        reason: format!("the edited port was not applied ({ports}): {reason}"),
                    }),
                }
            }
            super::apply_rollback::PortsPutBack::NotEdited => error,
            super::apply_rollback::PortsPutBack::Failed => {
                reason.push_str("; ");
                reason.push_str(crate::externalsvc::NOT_APPLIED_PORT_NOT_SET_BACK);
                error
            }
        }
    }

    pub(super) async fn store_ports_again(
        &self,
        service_id: i32,
        stored_params: &HashMap<String, serde_json::Value>,
    ) -> Result<(), ExternalServiceError> {
        let current = self.get_service_parameters(service_id).await?;
        let Some(restored) = parameter_strategies::ports_set_back(stored_params, &current) else {
            return Ok(());
        };
        let service = self.get_service(service_id).await?;
        let mut active: external_services::ActiveModel = service.into();
        active.config = Set(Some(self.encrypt_parameters(&restored)?));
        active.updated_at = Set(Utc::now());
        self.persist_service_config(service_id, active).await?;
        info!(
            service_id,
            "Stored the previous host port again: the edited one was not applied"
        );
        Ok(())
    }

    /// Apply an update [`Self::update_service_holding`] has saved: stop the
    /// container under its pre-rename name (`pre_rename_instance`, for a
    /// rename) and recreate the service from what is now stored.
    async fn apply_saved_update(
        &self,
        service_id: i32,
        pre_rename_instance: Option<Box<dyn ExternalService>>,
        stored_params: &HashMap<String, serde_json::Value>,
        snapshot: super::apply_rollback::OriginalSnapshot,
        held: &TlsLockHeld<'_>,
    ) -> Result<ExternalServiceInfo, super::apply_rollback::SavedUpdateFailure> {
        use super::apply_rollback::SavedUpdateFailure;
        // Anything that fails before a container is stopped applied
        // nothing: the caller puts the previous record back (#2555 review).
        let before_stop = SavedUpdateFailure::BeforeStop;
        // The apply stops and recreates one standalone container. A cluster
        // has members instead, and must never reach it: the preflight
        // refuses its edits, and this holds whatever calls it (#2555
        // review).
        let service = self.get_service(service_id).await.map_err(before_stop)?;
        if service.topology != "standalone" {
            return Err(before_stop(ExternalServiceError::UpdateRefused {
                id: service_id,
                reason: format!(
                    "service '{}' is a {} service: applying an edit recreates a single standalone \
                     container, which would start an empty server beside its members",
                    service.name, service.topology
                ),
            }));
        }
        let renamed = pre_rename_instance.is_some();

        // Before the container is created under the new name, which is
        // where the engines look its healthcheck overrides up; and before
        // anything is stopped, so a failure here applied nothing.
        if renamed {
            self.republish_healthcheck_overrides(service_id)
                .await
                .map_err(before_stop)?;
        }

        if let Some(old_instance) = pre_rename_instance {
            if let Err(e) = old_instance.stop().await {
                info!(
                    "Could not stop pre-rename container for service {} (may not exist): {}",
                    service_id, e
                );
            }
        }

        // Reinitialize the service (this will stop, remove, and recreate the container with new image)
        // A failure after the container is stopped puts the previous host
        // ports and the service's state back (#2555 review).
        let mut reached_stop = renamed;
        self.initialize_service_reverting(
            service_id,
            held,
            Some(stored_params),
            Some(snapshot),
            &mut reached_stop,
        )
        .await
        .map_err(|error| SavedUpdateFailure::after(reached_stop, error))?;

        self.get_service_info(service_id)
            .await
            .map_err(SavedUpdateFailure::AfterStop)
    }

    /// Delete a service that no project links to: its record first, then its
    /// containers and volumes, through the node's agent for a service on a
    /// worker. An imported service is only forgotten; its container is the
    /// operator's.
    ///
    /// A container on a node that is offline is not waited for: the service
    /// is deleted all the same and the container is returned as orphaned
    /// (it is still on that host if the host exists).
    pub async fn delete_service(
        &self,
        service_id: i32,
    ) -> Result<ServiceDeletion, ExternalServiceError> {
        self.delete_service_inner(service_id, None).await
    }

    /// IDs of the projects `service_id` is linked to, for authorizing an
    /// operation that affects every one of them.
    pub async fn linked_project_ids(
        &self,
        service_id: i32,
    ) -> Result<Vec<i32>, ExternalServiceError> {
        Ok(project_services::Entity::find()
            .filter(project_services::Column::ServiceId.eq(service_id))
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .map(|link| link.project_id)
            .collect())
    }

    /// Delete a service together with its project links: the links go in the
    /// same transaction as the service row, so either both are removed or
    /// neither is. Storage credentials minted for linked projects are revoked
    /// first, exactly as an unlink does, and a failure there changes nothing.
    ///
    /// `authorized_project_ids` are the projects the caller was authorized to
    /// unlink. A link to any other project (one added since the caller
    /// checked) refuses the deletion with `ServiceHasLinkedProjects`, checked
    /// again inside the transaction, so no link is removed unauthorized.
    pub async fn delete_service_and_links(
        &self,
        service_id: i32,
        authorized_project_ids: &[i32],
    ) -> Result<ServiceDeletion, ExternalServiceError> {
        self.delete_service_inner(service_id, Some(authorized_project_ids.to_vec()))
            .await
    }

    /// Refuse deleting service `service_id` while a pending or running
    /// restore uses it as its source.
    async fn refuse_active_restore<C: sea_orm::ConnectionTrait>(
        db: &C,
        name: &str,
        service_id: i32,
    ) -> Result<(), ExternalServiceError> {
        if let Some(run) = temps_entities::restore_runs::Entity::find()
            .filter(temps_entities::restore_runs::Column::SourceServiceId.eq(service_id))
            .filter(temps_entities::restore_runs::Column::Status.is_in(["pending", "running"]))
            .one(db)
            .await?
        {
            return Err(ExternalServiceError::ServiceNameRestoreConflict {
                name: name.to_string(),
                restore_run_id: run.id,
            });
        }
        Ok(())
    }

    async fn delete_service_inner(
        &self,
        service_id: i32,
        authorized_project_ids: Option<Vec<i32>>,
    ) -> Result<ServiceDeletion, ExternalServiceError> {
        let mut deletion = ServiceDeletion::default();
        // Get service to check if it exists
        let service = self.get_service(service_id).await?;
        self.ensure_unambiguous_service_name(&service).await?;
        let service_type_enum = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service_id,
                service_type: service.service_type.clone(),
            }
        })?;

        // Safety check: Verify no projects are linked to this service
        let linked_projects = project_services::Entity::find()
            .filter(project_services::Column::ServiceId.eq(service_id))
            .all(self.db.as_ref())
            .await?;

        let unauthorized_links = linked_projects
            .iter()
            .filter(|link| {
                !authorized_project_ids
                    .as_ref()
                    .is_some_and(|ids| ids.contains(&link.project_id))
            })
            .count();
        if unauthorized_links > 0 {
            return Err(ExternalServiceError::ServiceHasLinkedProjects {
                service_id,
                project_count: unauthorized_links,
            });
        }
        // Refuse a delete a restore still needs before revoking anything, so
        // a delete that is going to be refused takes no project's storage
        // access. Checked again under the row lock below.
        Self::refuse_active_restore(self.db.as_ref(), &service.name, service_id).await?;

        // Every node the deletion touches is resolved first, so a failed
        // lookup leaves the service intact and the delete retryable.
        let members = service_members::Entity::find()
            .filter(service_members::Column::ServiceId.eq(service_id))
            .all(self.db.as_ref())
            .await?;
        let lost_nodes = self
            .lost_nodes(
                service
                    .node_id
                    .into_iter()
                    .chain(members.iter().filter_map(|member| member.node_id)),
            )
            .await?;
        let service_node_lost = service
            .node_id
            .and_then(|node_id| lost_nodes.get(&node_id).cloned());

        // Credentials minted for a linked project must not outlive its link
        // (see `unlink_service_from_project`): revoke them before anything is
        // removed. Revocation is not undone when a later step fails, but it
        // is not lost either: a project still linked gets credentials again
        // the next time its environments resolve their runtime variables
        // (its next deployment), and deleting again revokes and finishes.
        //
        // On an offline node the agent cannot revoke anything. The
        // credentials exist only in the service's container there, which is
        // recorded as orphaned below, so they are left with it.
        let revocation_skipped = match &service_node_lost {
            Some(_) if !linked_projects.is_empty() => {
                self.managed_s3_revocation_needs_agent(&service).await?
            }
            _ => false,
        };
        let mut revoked = Vec::new();
        for link in &linked_projects {
            if revocation_skipped {
                deletion
                    .unrevoked_credential_project_ids
                    .push(link.project_id);
                continue;
            }
            if let Err(error) = self.revoke_managed_s3_credentials(&service, link).await {
                return Err(ExternalServiceError::InternalError {
                    reason: partial_revocation_reason(
                        service_id,
                        link.project_id,
                        &revoked,
                        &error,
                    ),
                });
            }
            revoked.push(link.project_id);
        }

        if let Some(lost) = &service_node_lost {
            if !deletion.unrevoked_credential_project_ids.is_empty() {
                warn!(
                    service_id,
                    node_id = lost.node_id,
                    node_name = %lost.node_name,
                    projects = ?deletion.unrevoked_credential_project_ids,
                    "Node is offline; the linked projects' storage credentials were not revoked \
                     and stay valid only against the service's orphaned container there"
                );
            }
        }

        // Cluster members were loaded above, before any record is deleted
        // (needed for container cleanup).
        let is_cluster = !members.is_empty();

        // Fetch parameters BEFORE deleting the DB row -- they're needed below to
        // reconstruct the service instance for container removal, and
        // get_service_parameters looks the service up by ID, which would fail
        // once the row is gone.
        let parameters = self.get_service_parameters(service_id).await?;

        // Deleting an imported service only forgets it. An engine's removal
        // works on the derived name, which an imported service has no container
        // under, or worse, one the operator happens to own.
        let imported_container = service
            .node_id
            .is_none()
            .then(|| imported_container_name(&parameters))
            .flatten();

        // What a standalone service leaves on its lost node, named before
        // anything is deleted so a failure here leaves the delete retryable.
        let lost_container = match &service_node_lost {
            Some(lost) if !is_cluster && imported_container.is_none() => {
                let (container_name, legacy_container_name) = expected_remote_container_name(
                    service_id,
                    &service.name,
                    service_type_enum,
                    &parameters,
                )?;
                Some(OrphanedServiceContainer {
                    node_id: lost.node_id,
                    node_name: lost.node_name.clone(),
                    container_name,
                    legacy_container_name,
                })
            }
            _ => None,
        };

        // Delete from database first
        self.db
            .transaction::<_, (), ExternalServiceError>(|txn| {
                Box::pin(async move {
                    // Restore admission holds this source row while it
                    // records its active run. Never cascade that reservation
                    // away while the clone's engine can still create resources.
                    let source = external_services::Entity::find_by_id(service_id)
                        .lock_exclusive()
                        .one(txn)
                        .await?
                        .ok_or(ExternalServiceError::ServiceNotFound { id: service_id })?;
                    // Re-checked under the row lock: a link created after the
                    // check above must not be removed without authorization.
                    let mut late_links = project_services::Entity::find()
                        .filter(project_services::Column::ServiceId.eq(service_id));
                    if let Some(ids) = &authorized_project_ids {
                        late_links = late_links
                            .filter(project_services::Column::ProjectId.is_not_in(ids.clone()));
                    }
                    let late_links = late_links.count(txn).await?;
                    if late_links > 0 {
                        return Err(ExternalServiceError::ServiceHasLinkedProjects {
                            service_id,
                            project_count: usize::try_from(late_links).unwrap_or(usize::MAX),
                        });
                    }
                    Self::refuse_active_restore(txn, &source.name, service_id).await?;
                    // Auto-generated per-service schedules are lifecycle-owned
                    // by Temps. Disable one in the same transaction when its
                    // final target is removed; user-created schedules are left
                    // untouched for the operator to repair deliberately.
                    let generated_schedules = backup_schedules::Entity::find()
                        .inner_join(backup_schedule_services::Entity)
                        .filter(backup_schedule_services::Column::ServiceId.eq(service_id))
                        .filter(backup_schedules::Column::GeneratedKind.is_not_null())
                        .all(txn)
                        .await?;
                    for schedule in generated_schedules {
                        let remaining_targets = backup_schedule_services::Entity::find()
                            .filter(backup_schedule_services::Column::ScheduleId.eq(schedule.id))
                            .filter(backup_schedule_services::Column::ServiceId.ne(service_id))
                            .count(txn)
                            .await?;
                        if generated_schedule_loses_last_target(
                            schedule.generated_kind.as_deref(),
                            remaining_targets,
                        ) {
                            let mut update: backup_schedules::ActiveModel = schedule.into();
                            update.enabled = Set(false);
                            update.updated_at = Set(Utc::now());
                            update.update(txn).await?;
                        }
                    }

                    project_services::Entity::delete_many()
                        .filter(project_services::Column::ServiceId.eq(service_id))
                        .exec(txn)
                        .await?;

                    // Admission captured the repository's immutable identity.
                    // Preserve it across renames; backfill only missing legacy
                    // fields using the service row locked above.
                    external_service_backups::Entity::update_many()
                        .col_expr(
                            external_service_backups::Column::ServiceNameSnapshot,
                            Expr::value(source.name.clone()),
                        )
                        .filter(external_service_backups::Column::ServiceId.eq(service_id))
                        .filter(external_service_backups::Column::ServiceNameSnapshot.is_null())
                        .exec(txn)
                        .await?;
                    external_service_backups::Entity::update_many()
                        .col_expr(
                            external_service_backups::Column::ServiceTypeSnapshot,
                            Expr::value(source.service_type.clone()),
                        )
                        .filter(external_service_backups::Column::ServiceId.eq(service_id))
                        .filter(external_service_backups::Column::ServiceTypeSnapshot.is_null())
                        .exec(txn)
                        .await?;

                    service_members::Entity::delete_many()
                        .filter(service_members::Column::ServiceId.eq(service_id))
                        .exec(txn)
                        .await?;

                    external_services::Entity::delete_by_id(service_id)
                        .exec(txn)
                        .await?;

                    Ok(())
                })
            })
            .await
            .map_err(ExternalServiceError::from)?;
        // A later service that reuses the name must not inherit these, here
        // or in another process.
        Self::forget_healthcheck_overrides(service_id).await;
        self.notify_healthcheck_change(service_id).await;

        // Stop the per-cluster role reconciler before dropping its records,
        // otherwise a tick mid-deletion could re-write what we just removed.
        self.stop_role_reconciler(service_id).await;

        // Drop DNS records that pointed at this service's members (ADR-011).
        // Best-effort, post-DB-commit: the rows that owned the records are
        // already gone, so the worst case is a stale record served until
        // the next janitor pass. We ignore registry errors so a stuck DNS
        // plane doesn't fail an otherwise successful service deletion.
        // Per-member records (Tier 2).
        for member in &members {
            let owner_id = member.id as i64;
            if let Err(e) = self
                .dns_registry
                .delete_by_owner(temps_dns::InternalOwnerKind::ServiceMember, owner_id)
                .await
            {
                warn!(
                    service_id,
                    member_id = member.id,
                    error = %e,
                    "Failed to drop DNS records for deleted cluster member"
                );
            }
        }
        // Role/VIP records (Tier 3) — owner_id == service_id.
        if let Err(e) = self
            .dns_registry
            .delete_by_owner(temps_dns::InternalOwnerKind::ServiceRole, service_id as i64)
            .await
        {
            warn!(
                service_id,
                error = %e,
                "Failed to drop role/VIP DNS records for deleted cluster"
            );
        }

        // Remove containers
        if is_cluster {
            // Cluster: remove each member container (best-effort, log failures)
            info!(
                "Removing {} cluster member container(s) for service {}",
                members.len(),
                service_id
            );
            let mut errors = Vec::new();

            for member in &members {
                if let Some(node_id) = member.node_id {
                    // An offline node's agent would only time out: record
                    // the member's container as left on it instead.
                    if let Some(lost) = lost_nodes.get(&node_id).cloned() {
                        warn!(
                            service_id,
                            member_id = member.id,
                            node_id,
                            node_name = %lost.node_name,
                            container = %member.container_name,
                            "Node is offline; not removing the cluster member's container, \
                             recording it as orphaned"
                        );
                        deletion.orphaned_containers.push(OrphanedServiceContainer {
                            node_id,
                            node_name: lost.node_name,
                            container_name: member.container_name.clone(),
                            legacy_container_name: None,
                        });
                        continue;
                    }
                    match self.get_remote_client(node_id).await {
                        Ok(client) => {
                            if let Err(e) = client.remove_service(&member.container_name).await {
                                let msg = format!(
                                    "Failed to remove remote container '{}' on node {}: {}",
                                    member.container_name, node_id, e
                                );
                                error!("{}", msg);
                                errors.push(msg);
                            }
                        }
                        Err(e) => {
                            let msg = format!(
                                "Failed to connect to node {} to remove '{}': {}",
                                node_id, member.container_name, e
                            );
                            error!("{}", msg);
                            errors.push(msg);
                        }
                    }
                } else {
                    // Local container. If this process has no local Docker
                    // daemon (control-plane profile), there is nothing local
                    // to clean up here — that's expected, not a failure.
                    match self.docker.get() {
                        Some(docker) => {
                            if let Err(e) = docker
                                .remove_container(
                                    &member.container_name,
                                    Some(bollard::query_parameters::RemoveContainerOptions {
                                        force: true,
                                        ..Default::default()
                                    }),
                                )
                                .await
                            {
                                let msg = format!(
                                    "Failed to remove local container '{}': {}",
                                    member.container_name, e
                                );
                                error!("{}", msg);
                                errors.push(msg);
                            }

                            // Also remove the volume
                            let volume_name = format!("{}_data", member.container_name);
                            if let Err(e) = docker
                                .remove_volume(
                                    &volume_name,
                                    None::<bollard::query_parameters::RemoveVolumeOptions>,
                                )
                                .await
                            {
                                warn!("Failed to remove volume '{}': {}", volume_name, e);
                            }
                        }
                        None => {
                            debug!(
                                container_name = %member.container_name,
                                "No local Docker daemon in this process; skipping local cleanup for member"
                            );
                        }
                    }
                }
            }

            if !errors.is_empty() {
                return Err(ExternalServiceError::DeletionFailed {
                    id: service_id,
                    reason: cleanup_failure_reason(&errors, &deletion),
                });
            }
        } else {
            // Standalone: remove single container
            info!("Removing service {} container", service_id);
            if let Some(container) = imported_container {
                info!(
                    service_id,
                    container,
                    "Deregistered imported service; its container and volumes belong to the operator and were left in place"
                );
            } else if let Some(orphan) = lost_container {
                // The node is offline: its agent would only time out after
                // the record is already gone. Record what is left there.
                warn!(
                    service_id,
                    node_id = orphan.node_id,
                    node_name = %orphan.node_name,
                    container = %orphan,
                    "Node is offline; deleted the service without removing its container, \
                     recording it as orphaned"
                );
                deletion.orphaned_containers.push(orphan);
            } else if let Some(node_id) = service.node_id {
                let client = self.get_remote_client(node_id).await?;
                let container_name = self
                    .resolve_remote_container_name(
                        &client,
                        service_id,
                        &service.name,
                        service_type_enum,
                        &parameters,
                    )
                    .await?;
                client.remove_service(&container_name).await.map_err(|e| {
                    ExternalServiceError::DeletionFailed {
                        id: service_id,
                        reason: e.to_string(),
                    }
                })?;
            } else {
                let service_instance = self.create_service_instance_for_parameters(
                    service.name.clone(),
                    service_type_enum,
                    &parameters,
                )?;
                // An original kept aside by an interrupted recreate still
                // mounts the data volume and would make removing it fail.
                // Deleting the service deletes that data anyway.
                if let Ok(docker) = self.require_docker() {
                    crate::externalsvc::recreate_guard::remove_set_aside_originals(
                        docker.as_ref(),
                        &service_instance.get_docker_container_name(),
                        &service_instance.get_name(),
                    )
                    .await;
                }
                service_instance.remove().await.map_err(|e| {
                    ExternalServiceError::from_engine(service_id, e, |reason| {
                        ExternalServiceError::DeletionFailed {
                            id: service_id,
                            reason,
                        }
                    })
                })?;
            }
        }

        // Sweep containers stranded by the pre-#495 naming split.
        //
        // Installs that enabled Blob before the fix have a second container
        // under the old prefixed name (`rustfs-blob-temps-blob`). It has no
        // `external_services` row of its own, and the row that could still
        // reach it is the one the transaction above just deleted — so this is
        // the last moment anything can find it. Local containers only: the
        // blob and kv plugins run on the control plane, never on a worker.
        //
        // Best-effort. A missing legacy container is the normal case on any
        // install created after the fix, and a Docker hiccup here must not
        // turn an otherwise successful delete into a 500.
        if service.node_id.is_none() && imported_container.is_none() {
            for legacy_name in legacy_managed_instance_names(&service.name, service_type_enum) {
                match self.create_service_instance(legacy_name.clone(), service_type_enum) {
                    Ok(instance) => match instance.remove().await {
                        Ok(()) => info!(
                            service_id,
                            legacy_name,
                            "Removed duplicate container left behind by the earlier managed-service naming split"
                        ),
                        Err(e) => debug!(
                            service_id,
                            legacy_name,
                            error = %e,
                            "No legacy duplicate container to remove (expected on installs created after the naming fix)"
                        ),
                    },
                    Err(e) => debug!(
                        service_id,
                        legacy_name,
                        error = %e,
                        "Skipping legacy container cleanup (Docker unavailable or disabled)"
                    ),
                }
            }
        }

        Ok(deletion)
    }

    pub(super) async fn get_service_info(
        &self,
        service_id: i32,
    ) -> Result<ExternalServiceInfo, ExternalServiceError> {
        let service = self.get_service(service_id).await?;

        // Load cluster members if this is a cluster topology, and enrich
        // each one with the monitor's view of its FSM state. The UI uses
        // `live_state` for the role badge so failovers and promotions
        // reflect immediately, instead of being gated on the
        // `service_members.role` reconciler.
        let members = if service.topology == "cluster" {
            self.get_service_members_with_live_state(service_id).await?
        } else {
            Vec::new()
        };

        let readiness = reported_readiness(&service.status, service.health_metadata.as_ref());

        Ok(ExternalServiceInfo {
            id: service.id,
            name: service.name,
            service_type: ServiceType::from_str(&service.service_type).map_err(|_| {
                ExternalServiceError::InvalidServiceType {
                    id: service_id,
                    service_type: service.service_type,
                }
            })?,
            version: service.version,
            status: service.status,
            connection_info: None,
            created_at: service.created_at.to_rfc3339(),
            updated_at: service.updated_at.to_rfc3339(),
            node_id: service.node_id,
            topology: service.topology,
            members,
            error_message: service.error_message,
            metrics_enabled: service.metrics_enabled,
            continuous_archive_s3_source_id: service.continuous_archive_s3_source_id,
            continuous_archive_pinned_at: service
                .continuous_archive_pinned_at
                .map(|pinned_at| pinned_at.to_rfc3339()),
            readiness,
        })
    }

    /// Guard against reconciling/(re)starting or recreating a container
    /// while a Postgres major upgrade (or its rollback) is actively working
    /// on it. The upgrade orchestrator stops the container and
    /// deletes/recreates its volumes across several phases
    /// (`postgres_upgrade.rs`), and `rollback()` does the same in reverse;
    /// a concurrent container mutation (start, reconcile, resource-limit
    /// recreate, a same-version image swap) would recreate the container
    /// against an implicitly re-created empty volume, silently diverging
    /// from the volume the orchestrator/rollback is dumping/restoring —
    /// accepting writes that never make it into the upgraded database.
    ///
    /// Called from every entry point that stops/recreates a service's
    /// container: `start_service`, `initialize_service` (covers
    /// `update_service`, service creation, and the resource-limit recreate
    /// path), and the legacy same-version `upgrade_service`.
    ///
    /// PENDING/RUNNING/ROLLING_BACK rows are active; FAILED/COMPLETED/
    /// CANCELLED/ROLLED_BACK are terminal and don't block a start.
    pub(super) async fn ensure_no_active_upgrade(
        &self,
        service_id: i32,
    ) -> Result<(), ExternalServiceError> {
        use crate::externalsvc::postgres_upgrade::status;

        let active = postgres_major_upgrades::Entity::find()
            .filter(postgres_major_upgrades::Column::ServiceId.eq(service_id))
            .filter(
                postgres_major_upgrades::Column::Status
                    .eq(status::PENDING)
                    .or(postgres_major_upgrades::Column::Status.eq(status::RUNNING))
                    .or(postgres_major_upgrades::Column::Status.eq(status::ROLLING_BACK)),
            )
            .one(self.db.as_ref())
            .await
            .map_err(|e| ExternalServiceError::DatabaseError {
                reason: format!("failed to check for active major upgrade: {}", e),
            })?;

        if let Some(upgrade) = active {
            return Err(ExternalServiceError::UpgradeInProgress {
                id: service_id,
                upgrade_id: upgrade.id,
                phase: upgrade.phase,
            });
        }

        Ok(())
    }

    pub async fn get_service_details_by_slug(
        &self,
        service: external_services::Model,
    ) -> Result<ExternalServiceDetails, ExternalServiceError> {
        // Get service info
        let service_info = self.get_service_info(service.id).await?;
        let mut parameters = self.get_service_parameters(service.id).await?;
        super::service_addresses::hide_observation(&mut parameters);
        let service_type = ServiceType::from_str(&service_info.service_type.to_string())?;

        // Schema only — resolved statically so a service's detail page still
        // renders on a process with no local Docker daemon.
        let parameter_schema = Self::parameter_schema_for(service_type, &parameters)?;
        let sensitive_parameters = Self::mask_sensitive_parameter_values(&mut parameters);

        Ok(ExternalServiceDetails {
            service: service_info,
            parameter_schema,
            current_parameters: Some(parameters),
            sensitive_parameters,
        })
    }
}

/// Remove from `updates` every parameter an update may not change whose
/// value equals the stored one, so only real changes are validated.
///
/// Values compare as the API returns them: a stored `"5432"` equals a sent
/// `5432`, since parameters are stored as strings but often typed as numbers.
pub(crate) fn drop_unchanged_fixed_parameters(
    updates: &mut HashMap<String, serde_json::Value>,
    stored: &HashMap<String, serde_json::Value>,
    updateable_keys: &[&str],
) {
    updates.retain(|name, value| {
        updateable_keys.contains(&name.as_str())
            || !stored
                .get(name)
                .is_some_and(|stored| same_parameter_value(stored, value))
    });
}

/// Store a port sent as a JSON number (`"port": 6543`, `"console_port":
/// 9001`) as the string every stored port is (`"6543"`).
pub(crate) fn stringify_numeric_ports(updates: &mut HashMap<String, serde_json::Value>) {
    for (name, value) in updates.iter_mut() {
        if name == "port" || name.ends_with("_port") {
            if let serde_json::Value::Number(number) = value {
                *value = serde_json::Value::String(number.to_string());
            }
        }
    }
}

/// The keys of `submitted` whose values differ from what `stored` holds
/// for them; a `null` for a parameter that is not stored changes nothing.
fn submitted_changes(
    submitted: &HashMap<String, serde_json::Value>,
    stored: &HashMap<String, serde_json::Value>,
) -> std::collections::BTreeSet<String> {
    submitted
        .iter()
        .filter(|(key, value)| match stored.get(*key) {
            Some(stored) => !same_parameter_value(stored, value),
            None => !value.is_null(),
        })
        .map(|(key, _)| key.clone())
        .collect()
}

fn same_parameter_value(stored: &serde_json::Value, sent: &serde_json::Value) -> bool {
    fn scalar_text(value: &serde_json::Value) -> Option<String> {
        match value {
            serde_json::Value::String(text) => Some(text.clone()),
            serde_json::Value::Number(number) => Some(number.to_string()),
            serde_json::Value::Bool(flag) => Some(flag.to_string()),
            serde_json::Value::Null
            | serde_json::Value::Array(_)
            | serde_json::Value::Object(_) => None,
        }
    }
    stored == sent || scalar_text(stored).is_some_and(|text| Some(text) == scalar_text(sent))
}

/// Why a service delete stopped while revoking the storage credentials of
/// `failed_project`. Credentials are revoked one environment at a time, so
/// the failed project may have lost some of its environments' credentials
/// already, and every project in `revoked` lost all of them. Each comes back
/// when that project's environments next resolve their runtime variables.
fn partial_revocation_reason(
    service_id: i32,
    failed_project: i32,
    revoked: &[i32],
    error: &ExternalServiceError,
) -> String {
    let mut affected = format!(
        "project {failed_project} may already have lost the credentials of some of its environments"
    );
    if !revoked.is_empty() {
        affected.push_str(&format!(", and projects {revoked:?} lost all of theirs"));
    }
    format!(
        "Could not revoke the storage credentials of project {failed_project} on service {service_id}, so the service and its links were not deleted. {affected}; revoked credentials come back on a project's next deployment. Make sure the service is running and reachable, then delete again: {error}"
    )
}

/// Why a deletion whose records are gone failed to remove some
/// containers. It names what was left on offline nodes as well: the error
/// replaces the [`ServiceDeletion`] that would have carried them, and a
/// retry cannot find the deleted service again.
fn cleanup_failure_reason(errors: &[String], deletion: &ServiceDeletion) -> String {
    let mut reason = format!(
        "Service deleted from database but {} container(s) failed to remove: {}",
        errors.len(),
        errors.join("; ")
    );
    if !deletion.orphaned_containers.is_empty() {
        let orphaned: Vec<String> = deletion
            .orphaned_containers
            .iter()
            .map(ToString::to_string)
            .collect();
        reason.push_str(&format!(
            "; also left on offline nodes (remove them there if those hosts return): {}",
            orphaned.join("; ")
        ));
    }
    reason
}

#[cfg(test)]
mod tests;
