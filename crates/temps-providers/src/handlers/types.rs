// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::health_monitor::ExternalServiceHealthMonitor;
use crate::{ExternalServiceManager, QueryService};

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use utoipa::{IntoParams, ToSchema};

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct SensitiveValueResponse {
    pub value: String,
}

/// What removing a cluster member, or a whole cluster, left in place.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct RemovalWithKeptVolumes {
    pub kept_volumes: Vec<KeptVolumeInfo>,
}

/// A data volume Temps did not remove and no longer keeps track of.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct KeptVolumeInfo {
    #[schema(example = "postgres-orders-1_data")]
    pub volume_name: String,
    /// The worker node it is on; absent for the control plane.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_id: Option<i32>,
    /// Why it was left, and how to remove it.
    pub reason: String,
}

impl From<crate::services::KeptVolume> for KeptVolumeInfo {
    fn from(volume: crate::services::KeptVolume) -> Self {
        Self {
            reason: format!(
                "Another service has a container name that goes with this volume, so it may hold \
                 that service's data. Once you have checked that no service uses it, remove it \
                 there with `docker volume rm {}`.",
                volume.volume_name
            ),
            volume_name: volume.volume_name,
            node_id: volume.node_id,
        }
    }
}

use sea_orm::DatabaseConnection;
use temps_auth::ApiKeyService;
use temps_core::AuditLogger;

pub struct AppState {
    pub external_service_manager: Arc<ExternalServiceManager>,
    pub audit_service: Arc<dyn AuditLogger>,
    pub query_service: Arc<QueryService>,
    /// Background health monitor. Present when the server wires it during
    /// startup (single-node control plane). `None` on workers or in tests
    /// where the loop isn't running.
    pub health_monitor: Option<Arc<ExternalServiceHealthMonitor>>,
    /// Metrics store for time-series metric queries and writes.
    /// Optional — present only when the metrics subsystem is enabled in config.
    pub metrics_store: Option<Arc<dyn temps_metrics::MetricsStore>>,
    /// Worker metrics reporting status (ADR 061); `None` when the control
    /// plane runs without a metrics store.
    pub worker_metrics_status: Option<Arc<temps_metrics::WorkerMetricsStatusBoard>>,
    /// Direct DB connection for alert rule CRUD (monitoring_alert_rules table).
    pub db: Arc<DatabaseConnection>,
    /// API key service — used to provision `si_` ingest keys when metrics are
    /// enabled on a RustFS (or other OTLP-push) service.
    pub api_key_service: Arc<ApiKeyService>,
    /// Config service — used to resolve the internal URL containers push OTLP
    /// metrics to (and the console port for its default). `None` in contexts
    /// where it isn't wired (e.g. some tests).
    pub config_service: Option<Arc<temps_config::ConfigService>>,
    /// Telemetry reporter — fire-and-forget anonymous usage events.
    /// Defaults to a no-op when telemetry is not registered.
    pub telemetry: Arc<dyn temps_core::telemetry::TelemetryReporter>,
    /// Optional checker for team-based project access (human sessions only).
    pub project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
    /// Reconciles private application database networks after a service link
    /// changes. Absent when application workspaces are not installed.
    pub application_network_reconciler:
        Option<Arc<dyn temps_core::ApplicationDataNetworkReconciler>>,
    /// Imports data from external databases into managed services.
    pub data_import_service: Arc<crate::data_import::DataImportService>,
    /// Step-up verification for destructive operations (replacing a
    /// database with imported data).
    pub sensitive_action_authorizer: Arc<dyn temps_core::SensitiveActionAuthorizer>,
    /// Answers whether any notification destination exists, so the health
    /// card can say who (if anyone) a down alarm could have reached.
    pub notification_service: Arc<dyn temps_core::notifications::NotificationService>,
}

/// Test doubles for the parts of [`AppState`] handler tests rarely exercise.
#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::Arc;

    use temps_core::{
        SensitiveAction, SensitiveActionAuthorizationError, SensitiveActionAuthorizer,
        SensitiveActionDecision, SensitiveActionPrincipal,
    };

    /// Allows every sensitive action.
    pub(crate) struct AllowSensitiveActions;

    #[async_trait::async_trait]
    impl SensitiveActionAuthorizer for AllowSensitiveActions {
        async fn authorize(
            &self,
            _action: &SensitiveAction,
            _principal: &SensitiveActionPrincipal,
        ) -> Result<SensitiveActionDecision, SensitiveActionAuthorizationError> {
            Ok(SensitiveActionDecision::Allow)
        }
    }

    pub(crate) fn allow_sensitive_actions() -> Arc<dyn SensitiveActionAuthorizer> {
        Arc::new(AllowSensitiveActions)
    }

    /// A data import service with Docker disabled.
    pub(crate) fn data_import_service(
        manager: Arc<crate::services::ExternalServiceManager>,
        db: Arc<sea_orm::DatabaseConnection>,
    ) -> Arc<crate::data_import::DataImportService> {
        Arc::new(crate::data_import::DataImportService::new(
            db,
            manager,
            Arc::new(temps_core::DockerHandle::disabled(
                "control-plane",
                "handler test",
            )),
        ))
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ServiceParameter {
    pub name: String,
    pub required: bool,
    pub encrypted: bool,
    pub description: String,
    pub default_value: Option<String>,
    pub validation_pattern: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub choices: Option<Vec<String>>,
}

impl From<crate::externalsvc::ServiceParameter> for ServiceParameter {
    fn from(param: crate::externalsvc::ServiceParameter) -> Self {
        Self {
            name: param.name,
            required: param.required,
            encrypted: param.encrypted,
            description: param.description,
            default_value: param.default_value,
            validation_pattern: param.validation_pattern,
            choices: param.choices,
        }
    }
}

impl From<ServiceParameter> for crate::externalsvc::ServiceParameter {
    fn from(param: ServiceParameter) -> Self {
        Self {
            name: param.name,
            required: param.required,
            encrypted: param.encrypted,
            description: param.description,
            default_value: param.default_value,
            validation_pattern: param.validation_pattern,
            choices: param.choices,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum ServiceTypeRoute {
    Mariadb,
    Mongodb,
    Postgres,
    Redis,
    /// S3-compatible object storage (RustFS-backed by default)
    S3,
    /// Temps KV service (Redis-backed key-value store)
    Kv,
    /// Temps Blob service (RustFS-backed object storage)
    Blob,
    /// RustFS S3-compatible object storage (standalone)
    Rustfs,
    /// MinIO S3-compatible object storage (deprecated, use S3/RustFS instead)
    Minio,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum CreatableServiceTypeRoute {
    Mariadb,
    Mongodb,
    Postgres,
    Redis,
    S3,
    Kv,
    Blob,
    Rustfs,
}

impl From<CreatableServiceTypeRoute> for crate::externalsvc::ServiceType {
    fn from(service_type: CreatableServiceTypeRoute) -> Self {
        match service_type {
            CreatableServiceTypeRoute::Mariadb => Self::Mariadb,
            CreatableServiceTypeRoute::Mongodb => Self::Mongodb,
            CreatableServiceTypeRoute::Postgres => Self::Postgres,
            CreatableServiceTypeRoute::Redis => Self::Redis,
            CreatableServiceTypeRoute::S3 => Self::S3,
            CreatableServiceTypeRoute::Kv => Self::Kv,
            CreatableServiceTypeRoute::Blob => Self::Blob,
            CreatableServiceTypeRoute::Rustfs => Self::Rustfs,
        }
    }
}

/// A route segment that names no service type.
#[derive(Debug, thiserror::Error)]
#[error("Invalid service type: {service_type}")]
pub struct InvalidServiceTypeRoute {
    pub service_type: String,
}

impl ServiceTypeRoute {
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Result<Self, InvalidServiceTypeRoute> {
        match s.to_lowercase().as_str() {
            "mariadb" => Ok(ServiceTypeRoute::Mariadb),
            "mongodb" => Ok(ServiceTypeRoute::Mongodb),
            "postgres" => Ok(ServiceTypeRoute::Postgres),
            "redis" => Ok(ServiceTypeRoute::Redis),
            "s3" => Ok(ServiceTypeRoute::S3),
            "kv" => Ok(ServiceTypeRoute::Kv),
            "blob" => Ok(ServiceTypeRoute::Blob),
            "rustfs" => Ok(ServiceTypeRoute::Rustfs),
            "minio" => Ok(ServiceTypeRoute::Minio),
            _ => Err(InvalidServiceTypeRoute {
                service_type: s.to_string(),
            }),
        }
    }

    /// Returns a Vec containing all available service types
    pub fn get_all() -> Vec<ServiceTypeRoute> {
        vec![
            ServiceTypeRoute::Mariadb,
            ServiceTypeRoute::Mongodb,
            ServiceTypeRoute::Postgres,
            ServiceTypeRoute::Redis,
            ServiceTypeRoute::S3,
            ServiceTypeRoute::Kv,
            ServiceTypeRoute::Blob,
            ServiceTypeRoute::Rustfs,
        ]
    }

    /// Returns a Vec containing string representations of all available service types
    pub fn get_all_strings() -> Vec<String> {
        Self::get_all()
            .into_iter()
            .map(|st| st.to_string())
            .collect()
    }
}
impl std::fmt::Display for ServiceTypeRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServiceTypeRoute::Mariadb => write!(f, "mariadb"),
            ServiceTypeRoute::Mongodb => write!(f, "mongodb"),
            ServiceTypeRoute::Postgres => write!(f, "postgres"),
            ServiceTypeRoute::Redis => write!(f, "redis"),
            ServiceTypeRoute::S3 => write!(f, "s3"),
            ServiceTypeRoute::Kv => write!(f, "kv"),
            ServiceTypeRoute::Blob => write!(f, "blob"),
            ServiceTypeRoute::Rustfs => write!(f, "rustfs"),
            ServiceTypeRoute::Minio => write!(f, "minio"),
        }
    }
}

impl From<ServiceTypeRoute> for crate::externalsvc::ServiceType {
    #[allow(deprecated)]
    fn from(service_type: ServiceTypeRoute) -> Self {
        match service_type {
            ServiceTypeRoute::Mariadb => crate::externalsvc::ServiceType::Mariadb,
            ServiceTypeRoute::Mongodb => crate::externalsvc::ServiceType::Mongodb,
            ServiceTypeRoute::Postgres => crate::externalsvc::ServiceType::Postgres,
            ServiceTypeRoute::Redis => crate::externalsvc::ServiceType::Redis,
            ServiceTypeRoute::S3 => crate::externalsvc::ServiceType::S3,
            ServiceTypeRoute::Kv => crate::externalsvc::ServiceType::Kv,
            ServiceTypeRoute::Blob => crate::externalsvc::ServiceType::Blob,
            ServiceTypeRoute::Rustfs => crate::externalsvc::ServiceType::Rustfs,
            ServiceTypeRoute::Minio => crate::externalsvc::ServiceType::Minio,
        }
    }
}

impl From<crate::externalsvc::ServiceType> for ServiceTypeRoute {
    #[allow(deprecated)]
    fn from(service_type: crate::externalsvc::ServiceType) -> Self {
        match service_type {
            crate::externalsvc::ServiceType::Mariadb => ServiceTypeRoute::Mariadb,
            crate::externalsvc::ServiceType::Mongodb => ServiceTypeRoute::Mongodb,
            crate::externalsvc::ServiceType::Postgres => ServiceTypeRoute::Postgres,
            crate::externalsvc::ServiceType::Redis => ServiceTypeRoute::Redis,
            crate::externalsvc::ServiceType::S3 => ServiceTypeRoute::S3,
            crate::externalsvc::ServiceType::Kv => ServiceTypeRoute::Kv,
            crate::externalsvc::ServiceType::Blob => ServiceTypeRoute::Blob,
            crate::externalsvc::ServiceType::Rustfs => ServiceTypeRoute::Rustfs,
            crate::externalsvc::ServiceType::Minio => ServiceTypeRoute::Minio,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ExternalServiceInfo {
    pub id: i32,
    pub name: String,
    pub service_type: ServiceTypeRoute,
    pub version: Option<String>,
    pub status: String,
    pub connection_info: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// Node ID where the service runs. Null means control plane (local).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_id: Option<i32>,
    /// Service topology: "standalone" (single container) or "cluster" (HA multi-member).
    #[schema(example = "standalone")]
    pub topology: String,
    /// Cluster members (empty for standalone services).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<ServiceMemberInfo>,
    /// Error message from failed initialization.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// Whether metric collection is enabled for this service. The UI uses this
    /// to decide whether to poll the monitoring endpoints.
    #[serde(default)]
    pub metrics_enabled: bool,
    /// S3 source ID that this service's continuous archiving (Postgres/
    /// Timescale WAL-G `archive_command`, or MariaDB's binlog shipper)
    /// currently writes to. Null for service types with no continuous
    /// archiving concept, or a Postgres/MariaDB service that has never had
    /// one provisioned. Change it with `repoint_continuous_archive_source`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continuous_archive_s3_source_id: Option<i32>,
    /// When `continuous_archive_s3_source_id` was last set. Null alongside
    /// a non-null source id means it was set by the original provisioning
    /// flow rather than an explicit repoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continuous_archive_pinned_at: Option<String>,
    /// Startup readiness while `status` is `starting` (the container is up
    /// but the service has not yet served an authenticated request), or why
    /// initialization failed when `status` is `failed`. Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub readiness: Option<crate::readiness::ServiceReadiness>,
}

/// Public info about a cluster member.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ServiceMemberInfo {
    pub id: i32,
    /// Configured member kind. For a PostgreSQL cluster this is `monitor` or
    /// `replica`, and every data node is `replica`, including the current
    /// primary: which node is primary is runtime state, read it from
    /// `live_state`.
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_id: Option<i32>,
    pub container_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<i32>,
    pub status: String,
    pub ordinal: i32,
    /// Container's IP on the `temps-overlay` multi-host network. Populated
    /// by the lifecycle hook (ADR-011 Phase 3); `None` on single-host
    /// clusters where the overlay isn't attached.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compute_ip: Option<String>,
    /// Last-attempted phase of the async `add_cluster_member` background
    /// task (e.g. `validating`, `provisioning_container`, `done`,
    /// `failed`). `None` for members not created through that flow —
    /// the UI falls back to the `status` column for those.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provisioning_step: Option<String>,
    /// Most recent provisioning failure message, when `status='failed'`.
    /// Set by the background task so the UI can show *why* the new
    /// replica didn't come up.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provisioning_error: Option<String>,
    /// Live FSM state from the pg_auto_failover monitor (`primary`,
    /// `secondary`, `catchingup`, `report_lsn`, …). `None` when the
    /// monitor is unreachable, the service is not a cluster, or the row
    /// is the monitor itself.
    ///
    /// **The UI must render the role badge from this field**, falling
    /// back to `role` only when `live_state` is null. `role` is now
    /// config-only (`monitor` or `replica`); flipping the badge to
    /// "primary" when the monitor elects a new one used to require a
    /// reconciler that lagged ~5s behind real failovers — and during
    /// that window the UI showed two primaries. `live_state` is read
    /// directly from the monitor on every list, so it can never lag.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_state: Option<String>,
}

impl From<crate::services::ServiceMemberInfo> for ServiceMemberInfo {
    fn from(m: crate::services::ServiceMemberInfo) -> Self {
        Self {
            id: m.id,
            role: m.role,
            node_id: m.node_id,
            container_name: m.container_name,
            hostname: m.hostname,
            port: m.port,
            status: m.status,
            ordinal: m.ordinal,
            compute_ip: m.compute_ip,
            provisioning_step: m.provisioning_step,
            provisioning_error: m.provisioning_error,
            live_state: m.live_state,
        }
    }
}

/// Request body for adding a single member to a running cluster.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct AddClusterMemberRequest {
    /// Member role. Currently only `replica` is accepted at runtime —
    /// monitor is a singleton, primary is elected by pg_auto_failover.
    #[schema(example = "replica")]
    pub role: String,
    /// Target worker node ID. Omit or null to run on the control plane.
    #[serde(default)]
    pub node_id: Option<i32>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct ServiceTypeInfo {
    #[schema(example = "postgres")]
    pub service_type: ServiceTypeRoute,
    #[schema(
        example = "[{\"name\": \"host\", \"required\": true, \"encrypted\": false, \"description\": \"Database host\"}]"
    )]
    pub parameters: Vec<ServiceParameter>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ProviderMetadata {
    #[schema(example = "postgres")]
    pub service_type: ServiceTypeRoute,
    #[schema(example = "PostgreSQL")]
    pub display_name: String,
    #[schema(example = "Relational database management system")]
    pub description: String,
    #[schema(example = "https://cdn.simpleicons.org/postgresql")]
    pub icon_url: String,
    #[schema(example = "#336791")]
    pub color: String,
}

impl ProviderMetadata {
    /// Providers offered by new-service creation surfaces.
    ///
    /// Deprecated providers remain in `get_all` so existing services can
    /// still resolve their metadata through `get_by_type`.
    pub fn get_creatable() -> Vec<Self> {
        Self::get_all()
            .into_iter()
            .filter(|provider| ServiceTypeRoute::get_all().contains(&provider.service_type))
            .collect()
    }

    pub fn get_all() -> Vec<Self> {
        vec![
            Self {
                service_type: ServiceTypeRoute::Mariadb,
                display_name: "MariaDB".to_string(),
                description: "Shared MariaDB server with per-project databases".to_string(),
                icon_url: "https://cdn.simpleicons.org/mariadb/003545".to_string(),
                color: "#003545".to_string(),
            },
            Self {
                service_type: ServiceTypeRoute::Mongodb,
                display_name: "MongoDB".to_string(),
                description: "NoSQL document database".to_string(),
                icon_url: "/providers/mongodb.svg".to_string(),
                color: "#47A248".to_string(),
            },
            Self {
                service_type: ServiceTypeRoute::Postgres,
                display_name: "PostgreSQL".to_string(),
                description: "Relational database management system".to_string(),
                icon_url: "/providers/postgresql.svg".to_string(),
                color: "#4169E1".to_string(),
            },
            Self {
                service_type: ServiceTypeRoute::Redis,
                display_name: "Redis".to_string(),
                description: "In-memory data structure store".to_string(),
                icon_url: "/providers/redis.svg".to_string(),
                color: "#DC382D".to_string(),
            },
            Self {
                service_type: ServiceTypeRoute::S3,
                display_name: "S3 / RustFS".to_string(),
                description: "S3-compatible object storage (RustFS)".to_string(),
                icon_url: "/providers/s3.svg".to_string(),
                color: "#C72E49".to_string(),
            },
            Self {
                service_type: ServiceTypeRoute::Minio,
                display_name: "MinIO (Deprecated)".to_string(),
                description: "S3-compatible object storage (deprecated, use S3/RustFS instead)"
                    .to_string(),
                icon_url: "/providers/s3.svg".to_string(),
                color: "#C72E49".to_string(),
            },
        ]
    }

    pub fn get_by_type(service_type: &ServiceTypeRoute) -> Option<Self> {
        let metadata = Self::get_all()
            .into_iter()
            .find(|p| &p.service_type == service_type);
        if metadata.is_some() {
            return metadata;
        }

        match service_type {
            ServiceTypeRoute::Rustfs => Some(Self {
                service_type: ServiceTypeRoute::Rustfs,
                display_name: "RustFS".to_string(),
                description: "High-performance S3-compatible object storage".to_string(),
                icon_url: "/providers/s3.svg".to_string(),
                color: "#C72E49".to_string(),
            }),
            ServiceTypeRoute::Kv => Some(Self {
                service_type: ServiceTypeRoute::Kv,
                display_name: "KV Store".to_string(),
                description: "Managed key-value storage backed by Redis".to_string(),
                icon_url: "/providers/redis.svg".to_string(),
                color: "#DC382D".to_string(),
            }),
            ServiceTypeRoute::Blob => Some(Self {
                service_type: ServiceTypeRoute::Blob,
                display_name: "Blob Storage".to_string(),
                description: "Managed S3-compatible object storage backed by RustFS".to_string(),
                icon_url: "/providers/s3.svg".to_string(),
                color: "#C72E49".to_string(),
            }),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CreatableServiceTypeRoute, CreateExternalServiceRequest, ProviderMetadata, ServiceTypeRoute,
    };

    #[test]
    fn down_alert_without_alarm_or_destination_claims_nothing() {
        let now = chrono::Utc::now();
        let alert = super::ServiceDownAlertResponse::new(None, "critical", Some(0), now);
        assert_eq!(alert.alarm_id, None);
        assert_eq!(alert.alarm_fired_at, None);
        assert_eq!(alert.alert_severity, "critical");
        assert_eq!(alert.notification_destinations, Some(0));
        assert_eq!(alert.notification_setup_path, "/settings/notifications/new");
    }

    #[test]
    fn down_alert_reports_alarm_and_only_an_active_silence() {
        let now = chrono::Utc::now();
        let mut alarm = crate::services::ServiceDownAlarm {
            alarm_id: 42,
            status: "firing".to_string(),
            fired_at: now - chrono::Duration::minutes(5),
            silenced_until: Some(now + chrono::Duration::hours(1)),
        };
        let alert = super::ServiceDownAlertResponse::new(Some(&alarm), "critical", Some(2), now);
        assert_eq!(alert.notification_destinations, Some(2));
        assert_eq!(alert.alarm_id, Some(42));
        assert_eq!(alert.alarm_status.as_deref(), Some("firing"));
        assert!(alert
            .alarm_fired_at
            .as_deref()
            .is_some_and(|t| t.ends_with('Z')));
        assert!(alert
            .silenced_until
            .as_deref()
            .is_some_and(|t| t.ends_with('Z')));

        alarm.silenced_until = Some(now - chrono::Duration::minutes(1));
        let expired = super::ServiceDownAlertResponse::new(Some(&alarm), "critical", None, now);
        assert_eq!(
            expired.notification_destinations, None,
            "unknown stays unknown"
        );
        assert_eq!(
            expired.silenced_until, None,
            "an expired silence is not reported"
        );
    }

    #[test]
    fn deprecated_minio_is_not_advertised_for_creation() {
        assert!(!ServiceTypeRoute::get_all().contains(&ServiceTypeRoute::Minio));
        assert!(ProviderMetadata::get_creatable()
            .iter()
            .all(|provider| provider.service_type != ServiceTypeRoute::Minio));
    }

    #[test]
    fn deprecated_minio_still_parses_and_has_metadata_for_existing_services() {
        assert_eq!(
            ServiceTypeRoute::from_str("minio").expect("legacy MinIO type should remain readable"),
            ServiceTypeRoute::Minio
        );
        assert!(ProviderMetadata::get_by_type(&ServiceTypeRoute::Minio).is_some());
    }

    #[test]
    fn managed_service_aliases_have_detail_metadata_without_duplicate_cards() {
        let creatable = ProviderMetadata::get_creatable();

        for service_type in [
            ServiceTypeRoute::Kv,
            ServiceTypeRoute::Blob,
            ServiceTypeRoute::Rustfs,
        ] {
            let metadata = ProviderMetadata::get_by_type(&service_type)
                .expect("managed service alias should have detail metadata");
            assert_eq!(metadata.service_type, service_type);
            assert!(creatable
                .iter()
                .all(|provider| provider.service_type != service_type));
        }
    }

    #[test]
    fn deprecated_minio_is_rejected_by_creation_request_type() {
        assert!(serde_json::from_str::<CreatableServiceTypeRoute>("\"minio\"").is_err());
        assert_eq!(
            serde_json::from_str::<CreatableServiceTypeRoute>("\"s3\"")
                .expect("S3 should remain creatable"),
            CreatableServiceTypeRoute::S3
        );
    }

    #[test]
    fn create_service_project_link_is_optional_and_deserializes_when_selected() {
        let unlinked: CreateExternalServiceRequest = serde_json::from_value(serde_json::json!({
            "name": "standalone-db",
            "service_type": "postgres",
            "version": "18",
            "parameters": {}
        }))
        .expect("project selection should remain optional");
        assert_eq!(unlinked.project_id, None);

        let linked: CreateExternalServiceRequest = serde_json::from_value(serde_json::json!({
            "name": "project-db",
            "service_type": "postgres",
            "version": "18",
            "parameters": {},
            "project_id": 42
        }))
        .expect("a project selection should deserialize");
        assert_eq!(linked.project_id, Some(42));
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ExternalServiceDetails {
    pub service: ExternalServiceInfo,
    pub parameter_schema: Option<serde_json::Value>,
    pub current_parameters: Option<HashMap<String, String>>,
    /// Parameter names whose values are masked in `current_parameters` and
    /// may be fetched only through the audited reveal endpoint.
    pub sensitive_parameters: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct CreateExternalServiceRequest {
    pub name: String,
    pub service_type: CreatableServiceTypeRoute,
    pub version: Option<String>,
    /// Service-type-specific configuration. Read
    /// `GET /external-services/types/{service_type}/parameters` before creating
    /// a service and provide every field its schema marks as required. Secret
    /// values that the schema describes as auto-generated may be omitted.
    pub parameters: HashMap<String, serde_json::Value>,
    /// Optionally link the new service to this project as part of the same
    /// request. The caller must have write access to the target project. If
    /// linking fails, Temps removes the newly created service so callers do
    /// not have to recover an ambiguous half-created resource.
    #[serde(default)]
    pub project_id: Option<i32>,
    /// Target node ID for the service. Omit or null to run on the control plane.
    #[serde(default)]
    pub node_id: Option<i32>,
    /// Service topology: "standalone" (default) or "cluster" (HA multi-member).
    #[serde(default = "default_topology")]
    #[schema(example = "standalone")]
    pub topology: String,
    /// Cluster member specifications for topology "cluster". Optional: when
    /// omitted the cluster gets a monitor, a primary and a replica, all on the
    /// control plane (one host, so it survives a member failing, not the host
    /// failing). When given it must hold exactly one `monitor` and at least
    /// one `primary` or `replica`; set `node_id` to spread members across
    /// worker nodes.
    #[serde(default)]
    pub members: Vec<ClusterMemberRequest>,
}

fn default_topology() -> String {
    "standalone".to_string()
}

/// Request spec for a single cluster member.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ClusterMemberRequest {
    /// Service-type-specific role (e.g., "monitor", "primary", "replica")
    #[schema(example = "primary")]
    pub role: String,
    /// Target worker node ID. Omit or null to run on the control plane.
    #[serde(default)]
    pub node_id: Option<i32>,
}

/// Request body for retrying a failed cluster initialization.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct RetryClusterRequest {
    /// Cluster member specifications (same format as create).
    /// If omitted, the cluster gets the members recorded for its failed
    /// attempt. When it failed before any were recorded, it gets the members
    /// that its creation or last retry asked for. Only when neither is known
    /// is the default monitor + primary + replica layout used, on the control
    /// plane.
    #[serde(default)]
    pub members: Vec<ClusterMemberRequest>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UpdateExternalServiceRequest {
    pub parameters: HashMap<String, serde_json::Value>,
    /// Docker image to use for the service (e.g., "gotempsh/postgres-walg:18-bookworm", "timescale/timescaledb-ha:pg18")
    /// On the control plane, the container is recreated with the new image and keeps its data; the
    /// change is refused when it would not. On a worker node Temps does not replace a container that
    /// exists: an image other than the one it runs is refused with a 409 and nothing is changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docker_image: Option<String>,
}

/// Deliberately, explicitly move where a service's continuous archiving
/// process (Postgres/Timescale WAL-G, MariaDB's binlog shipper) points. See
/// `ExternalServiceManager::repoint_continuous_archive_source` for why this is a
/// dedicated, guarded operation rather than something a schedule change
/// does implicitly.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct RepointContinuousArchiveSourceRequest {
    /// The S3 source continuous archiving should point at from now on.
    pub new_s3_source_id: i32,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ContinuousArchiveSourceResponse {
    pub service_id: i32,
    pub continuous_archive_s3_source_id: i32,
    pub continuous_archive_pinned_at: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UpgradeExternalServiceRequest {
    /// Docker image to upgrade to (e.g., "gotempsh/postgres-walg:18-bookworm")
    /// This will trigger pg_upgrade for PostgreSQL or equivalent upgrade procedures for other services
    #[schema(example = "gotempsh/postgres-walg:18-bookworm")]
    pub docker_image: String,
}

/// Query for `GET /external-services/types/{service_type}/parameters`.
#[derive(Debug, Default, Deserialize, IntoParams)]
pub struct ServiceTypeParametersQuery {
    /// Managed S3 storage engine to describe (`rustfs` or `garage`). Defaults
    /// to `rustfs`; ignored for service types without backends.
    #[param(example = "garage")]
    pub backend: Option<String>,
}

/// Copy every bucket of another managed S3 service into this one.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct MigrateS3ServiceRequest {
    /// Managed S3 service to copy from (RustFS or Garage). It is only read.
    #[schema(example = 12)]
    pub source_service_id: i32,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct LinkServiceRequest {
    pub project_id: i32,
    /// How deployments linked through this service select a logical database.
    #[serde(default)]
    pub database_provisioning_mode: crate::services::DatabaseProvisioningMode,
    /// Exact database name used when `database_provisioning_mode` is `custom`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_database_name: Option<String>,
    /// Extra names for injected variables: app name → injected name, such as
    /// `{"DATABASE_URL": "POSTGRES_URL"}`. The link injects both.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub env_aliases: std::collections::BTreeMap<String, String>,
}

/// Available Docker container that can be imported as a service
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AvailableContainerInfo {
    /// Container ID or name
    #[schema(example = "abc123def456")]
    pub container_id: String,
    /// Container display name
    #[schema(example = "my-postgres")]
    pub container_name: String,
    /// Docker image name (e.g., "gotempsh/postgres-walg:18-bookworm")
    #[schema(example = "gotempsh/postgres-walg:18-bookworm")]
    pub image: String,
    /// Extracted version from image
    #[schema(example = "18")]
    pub version: String,
    /// Service type this container represents
    pub service_type: ServiceTypeRoute,
    /// Whether the container is currently running
    #[schema(example = true)]
    pub is_running: bool,
    /// Exposed ports (e.g., [5432] for PostgreSQL, [6379] for Redis)
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exposed_ports: Vec<u16>,
}

/// Request to import a Docker container as a managed service
#[derive(Debug, Deserialize, ToSchema)]
pub struct ImportExternalServiceRequest {
    /// Name to register the service as in Temps
    #[schema(example = "production-database")]
    pub name: String,
    /// Service type
    pub service_type: ServiceTypeRoute,
    /// Optional version override
    pub version: Option<String>,
    /// Service configuration parameters
    pub parameters: HashMap<String, serde_json::Value>,
    /// Container ID or name to import
    #[schema(example = "abc123def456")]
    pub container_id: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ProjectInfo {
    pub id: i32,
    pub slug: String,
    #[schema(example = "2025-10-12T12:15:47.609192Z")]
    pub created_at: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ProjectServiceInfo {
    pub id: i32,
    pub project: ProjectInfo,
    pub service: ExternalServiceInfo,
    pub database_provisioning_mode: crate::services::DatabaseProvisioningMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_database_name: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ServiceHealthStatusEntryResponse {
    pub service_id: i32,
    /// "operational" | "degraded" | "down". `null` when the service has not
    /// been probed yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = "operational")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_checked_at: Option<String>,
    pub consecutive_failures: i32,
}

impl From<crate::services::ServiceHealthStatusEntry> for ServiceHealthStatusEntryResponse {
    fn from(e: crate::services::ServiceHealthStatusEntry) -> Self {
        Self {
            service_id: e.service_id,
            status: e.status,
            last_checked_at: e.last_checked_at,
            consecutive_failures: e.consecutive_failures,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ServiceHealthStatusBatchResponse {
    pub statuses: Vec<ServiceHealthStatusEntryResponse>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct HealthCheckEntryResponse {
    /// ISO 8601 timestamp of when the probe ran.
    #[schema(example = "2026-04-22T11:30:00Z")]
    pub checked_at: String,
    /// "operational" | "degraded" | "down"
    #[schema(example = "operational")]
    pub status: String,
    /// TCP connect latency in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_time_ms: Option<i32>,
    /// Present only when the probe failed or was degraded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ServiceHealthResponse {
    pub service_id: i32,
    /// Current health. `null` if the service has not been probed yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = "operational")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_checked_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Consecutive failed probes. Alert fires at 3.
    pub consecutive_failures: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_time_ms: Option<i32>,
    /// Uptime percentage over the last 24 hours (0.0 — 100.0).
    /// `null` when there is not enough history.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uptime_24h_percent: Option<f64>,
    /// Most recent checks, newest-first (capped at `limit`).
    pub recent_checks: Vec<HealthCheckEntryResponse>,
    /// What happened after the failure streak reached the alert threshold.
    /// `null` while the service is below it. Notification *delivery* is not
    /// tracked per alarm, so this never claims that anyone was notified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub down_alert: Option<ServiceDownAlertResponse>,
}

/// Alerting state for a service whose health checks keep failing.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq)]
pub struct ServiceDownAlertResponse {
    /// The open down alarm, or `null` if none was raised (e.g. the alarm
    /// could not be recorded, or it was resolved while checks still fail).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alarm_id: Option<i32>,
    /// `firing` or `acknowledged`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alarm_status: Option<String>,
    /// ISO 8601 time the alarm fired.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alarm_fired_at: Option<String>,
    /// ISO 8601 time until which the alarm's notifications are muted, when
    /// that time is still in the future.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub silenced_until: Option<String>,
    /// Severity the down alarm is raised at (e.g. `critical`).
    pub alert_severity: String,
    /// How many notification destinations *currently* receive alerts of
    /// `alert_severity`: enabled providers on enabled routes covering it,
    /// plus Temps Cloud. This is today's configuration, not a record of who
    /// received this alarm — Temps does not track per-alarm delivery.
    /// `null` when it could not be determined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notification_destinations: Option<u32>,
    /// Console path where notification destinations are configured.
    pub notification_setup_path: String,
}

impl ServiceDownAlertResponse {
    pub const NOTIFICATION_SETUP_PATH: &'static str = "/settings/notifications/new";

    pub fn new(
        alarm: Option<&crate::services::ServiceDownAlarm>,
        alert_severity: &str,
        notification_destinations: Option<usize>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Self {
        Self {
            alarm_id: alarm.map(|a| a.alarm_id),
            alarm_status: alarm.map(|a| a.status.clone()),
            alarm_fired_at: alarm.map(|a| {
                a.fired_at
                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
            }),
            silenced_until: alarm
                .and_then(|a| a.silenced_until)
                .filter(|until| *until > now)
                .map(|until| until.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
            alert_severity: alert_severity.to_string(),
            notification_destinations: notification_destinations
                .map(|count| u32::try_from(count).unwrap_or(u32::MAX)),
            notification_setup_path: Self::NOTIFICATION_SETUP_PATH.to_string(),
        }
    }
}

impl From<crate::services::ServiceHealthSnapshot> for ServiceHealthResponse {
    fn from(snap: crate::services::ServiceHealthSnapshot) -> Self {
        Self {
            service_id: snap.service_id,
            status: snap.status,
            last_checked_at: snap.last_checked_at,
            last_error: snap.last_error,
            consecutive_failures: snap.consecutive_failures,
            response_time_ms: snap.response_time_ms,
            uptime_24h_percent: snap.uptime_24h_percent,
            recent_checks: snap
                .recent_checks
                .into_iter()
                .map(|e| HealthCheckEntryResponse {
                    checked_at: e.checked_at,
                    status: e.status,
                    response_time_ms: e.response_time_ms,
                    error_message: e.error_message,
                })
                .collect(),
            down_alert: None,
        }
    }
}

/// Live connection variables for a service in one environment.
///
/// Every value is plaintext — this is the response of the audited issuance
/// endpoint, not of the masked bulk read. Callers must treat it as a
/// credential: do not log it, do not cache it, do not put it in an error.
#[derive(Serialize, Deserialize, ToSchema)]
pub struct RuntimeCredentialsResponse {
    /// Connection variables, e.g. `POSTGRES_URL`, `POSTGRES_PASSWORD`.
    pub variables: std::collections::HashMap<String, String>,
}

/// Debug prints names only. A `{:?}` of a credential response in a log line
/// would defeat the point of the endpoint being audited.
impl std::fmt::Debug for RuntimeCredentialsResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut names: Vec<&String> = self.variables.keys().collect();
        names.sort();
        write!(f, "RuntimeCredentialsResponse {{ variables: {names:?} }}")
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct EnvironmentVariableInfo {
    pub name: String,
    pub value: String,
    /// Whether this variable contains sensitive data (passwords, keys, tokens)
    #[schema(example = false)]
    pub sensitive: bool,
}

/// One row in the cluster Members table — see `GET /external-services/{id}/cluster-health`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ClusterMemberHealthResponse {
    pub nodename: String,
    pub nodehost: String,
    pub nodeport: i32,
    /// What the node *last told the monitor* it was. Stale during outages.
    pub reported_state: String,
    /// What the monitor *wants* the node to be. Differs from
    /// `reported_state` mid-transition (failover, demotion, etc.).
    pub goal_state: String,
    /// pg_auto_failover liveness signal: `1` healthy, `0` unknown
    /// (no recent report), `-1` unhealthy.
    pub health: i32,
    /// Wall-clock seconds since the node last reported in.
    pub seconds_since_report: i64,
    pub candidate_priority: i32,
    pub replication_quorum: bool,
    /// `sync` / `quorum` / `async` for secondaries; `null` for the primary.
    pub sync_state: Option<String>,
    /// `replay_lag` from `pg_stat_replication`, in milliseconds.
    pub replay_lag_ms: Option<i64>,
}

impl From<crate::services::ClusterMemberHealth> for ClusterMemberHealthResponse {
    fn from(m: crate::services::ClusterMemberHealth) -> Self {
        Self {
            nodename: m.nodename,
            nodehost: m.nodehost,
            nodeport: m.nodeport,
            reported_state: m.reported_state,
            goal_state: m.goal_state,
            health: m.health,
            seconds_since_report: m.seconds_since_report,
            candidate_priority: m.candidate_priority,
            replication_quorum: m.replication_quorum,
            sync_state: m.sync_state,
            replay_lag_ms: m.replay_lag_ms,
        }
    }
}

/// Response body for `GET /external-services/{id}/cluster-health`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ClusterHealthReportResponse {
    /// ISO-8601 wall-clock when the report was generated.
    #[schema(example = "2025-10-12T12:15:47.609192Z")]
    pub checked_at: String,
    /// Round-trip to query the monitor (ms).
    pub monitor_response_ms: i64,
    pub members: Vec<ClusterMemberHealthResponse>,
    /// Set when the monitor itself was unreachable. UI shows a banner.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monitor_error: Option<String>,
    /// Whether a standby could take over if the primary failed now. A new
    /// cluster accepts SQL before its first standby is `secondary`; until
    /// then this is `not_protected`.
    pub protection: ClusterProtectionResponse,
    /// The cluster's last planned switchover (Promote), while this process
    /// remembers it: its phase and what it left the old primary as.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switchover: Option<crate::services::SwitchoverStatus>,
    /// Members Temps made read-only because the failover monitor is demoting
    /// them while they still reported a writable state, so they could take
    /// no write the new primary would lose.
    #[serde(default)]
    pub fenced_members: Vec<crate::services::FencedMemberStatus>,
}

/// Failover protection of a cluster, part of [`ClusterHealthReportResponse`].
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ClusterProtectionResponse {
    /// `protected` once a healthy, promotable standby is `secondary`;
    /// `not_protected` while none is (none configured, the first one still
    /// copying the primary, or all unhealthy); `unknown` when the monitor
    /// could not be read.
    pub state: crate::services::ClusterProtectionState,
    /// Names the protecting standby, or what is missing.
    #[schema(
        example = "Not yet protected: standby postgres-app-ha-2 (catchingup) is still copying or catching up with the primary. The cluster accepts writes, but cannot fail over until a standby reaches secondary"
    )]
    pub detail: String,
}

impl From<crate::services::ClusterHealthReport> for ClusterHealthReportResponse {
    fn from(r: crate::services::ClusterHealthReport) -> Self {
        let protection = r.protection();
        Self {
            checked_at: r.checked_at.to_rfc3339(),
            monitor_response_ms: r.monitor_response_ms,
            members: r.members.into_iter().map(Into::into).collect(),
            monitor_error: r.monitor_error,
            protection: ClusterProtectionResponse {
                state: protection.state,
                detail: protection.detail,
            },
            switchover: None,
            fenced_members: Vec::new(),
        }
    }
}

/// Notification service stand-in for handler tests: reports a fixed
/// configuration state and drops everything sent to it.
#[cfg(test)]
pub(crate) struct StaticNotificationService {
    /// Destinations reported for every severity; `None` = cannot tell.
    pub destinations: Option<usize>,
}

#[cfg(test)]
#[async_trait::async_trait]
impl temps_core::notifications::NotificationService for StaticNotificationService {
    async fn send_email(
        &self,
        _message: temps_core::notifications::EmailMessage,
    ) -> Result<(), temps_core::notifications::NotificationError> {
        Ok(())
    }

    async fn send_notification(
        &self,
        _notification: temps_core::notifications::NotificationData,
    ) -> Result<(), temps_core::notifications::NotificationError> {
        Ok(())
    }

    async fn is_configured(&self) -> Result<bool, temps_core::notifications::NotificationError> {
        Ok(self.destinations.unwrap_or(0) > 0)
    }

    async fn destination_count(
        &self,
        _severity: &str,
        _scope: &temps_core::notifications::NotificationScope,
    ) -> Result<Option<usize>, temps_core::notifications::NotificationError> {
        Ok(self.destinations)
    }
}
