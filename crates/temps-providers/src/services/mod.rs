// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::externalsvc::error::{EngineError, Result};
use crate::externalsvc::{
    garage::GarageService, mariadb::MariaDbService, mongodb::MongodbService,
    postgres::PostgresService, redis::RedisService, rustfs::RustfsService, s3::S3Service,
    ExternalService, ManagedS3BackendKind, ServiceType,
};
use bollard::Docker;
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use std::collections::HashMap;
use std::sync::Arc;
use temps_core::DockerHandle;
use temps_entities::{external_services, nodes};
// use crate::routes::types::external_services::EnvironmentVariableInfo;
use temps_core::EncryptionService;

mod cluster_state;
mod cluster_topology;
mod dial_target;
pub use dial_target::{
    ClusterPrimaryAddress, EngineContainerEndpoints, LocalContainerAddress,
    LocalContainerAddressError,
};
mod engine_selection;
mod healthcheck_defaults;
mod manager;
pub use manager::{
    cpu_utilization_percent, ContainerStatsBaseline, CpuLimit, PolledContainerStats,
    CPU_LIMIT_REFRESH,
};
mod schema;
mod service_metadata;
#[cfg(test)]
mod test_support;
#[cfg(test)]
pub(crate) use test_support::environment_preview_project;
mod transactions;
mod types;

pub use cluster_state::*;
pub(crate) use cluster_topology::*;
use engine_selection::{EngineKind, EngineSelection};
pub use healthcheck_defaults::*;
pub use manager::import_joins::DbImportJoinJournal;
pub use manager::link_env_aliases::{
    apply_env_aliases, stored_env_aliases, validate_env_aliases, MAX_LINK_ENV_ALIASES,
};
pub(crate) use manager::record_wal_outcome;
pub use manager::{
    service_overrides, HealthcheckApplied, HealthcheckCapability, ServiceHealthcheck,
    ServiceHealthcheckUpdate,
};
pub use manager::{ArchiveTargetTestError, ArchiveTargetTestOutcome};
pub use manager::{
    InventoryError, InventoryRole, LinkedDatabase, LinkedEnvironment, PostgresInventory,
    ServiceLinkedDatabases, MAX_INVENTORY_ENTRIES,
};
pub use manager::{WalHealthReading, WalHealthUnchecked, WalProbeOutcome};
#[cfg(test)]
pub(crate) use manager::{HEALTHCHECK_CHANNEL, HEALTHCHECK_REGISTRY_TEST_LOCK};
pub use schema::*;
pub use temps_providers_core::service_errors::*;
pub use transactions::*;
pub use types::*;

// ADR-055 Phase 4: per-database workload mode, pending changes, recreate
// from the spec and the shadow pass.
mod workload_ops;
pub use workload_ops::{
    RecreateOutcome, WorkloadModeChange, WorkloadModeStatus, SHADOW_BATCH, SHADOW_INTERVAL,
};

/// Local cluster ports are published on Docker's IPv4 loopback interface.
/// Keep control-plane connections on the same address: `localhost` may resolve
/// to IPv6 first on Linux even though Docker is only listening on 127.0.0.1.
pub(crate) const LOCAL_CLUSTER_HOST: &str = "127.0.0.1";

/// Port of a cluster member that has none stored. Only PostgreSQL has a
/// cluster topology.
const DEFAULT_CLUSTER_MEMBER_PORT: u16 = 5432;

/// Where a control plane running in `execution_environment` connects to the
/// cluster member `container_name`, whose PostgreSQL listens on `port`.
///
/// A member's PostgreSQL listens inside its container on the same port it
/// publishes (`member.port`), so the port is the same on every route:
///
/// * a member on a worker: the worker's data address;
/// * a member on this control plane's daemon, from a native process: the IPv4
///   loopback;
/// * the same member from a process that itself runs in a container: the
///   member's container name, over the Temps network every local member
///   joins; the loopback there is the control plane's own.
///
/// Never the member's overlay `compute_ip`. The control plane is not on the
/// workload overlay, so that address routes only between workloads; a monitor
/// probe sent there times out, which left every worker-hosted cluster reading
/// as Down with no known primary.
pub(crate) fn member_dial_target(
    execution_environment: temps_core::ExecutionEnvironment,
    worker_data_address: Option<&str>,
    container_name: &str,
    port: u16,
) -> (String, u16) {
    let container = temps_core::managed_service_address::ContainerEndpoint {
        name: container_name.to_string(),
        port,
    };
    let target = temps_core::managed_service_address::control_plane_dial_target(
        execution_environment,
        LOCAL_CLUSTER_HOST,
        port,
        worker_data_address,
        Some(&container),
    );
    (target.host, target.port)
}

/// [`member_dial_target`], except that a local member reached over the Temps
/// network (from a containerized control plane) is dialled at the address the
/// daemon in `docker` confirms for its container, never at its name: the
/// connection carries cluster credentials, and that network's DNS answers for
/// any endpoint registering the name as an alias (see
/// `temps_providers_core::externalsvc::confirmed_dial`).
pub(crate) async fn confirmed_member_dial_target(
    execution_environment: temps_core::ExecutionEnvironment,
    docker: Option<&bollard::Docker>,
    worker_data_address: Option<&str>,
    container_name: &str,
    port: u16,
) -> Result<(String, u16), temps_providers_core::externalsvc::confirmed_dial::ConfirmedAddressError>
{
    let (host, port) = member_dial_target(
        execution_environment,
        worker_data_address,
        container_name,
        port,
    );
    if worker_data_address.is_some()
        || execution_environment != temps_core::ExecutionEnvironment::Docker
    {
        return Ok((host, port));
    }
    let docker = docker.ok_or_else(|| {
        temps_providers_core::externalsvc::confirmed_dial::ConfirmedAddressError::DockerUnavailable {
            container: container_name.to_string(),
            reason: "no Docker client is configured".to_string(),
        }
    })?;
    let address = temps_providers_core::externalsvc::confirmed_dial::confirmed_container_address(
        docker,
        container_name,
    )
    .await?;
    Ok((address.to_string(), port))
}

/// Why [`control_plane_member_endpoint`] has no address to dial a cluster
/// member at.
#[derive(Debug, thiserror::Error)]
pub enum MemberEndpointError {
    #[error("cluster member '{container}' has port {port}, outside the valid TCP range 1-65535")]
    InvalidPort { container: String, port: i32 },
    #[error("node {node_id} of cluster member '{container}' was not found in the nodes table")]
    NodeNotFound { node_id: i32, container: String },
    #[error("failed to load node {node_id} of cluster member '{container}': {source}")]
    NodeLookup {
        node_id: i32,
        container: String,
        #[source]
        source: sea_orm::DbErr,
    },
    /// A member on this control plane, reached over the Temps network: the
    /// daemon did not confirm an address for its container.
    #[error("cluster member's container address on the Temps network is unconfirmed: {source}")]
    Unconfirmed {
        #[from]
        source: temps_providers_core::externalsvc::confirmed_dial::ConfirmedAddressError,
    },
}

/// [`confirmed_member_dial_target`] for a member placed on `node_id` (`None`
/// or `0` is this control plane), looking the worker up in the nodes table.
/// `published_port` is the member's stored port; 5432 when it has none.
pub(crate) async fn control_plane_member_endpoint<C: sea_orm::ConnectionTrait>(
    db: &C,
    docker: Option<&bollard::Docker>,
    node_id: Option<i32>,
    container_name: &str,
    published_port: Option<i32>,
) -> Result<(String, u16), MemberEndpointError> {
    let raw_port = published_port.unwrap_or(i32::from(DEFAULT_CLUSTER_MEMBER_PORT));
    let published = u16::try_from(raw_port)
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(|| MemberEndpointError::InvalidPort {
            container: container_name.to_string(),
            port: raw_port,
        })?;
    let worker_address = match node_id.filter(|id| *id != 0) {
        None => None,
        Some(node_id) => match nodes::Entity::find_by_id(node_id).one(db).await {
            Ok(Some(node)) => Some(node.data_address().to_string()),
            Ok(None) => {
                return Err(MemberEndpointError::NodeNotFound {
                    node_id,
                    container: container_name.to_string(),
                })
            }
            Err(source) => {
                return Err(MemberEndpointError::NodeLookup {
                    node_id,
                    container: container_name.to_string(),
                    source,
                })
            }
        },
    };
    Ok(confirmed_member_dial_target(
        temps_core::runtime::execution_environment_compatibility(),
        docker,
        worker_address.as_deref(),
        container_name,
        published,
    )
    .await?)
}

/// Every field is `Arc`-wrapped, so `Clone` is a cheap refcount bump that
/// shares the SAME `reconciler_shutdowns` map with the original -- unlike
/// `ExternalServiceManager::new(...)`, which always allocates a fresh, empty
/// one. Background tasks spawned off a manager method (e.g. cluster
/// initialization) must clone `self` for exactly this reason: constructing a
/// new instance instead orphans any role reconciler that task spawns in a
/// map nobody else can ever reach, so `stop_role_reconciler` (called on the
/// real, shared instance) silently no-ops and the reconciler leaks forever.
#[derive(Clone)]
pub struct ExternalServiceManager {
    db: Arc<DatabaseConnection>,
    encryption_service: Arc<EncryptionService>,
    /// The process-wide Docker handle. May be `Disabled` on a control-plane
    /// profile that deliberately runs no local workloads. Call
    /// [`Self::require_docker`] anywhere an actual client is needed; call
    /// [`Self::local_workloads_enabled`] to gate local-provisioning paths
    /// before touching the handle.
    docker: Arc<DockerHandle>,
    /// Whether this process is allowed to start containers locally.
    /// `false` on `--profile control-plane`, `true` on `--profile full`
    /// (the historical default). This is a *policy* flag — it gates local
    /// provisioning even when a Docker socket happens to be mounted, so the
    /// serve profile is a hard contract and not just a fallback.
    local_workloads_enabled: bool,
    /// Internal DNS registry (ADR-011). Required, not optional — making it
    /// optional led to silent no-ops where one constructor wired it and
    /// another didn't, so cluster members that *should* have DNS records
    /// never got them. The registry is a stateless wrapper over the
    /// shared `DatabaseConnection`, so every constructor can produce one
    /// trivially.
    dns_registry: Arc<temps_dns::DnsRegistry>,
    /// Per-cluster role reconciler shutdown handles, keyed by service_id.
    /// `delete_service` calls `ReconcilerShutdown::signal` and the task
    /// observes it — either on its next `select!` wakeup, or (if the
    /// signal lands mid-tick) on its very next loop-top check; see
    /// `ReconcilerShutdown`'s doc comment. Held inside a tokio mutex
    /// because the reconciler-spawn path is async and we want a Send
    /// MutexGuard across awaits.
    reconciler_shutdowns: Arc<
        tokio::sync::Mutex<
            HashMap<i32, Arc<crate::externalsvc::postgres_role_reconciler::ReconcilerShutdown>>,
        >,
    >,
    /// One lock per service, held by a TLS mode change (through its
    /// rollback), by every pass that switches a cluster's data nodes, and by
    /// a standalone service's initialization and start, which read the TLS
    /// mode they create the container with (ADR 093), so they never
    /// interleave and none acts on a stale setting. Taken before a
    /// container's recreate lock, never after.
    service_tls_locks: Arc<manager::ServiceTlsLocks>,
    /// The control plane's cluster resolver address (ADR-024), published by
    /// the deployer's probe only while cluster DNS is enabled and the
    /// resolver answers. Empty otherwise, and on processes that run no
    /// resolver: local cluster members then keep Docker's embedded DNS.
    cluster_dns_slot: temps_dns::OverlayDnsSlot,
    /// Derives the S3 credential a worker node receives (ADR-102). Each
    /// constructor builds one that scopes through STS and refuses managed
    /// sources; the plugin replaces it with the process's shared one, which
    /// holds the Temps Cloud minter.
    worker_credentials: Arc<crate::worker_s3_scope::WorkerCredentialScoper>,
    /// Bumped whenever Temps applies CPU/memory limits to a service's
    /// containers, so pollers caching a container's CPU limit
    /// (`stats_poll`) re-read it on their next tick. Shared by every clone.
    cpu_limits_epoch: Arc<std::sync::atomic::AtomicU64>,
}

impl ExternalServiceManager {
    /// Construct with all required dependencies. The `DnsRegistry` is
    /// required (not optional) so cluster lifecycle hooks always have a
    /// place to write A records — the historical `Option<DnsRegistry>` +
    /// `with_dns_registry` setter caused silent no-ops when one
    /// constructor wired the registry and another didn't.
    ///
    /// Callers that don't have a `DnsRegistry` in scope can build one
    /// trivially: `Arc::new(temps_dns::DnsRegistry::new(db.clone()))`.
    /// The registry is a stateless wrapper over the same `db` handle.
    ///
    /// This constructor wraps `docker` into a [`DockerHandle::Available`]
    /// and sets `local_workloads_enabled = true` (the historical behaviour
    /// of a full-profile process that owns a Docker daemon). Call
    /// [`Self::new_with_handle`] when the handle and policy come from the
    /// serve bootstrap rather than a direct socket.
    pub fn new(
        db: Arc<DatabaseConnection>,
        encryption_service: Arc<EncryptionService>,
        docker: Arc<Docker>,
        dns_registry: Arc<temps_dns::DnsRegistry>,
    ) -> Self {
        let worker_credentials = Arc::new(crate::worker_s3_scope::WorkerCredentialScoper::new(
            encryption_service.clone(),
        ));
        Self {
            db,
            encryption_service,
            docker: Arc::new(DockerHandle::available(docker)),
            local_workloads_enabled: true,
            dns_registry,
            reconciler_shutdowns: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            service_tls_locks: Arc::default(),
            cluster_dns_slot: Arc::new(std::sync::RwLock::new(None)),
            worker_credentials,
            cpu_limits_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    /// Construct with a pre-built [`DockerHandle`] and an explicit
    /// `local_workloads_enabled` policy flag. Used by the serve bootstrap
    /// when the profile is known at startup time.
    pub fn new_with_handle(
        db: Arc<DatabaseConnection>,
        encryption_service: Arc<EncryptionService>,
        docker: Arc<DockerHandle>,
        local_workloads_enabled: bool,
        dns_registry: Arc<temps_dns::DnsRegistry>,
    ) -> Self {
        let worker_credentials = Arc::new(crate::worker_s3_scope::WorkerCredentialScoper::new(
            encryption_service.clone(),
        ));
        Self {
            db,
            encryption_service,
            docker,
            local_workloads_enabled,
            dns_registry,
            reconciler_shutdowns: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            service_tls_locks: Arc::default(),
            cluster_dns_slot: Arc::new(std::sync::RwLock::new(None)),
            worker_credentials,
            cpu_limits_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    /// Derive worker credentials with `scoper`, the process's shared one.
    pub fn with_worker_credentials(
        mut self,
        scoper: Arc<crate::worker_s3_scope::WorkerCredentialScoper>,
    ) -> Self {
        self.worker_credentials = scoper;
        self
    }

    /// Follow the control plane's cluster resolver slot, so local cluster
    /// members resolve `*.temps.local` while the resolver is up.
    pub fn with_cluster_dns_slot(mut self, slot: temps_dns::OverlayDnsSlot) -> Self {
        self.cluster_dns_slot = slot;
        self
    }

    /// Nameservers for a container this process creates: the cluster
    /// resolver followed by the host's own servers, or `None` (Docker's
    /// embedded DNS) while the resolver is not published.
    fn cluster_dns_servers(&self) -> Option<Vec<String>> {
        let resolver = match self.cluster_dns_slot.read() {
            Ok(slot) => *slot,
            Err(poisoned) => *poisoned.into_inner(),
        }?;
        Some(temps_node_dns::host_dns::dns_with_fallback(vec![
            resolver.to_string()
        ]))
    }

    /// Whether this process may run containers locally. Gates local
    /// provisioning paths independently of whether a Docker socket is
    /// mounted — the profile is a contract, not a capability check.
    pub fn local_workloads_enabled(&self) -> bool {
        self.local_workloads_enabled
    }

    /// Extract the Docker client, returning a typed error when this process
    /// was started without a daemon (e.g. a containerised control plane).
    ///
    /// Every daemon-dependent code path should call this once — as late as
    /// possible — and propagate [`ExternalServiceError::DockerUnavailable`]
    /// upward. Local-provisioning paths should also check
    /// [`Self::local_workloads_enabled`] **first** so the user gets a
    /// policy error (409) rather than a capability error.
    fn require_docker(&self) -> Result<Arc<Docker>, ExternalServiceError> {
        Ok(self.docker.require()?)
    }

    /// Build a service engine instance for the given name and type.
    ///
    /// Returns [`ExternalServiceError::DockerUnavailable`] when this process
    /// has no Docker daemon — that is the typed signal callers map to a
    /// 409/503 rather than a connection-refused from inside the engine.
    /// Local-provisioning callers must additionally guard on
    /// [`Self::local_workloads_enabled`] before reaching this function so
    /// the policy error (not the capability error) is what the operator sees.
    pub fn get_service_instance(
        &self,
        name: String,
        service_type: ServiceType,
    ) -> Result<Box<dyn ExternalService>, ExternalServiceError> {
        self.create_service_instance(name, service_type)
    }

    /// Engine instance for the service registered under `name`.
    ///
    /// [`Self::get_service_instance`] only knows the service type, so for an
    /// S3 or Blob service it always answers with the default engine. Anything
    /// that acts on a registered service (backup, restore, import) needs the
    /// engine that service actually runs, which is recorded in its
    /// parameters. A name that is not registered gets the default engine.
    pub async fn resolve_service_instance(
        &self,
        name: &str,
        service_type: ServiceType,
    ) -> Result<Box<dyn ExternalService>, ExternalServiceError> {
        if !matches!(service_type, ServiceType::S3 | ServiceType::Blob) {
            return self.create_service_instance(name.to_string(), service_type);
        }
        let registered = external_services::Entity::find()
            .filter(external_services::Column::Name.eq(name))
            .one(self.db.as_ref())
            .await?;
        match registered {
            Some(row) => {
                let parameters = self.get_service_parameters(row.id).await?;
                self.create_service_instance_for_parameters(
                    name.to_string(),
                    service_type,
                    &parameters,
                )
            }
            None => self.create_service_instance(name.to_string(), service_type),
        }
    }

    /// Every engine that could own a service called `name` of `service_type`.
    ///
    /// A service that is not registered yet has no recorded engine, and the
    /// callers that ask (name-collision checks, cleanup after a cancelled
    /// restore) must cover whichever engine the restore picked.
    fn candidate_instances(
        &self,
        name: &str,
        service_type: ServiceType,
    ) -> Result<Vec<Box<dyn ExternalService>>, ExternalServiceError> {
        let mut candidates = vec![self.create_service_instance(name.to_string(), service_type)?];
        if matches!(service_type, ServiceType::S3 | ServiceType::Blob) {
            let docker = self.require_docker()?;
            candidates.push(Box::new(GarageService::new(
                name.to_string(),
                docker,
                self.encryption_service.clone(),
                service_type,
            )));
        }
        Ok(candidates)
    }

    /// The engine for a service of `service_type` on its type's default
    /// backend. Needs a local Docker handle; a service on a worker node is
    /// addressed through [`EngineSelection`] instead.
    fn create_service_instance(
        &self,
        name: String,
        service_type: ServiceType,
    ) -> Result<Box<dyn ExternalService>, ExternalServiceError> {
        self.build_engine(EngineSelection::for_type(&name, service_type), service_type)
    }

    /// The engine `selection` names, for a service of `service_type`.
    fn build_engine(
        &self,
        selection: EngineSelection,
        service_type: ServiceType,
    ) -> Result<Box<dyn ExternalService>, ExternalServiceError> {
        let docker = self.require_docker()?;
        Ok(self.engine_with(selection, service_type, docker))
    }

    /// The engine `selection` names, over `docker`. Callers decide which
    /// client that is: [`Self::build_engine`] requires the real one,
    /// [`Self::service_metadata`] may pass an inert one because it exposes
    /// no method that uses it.
    #[allow(
        deprecated,
        reason = "existing MinIO services keep running on the MinIO engine"
    )]
    fn engine_with(
        &self,
        selection: EngineSelection,
        service_type: ServiceType,
        docker: Arc<Docker>,
    ) -> Box<dyn ExternalService> {
        let EngineSelection {
            kind,
            instance_name: name,
        } = selection;
        match kind {
            EngineKind::Mariadb => Box::new(MariaDbService::new(name, docker)),
            EngineKind::Mongodb => Box::new(MongodbService::new(name, docker)),
            EngineKind::Postgres => Box::new(PostgresService::new(name, docker)),
            EngineKind::Redis => Box::new(RedisService::new(name, docker)),
            EngineKind::Rustfs => Box::new(RustfsService::new(
                name,
                docker,
                self.encryption_service.clone(),
            )),
            EngineKind::Minio => Box::new(S3Service::new(
                name,
                docker,
                self.encryption_service.clone(),
            )),
            // Garage serves both S3 and Blob, and keeps which one it is.
            EngineKind::Garage => Box::new(GarageService::new(
                name,
                docker,
                self.encryption_service.clone(),
                service_type,
            )),
        }
    }

    /// Parameter-strategy key for updating a stored service. An S3/Blob
    /// service on Garage is configured like Garage; every other service keeps
    /// the strategy of its stored type (legacy MinIO included).
    fn update_strategy_key(
        service_type: &str,
        parameters: &HashMap<String, serde_json::Value>,
    ) -> String {
        let is_s3_family = matches!(service_type, "s3" | "blob");
        let garage = is_s3_family
            && parameters
                .get("backend")
                .and_then(serde_json::Value::as_str)
                .and_then(|backend| ManagedS3BackendKind::parse(backend).ok())
                == Some(ManagedS3BackendKind::Garage);
        if garage {
            ManagedS3BackendKind::Garage.as_str().to_string()
        } else {
            service_type.to_string()
        }
    }

    /// The engine for a stored service, following the S3/Blob backend in its
    /// decrypted `parameters`. Needs a local Docker handle.
    #[allow(deprecated)]
    fn create_service_instance_for_parameters(
        &self,
        name: String,
        service_type: ServiceType,
        parameters: &HashMap<String, serde_json::Value>,
    ) -> Result<Box<dyn ExternalService>, ExternalServiceError> {
        let parameter_value =
            serde_json::to_value(parameters).map_err(|e| ExternalServiceError::InternalError {
                reason: format!("Failed to inspect managed S3 backend parameters: {}", e),
            })?;
        self.create_service_instance_for_parameter_value(name, service_type, &parameter_value)
    }

    /// [`Self::create_service_instance_for_parameters`] for parameters held
    /// as one JSON value.
    fn create_service_instance_for_parameter_value(
        &self,
        name: String,
        service_type: ServiceType,
        parameters: &serde_json::Value,
    ) -> Result<Box<dyn ExternalService>, ExternalServiceError> {
        let selection = EngineSelection::for_parameters(0, &name, service_type, parameters)?;
        self.build_engine(selection, service_type)
    }

    // -----------------------------------------------------------------------
    // Remote-node helpers
    // -----------------------------------------------------------------------

    /// Read a single `external_services` row by id. Public so handlers can
    /// branch on per-service fields (e.g. `topology`) without redoing the
    /// existence check.
    pub async fn get_service(
        &self,
        service_id: i32,
    ) -> Result<external_services::Model, ExternalServiceError> {
        external_services::Entity::find_by_id(service_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(ExternalServiceError::ServiceNotFound { id: service_id })
    }

    pub(crate) async fn get_service_parameters(
        &self,
        service_id_val: i32,
    ) -> Result<HashMap<String, serde_json::Value>, ExternalServiceError> {
        let service = self.get_service(service_id_val).await?;
        self.parameters_of(&service)
    }

    /// The decrypted parameters of a service row already read.
    pub(crate) fn parameters_of(
        &self,
        service: &external_services::Model,
    ) -> Result<HashMap<String, serde_json::Value>, ExternalServiceError> {
        let service_id_val = service.id;
        // Get encrypted config from service record
        let encrypted_config =
            service
                .config
                .as_deref()
                .ok_or_else(|| ExternalServiceError::InternalError {
                    reason: format!("Service {} has no config", service_id_val),
                })?;

        // Decrypt config
        let config_json = self
            .encryption_service
            .decrypt_string(encrypted_config)
            .map_err(|e| ExternalServiceError::InternalError {
                reason: format!(
                    "Failed to decrypt config for service {}: {}",
                    service_id_val, e
                ),
            })?;

        // Deserialize JSON to HashMap
        let parameters: HashMap<String, serde_json::Value> = serde_json::from_str(&config_json)
            .map_err(|e| ExternalServiceError::InternalError {
                reason: format!(
                    "Failed to deserialize config for service {}: {}",
                    service_id_val, e
                ),
            })?;

        Ok(parameters)
    }
}

/// Remove a single key from an `external_services.health_metadata` JSONB
/// blob. Returns `None` when the result would be an empty object (so the
/// column goes back to NULL instead of `{}`).
fn clear_health_metadata_key(
    existing: Option<&sea_orm::JsonValue>,
    key: &str,
) -> Option<sea_orm::JsonValue> {
    let map = match existing {
        Some(serde_json::Value::Object(m)) => m,
        _ => return None,
    };
    let mut next = map.clone();
    next.remove(key);
    if next.is_empty() {
        None
    } else {
        Some(serde_json::Value::Object(next))
    }
}

/// Merge a single typed snapshot under `key` into an
/// `external_services.health_metadata` JSONB blob, preserving sibling keys.
fn merge_health_metadata_key<T: serde::Serialize>(
    existing: Option<&sea_orm::JsonValue>,
    key: &str,
    snapshot: &T,
) -> sea_orm::JsonValue {
    let value = serde_json::to_value(snapshot).unwrap_or(serde_json::Value::Null);
    let mut map = match existing {
        Some(serde_json::Value::Object(m)) => m.clone(),
        _ => serde_json::Map::new(),
    };
    map.insert(key.to_string(), value);
    serde_json::Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::externalsvc::{legacy_managed_instance_names, ServiceType};
    use crate::services::test_support::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use temps_core::DockerHandle;
    use temps_core::EncryptionService;
    use temps_entities::{external_services, nodes};

    fn s3_row(name: &str, parameters: serde_json::Value) -> external_services::Model {
        let mut row = encrypted_service_model(41, parameters);
        row.name = name.to_string();
        row.service_type = "s3".to_string();
        row
    }

    async fn resolved_container(
        manager: &ExternalServiceManager,
        name: &str,
    ) -> Result<String, ExternalServiceError> {
        let instance = manager
            .resolve_service_instance(name, ServiceType::S3)
            .await?;
        Ok(instance
            .docker_resource_names()
            .and_then(|names| names.containers.into_iter().next())
            .unwrap_or_default())
    }

    #[test]
    fn a_garage_service_is_updated_with_the_garage_strategy() {
        let garage = HashMap::from([("backend".to_string(), serde_json::json!("garage"))]);
        assert_eq!(
            ExternalServiceManager::update_strategy_key("s3", &garage),
            "garage"
        );
        assert_eq!(
            ExternalServiceManager::update_strategy_key("blob", &garage),
            "garage"
        );
    }

    #[test]
    fn other_services_keep_the_strategy_of_their_stored_type() {
        let garage = HashMap::from([("backend".to_string(), serde_json::json!("garage"))]);
        let rustfs = HashMap::from([("backend".to_string(), serde_json::json!("rustfs"))]);
        let legacy = HashMap::new();
        assert_eq!(
            ExternalServiceManager::update_strategy_key("s3", &rustfs),
            "s3"
        );
        assert_eq!(
            ExternalServiceManager::update_strategy_key("s3", &legacy),
            "s3"
        );
        assert_eq!(
            ExternalServiceManager::update_strategy_key("blob", &legacy),
            "blob"
        );
        assert_eq!(
            ExternalServiceManager::update_strategy_key("postgres", &garage),
            "postgres"
        );
    }

    #[test]
    fn a_renamed_garage_service_is_stopped_under_its_garage_container_name() {
        let manager = mock_service_manager(vec![]);
        let parameters = HashMap::from([("backend".to_string(), serde_json::json!("garage"))]);

        let instance = manager
            .create_service_instance_for_parameters(
                "media".to_string(),
                ServiceType::S3,
                &parameters,
            )
            .expect("garage instance");

        assert_eq!(instance.get_docker_container_name(), "garage-media");
    }

    #[tokio::test]
    async fn a_registered_garage_service_resolves_to_the_garage_engine() {
        let row = s3_row("media", serde_json::json!({ "backend": "garage" }));
        let manager = mock_service_manager(vec![vec![row.clone()], vec![row]]);

        let container = resolved_container(&manager, "media")
            .await
            .expect("resolve");

        assert!(container.starts_with("garage-"), "{container}");
    }

    #[tokio::test]
    async fn a_registered_s3_service_without_a_backend_resolves_to_rustfs() {
        let row = s3_row("legacy-media", serde_json::json!({}));
        let manager = mock_service_manager(vec![vec![row.clone()], vec![row]]);

        let container = resolved_container(&manager, "legacy-media")
            .await
            .expect("resolve");

        assert!(container.starts_with("rustfs-"), "{container}");
    }

    #[tokio::test]
    async fn an_unregistered_s3_name_resolves_to_the_default_engine() {
        let manager = mock_service_manager(vec![Vec::<external_services::Model>::new()]);

        let container = resolved_container(&manager, "fresh")
            .await
            .expect("resolve");

        assert!(container.starts_with("rustfs-"), "{container}");
    }

    #[tokio::test]
    async fn an_unregistered_s3_name_is_checked_against_every_engine() {
        let manager = mock_service_manager(vec![]);

        let candidates = manager
            .candidate_instances("restored", ServiceType::S3)
            .expect("candidates");
        let containers: Vec<String> = candidates
            .iter()
            .filter_map(|instance| instance.docker_resource_names())
            .flat_map(|names| names.containers)
            .collect();

        assert_eq!(containers.len(), 2, "{containers:?}");
        assert!(containers.iter().any(|c| c.starts_with("rustfs-")));
        assert!(containers.iter().any(|c| c.starts_with("garage-")));
    }

    #[tokio::test]
    async fn control_plane_dials_a_worker_member_on_its_data_address_not_its_overlay_ip() {
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![nodes_test_model(2)]])
            .into_connection();
        let mut monitor = service_member_model(1, 0, "monitor");
        monitor.node_id = Some(2);
        monitor.compute_ip = Some("172.20.1.3".to_string());

        let endpoint = control_plane_member_endpoint(
            &db,
            None,
            monitor.node_id,
            &monitor.container_name,
            Some(6100),
        )
        .await
        .unwrap();

        assert_eq!(endpoint, ("10.0.0.2".to_string(), 6100));
    }

    #[tokio::test]
    async fn control_plane_member_endpoint_names_a_missing_node_or_a_bad_port() {
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([Vec::<nodes::Model>::new()])
            .into_connection();
        let mut monitor = service_member_model(1, 0, "monitor");
        monitor.node_id = Some(9);

        let reason = control_plane_member_endpoint(
            &db,
            None,
            monitor.node_id,
            &monitor.container_name,
            Some(6100),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                &reason,
                MemberEndpointError::NodeNotFound { node_id: 9, container }
                    if container == "cluster-member-0"
            ),
            "{reason}"
        );

        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection();
        let reason =
            control_plane_member_endpoint(&db, None, None, "cluster-member-0", Some(70000))
                .await
                .unwrap_err();
        assert!(
            matches!(reason, MemberEndpointError::InvalidPort { port: 70000, .. }),
            "{reason}"
        );
        assert!(reason.to_string().contains("70000"), "{reason}");
    }

    #[test]
    fn a_native_control_plane_dials_its_own_members_on_loopback() {
        assert_eq!(
            member_dial_target(
                temps_core::ExecutionEnvironment::Host,
                None,
                "orders-monitor",
                6100
            ),
            (LOCAL_CLUSTER_HOST.to_string(), 6100)
        );
    }

    #[test]
    fn a_containerized_control_plane_dials_its_own_members_by_container_name() {
        assert_eq!(
            member_dial_target(
                temps_core::ExecutionEnvironment::Docker,
                None,
                "orders-monitor",
                6100
            ),
            ("orders-monitor".to_string(), 6100)
        );
    }

    #[test]
    fn a_worker_member_is_dialled_at_its_node_from_either_environment() {
        for environment in [
            temps_core::ExecutionEnvironment::Host,
            temps_core::ExecutionEnvironment::Docker,
        ] {
            assert_eq!(
                member_dial_target(environment, Some("10.0.0.2"), "orders-monitor", 6100),
                ("10.0.0.2".to_string(), 6100),
                "{environment}"
            );
        }
    }

    /// A local member reached over the Temps network is dialled at the
    /// address the daemon confirms for its container, never at its name; a
    /// worker member and a native control plane need no daemon.
    #[tokio::test]
    async fn a_local_member_from_a_container_is_dialled_at_its_confirmed_address() {
        use temps_core::ExecutionEnvironment::{Docker, Host};
        let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/orders-monitor/json",
            200,
            serde_json::json!({
                "Id": "0123456789ab",
                "Name": "/orders-monitor",
                "NetworkSettings": {
                    "Networks": {
                        (temps_core::NETWORK_NAME.as_str()): { "IPAddress": "10.213.0.30" },
                    },
                },
            }),
        );
        let docker = fake.docker();

        assert_eq!(
            confirmed_member_dial_target(Docker, Some(&docker), None, "orders-monitor", 6100)
                .await
                .unwrap(),
            ("10.213.0.30".to_string(), 6100)
        );
        assert_eq!(
            confirmed_member_dial_target(Docker, None, Some("10.0.0.2"), "orders-monitor", 6100)
                .await
                .unwrap(),
            ("10.0.0.2".to_string(), 6100)
        );
        assert!(
            confirmed_member_dial_target(Host, None, None, "orders-monitor", 6100)
                .await
                .is_ok()
        );
        let error = confirmed_member_dial_target(Docker, None, None, "orders-monitor", 6100)
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                temps_providers_core::externalsvc::confirmed_dial::ConfirmedAddressError::DockerUnavailable { .. }
            ),
            "{error}"
        );
    }

    /// Regression for #495.
    ///
    /// The blob plugin creates and serves `rustfs-temps-blob`. When
    /// `create_service_instance` prefixed the name, the manager built
    /// `rustfs-blob-temps-blob` instead — so enabling Blob and restarting left
    /// two containers, and `delete_service` removed the empty one while the
    /// container holding every uploaded blob stayed up with its
    /// `external_services` row gone, unreachable from the platform.
    #[test]
    fn blob_service_instance_targets_the_container_the_plugin_created() {
        let manager = mock_service_manager(vec![]);
        let instance = manager
            .create_service_instance("temps-blob".to_string(), ServiceType::Blob)
            .expect("mock manager always has an available Docker handle");

        assert_eq!(
            instance.get_name(),
            "temps-blob",
            "delete_service targets container `rustfs-{}`, but the blob plugin created \
             `rustfs-temps-blob`",
            instance.get_name()
        );
    }

    /// Guard rail, not a live bug: `temps-kv` persists `ServiceType::Redis`,
    /// so the `Kv` branch is off the hot path today. Correcting that type is
    /// the obvious cleanup, and before #495 was fixed it would have
    /// reproduced the same orphan for KV.
    #[test]
    fn kv_service_instance_targets_the_container_the_plugin_created() {
        let manager = mock_service_manager(vec![]);
        let instance = manager
            .create_service_instance("temps-kv".to_string(), ServiceType::Kv)
            .expect("mock manager always has an available Docker handle");

        assert_eq!(
            instance.get_name(),
            "temps-kv",
            "delete_service targets container `redis-{}`, but the kv plugin created \
             `redis-temps-kv`",
            instance.get_name()
        );
    }

    /// The sweep at the end of `delete_service` reaches pre-fix containers by
    /// building an instance from each legacy name. That only works if the
    /// instance comes out named exactly what the old code produced — if this
    /// round-trip drifts, upgraded installs keep their orphan forever and the
    /// delete still reports success.
    #[test]
    fn legacy_instance_names_round_trip_to_the_pre_fix_containers() {
        let manager = mock_service_manager(vec![]);

        for (service_name, service_type, expected) in [
            ("temps-blob", ServiceType::Blob, "blob-temps-blob"),
            ("temps-kv", ServiceType::Kv, "kv-temps-kv"),
        ] {
            let legacy = legacy_managed_instance_names(service_name, service_type);
            assert_eq!(legacy, vec![expected.to_string()]);

            let instance = manager
                .create_service_instance(legacy[0].clone(), service_type)
                .expect("mock manager always has an available Docker handle");
            assert_eq!(
                instance.get_name(),
                expected,
                "the sweep must address the old container, not re-derive the canonical one"
            );
            assert_ne!(
                instance.get_name(),
                manager
                    .create_service_instance(service_name.to_string(), service_type)
                    .expect("mock manager always has an available Docker handle")
                    .get_name(),
                "sweeping the canonical container would delete the live service's data"
            );
        }
    }

    /// A disabled `DockerHandle` causes `require_docker()` to return a typed
    /// `DockerUnavailable` error. The policy flag is independent: even when
    /// `local_workloads_enabled = true`, no daemon → clear typed error.
    #[test]
    fn disabled_handle_yields_docker_unavailable() {
        use sea_orm::DatabaseBackend;
        use sea_orm::MockDatabase;

        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let enc = Arc::new(EncryptionService::new(&"0".repeat(64)).unwrap());
        let dns = Arc::new(temps_dns::DnsRegistry::new(db.clone()));
        let handle = Arc::new(DockerHandle::disabled(
            temps_core::PROFILE_CONTROL_PLANE,
            "no socket mounted in this process",
        ));

        let manager = ExternalServiceManager::new_with_handle(
            db, enc, handle,
            true, // local_workloads_enabled — policy allows it, but handle is disabled
            dns,
        );

        let err = manager
            .require_docker()
            .expect_err("disabled handle must yield an error");
        assert!(
            matches!(err, ExternalServiceError::DockerUnavailable(_)),
            "expected DockerUnavailable, got: {err:?}"
        );
        // The error message must carry the profile so operators know why
        assert!(
            err.to_string().contains("control-plane"),
            "error must name the profile: {err}"
        );
    }

    /// When `local_workloads_enabled = false` (control-plane profile), the
    /// policy flag is `false` regardless of whether a Docker socket exists.
    #[test]
    fn control_plane_policy_flag_is_false() {
        use sea_orm::DatabaseBackend;
        use sea_orm::MockDatabase;

        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let enc = Arc::new(EncryptionService::new(&"0".repeat(64)).unwrap());
        let dns = Arc::new(temps_dns::DnsRegistry::new(db.clone()));
        // Use a disabled handle — that is the normal control-plane state, but
        // the policy flag is what gates local provisioning, not the handle.
        let handle = Arc::new(DockerHandle::disabled(
            temps_core::PROFILE_CONTROL_PLANE,
            "control-plane profile",
        ));

        let manager = ExternalServiceManager::new_with_handle(
            db, enc, handle, false, // <-- the policy says no local workloads
            dns,
        );

        assert!(
            !manager.local_workloads_enabled(),
            "control-plane policy must report local_workloads_enabled = false"
        );
    }

    /// `LocalWorkloadsDisabled` carries the service name in its error text so
    /// an operator reading the 409 response knows which service was rejected.
    #[test]
    fn local_workloads_disabled_error_includes_service_name() {
        let err = ExternalServiceError::LocalWorkloadsDisabled {
            name: "my-postgres".to_string(),
        };
        assert!(
            err.to_string().contains("my-postgres"),
            "error must include the service name: {err}"
        );
        assert!(
            err.to_string().contains("control-plane"),
            "error must mention the profile: {err}"
        );
        assert!(
            err.to_string().contains("temps join"),
            "error must mention the remedy: {err}"
        );
    }

    /// Full-profile managers report `local_workloads_enabled = true`.
    #[test]
    fn full_profile_policy_flag_is_true() {
        use sea_orm::DatabaseBackend;
        use sea_orm::MockDatabase;

        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let enc = Arc::new(EncryptionService::new(&"0".repeat(64)).unwrap());
        let dns = Arc::new(temps_dns::DnsRegistry::new(db.clone()));
        let handle = Arc::new(DockerHandle::disabled(
            temps_core::PROFILE_CONTROL_PLANE,
            "no socket (even full-profile constructors get tested here)",
        ));

        let manager = ExternalServiceManager::new_with_handle(
            db, enc, handle, true, // full-profile
            dns,
        );

        assert!(
            manager.local_workloads_enabled(),
            "full profile must report local_workloads_enabled = true"
        );
    }
}
