// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

pub use temps_providers_core::externalsvc::*;
pub use temps_providers_mariadb::mariadb;
pub use temps_providers_mariadb::mariadb_binlog_health;
pub use temps_providers_mongodb::mongodb;
pub use temps_providers_postgres::dump_filter as postgres_dump_filter;
pub use temps_providers_postgres::postgres;
pub use temps_providers_postgres::postgres_cluster;
pub use temps_providers_postgres::postgres_upgrade;
pub use temps_providers_postgres::postgres_wal_health;
pub use temps_providers_redis::redis;
pub use temps_providers_s3::garage;
pub use temps_providers_s3::rc_client;
pub use temps_providers_s3::rustfs;
pub use temps_providers_s3::s3;
pub use temps_service_protocol::PublishedReach;

use self::error::Result;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;

pub mod mariadb_node;
pub mod mongodb_backup;
pub mod postgres_cluster_walg_backup;
pub mod postgres_cluster_walg_restore;
pub mod postgres_role_reconciler;
pub mod postgres_switchover;
pub mod postgres_walg_backup;
pub mod postgres_walg_restore;
pub mod redis_node;
pub mod worker_data;

#[cfg(test)]
mod runtime_provisioning_tests {
    use super::{
        exact_named_container, is_container_not_found, missing_required_probe_credential,
        resolve_managed_probe_target, resolve_runtime_target, sanitize_probe_result,
        set_runtime_container_name, validate_managed_probe_target, validate_runtime_target,
        HealthProbeResult, RuntimeProvisioningError, ServiceConfig, ServiceHealthProbeError,
        ServiceType,
    };

    #[test]
    fn exact_container_filter_does_not_match_a_sibling_or_regex_metacharacters() {
        let filter =
            regex::Regex::new(&super::exact_container_name_filter("/postgres-app.db")).unwrap();
        assert!(filter.is_match("/postgres-app.db"));
        assert!(!filter.is_match("/postgres-app.db-sibling"));
        assert!(!filter.is_match("/postgres-appXdb"));
    }

    #[test]
    fn docker_substring_name_match_is_not_treated_as_the_requested_container() {
        let sibling = bollard::models::ContainerSummary {
            id: Some("sibling-id".to_string()),
            names: Some(vec!["/redis-cache-replica".to_string()]),
            ..Default::default()
        };
        let exact = bollard::models::ContainerSummary {
            id: Some("exact-id".to_string()),
            names: Some(vec!["/redis-cache".to_string()]),
            ..Default::default()
        };

        assert!(exact_named_container(std::slice::from_ref(&sibling), "redis-cache").is_none());
        assert_eq!(
            exact_named_container(&[sibling, exact], "redis-cache")
                .and_then(|container| container.id.as_deref()),
            Some("exact-id")
        );
    }

    #[test]
    fn only_docker_404_means_container_absent() {
        let not_found = bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            message: "No such container".to_string(),
        };
        let daemon_failure = bollard::errors::Error::DockerResponseServerError {
            status_code: 500,
            message: "daemon unavailable".to_string(),
        };

        assert!(is_container_not_found(&not_found));
        assert!(!is_container_not_found(&daemon_failure));
        assert!(!is_container_not_found(
            &bollard::errors::Error::RequestTimeoutError
        ));
    }

    #[test]
    fn health_probe_rejects_non_loopback_managed_target() {
        let config = ServiceConfig {
            name: "orders-db".to_string(),
            service_type: ServiceType::Postgres,
            version: None,
            parameters: serde_json::json!({"host": "169.254.169.254", "port": "5432"}),
        };

        assert!(matches!(
            validate_managed_probe_target(&config),
            Err(ServiceHealthProbeError::UnsafeTarget { .. })
        ));
    }

    fn redis_config(parameters: serde_json::Value) -> ServiceConfig {
        ServiceConfig {
            name: "orders-cache".to_string(),
            service_type: ServiceType::Redis,
            version: None,
            parameters,
        }
    }

    /// A worker that joined with a private address publishes service ports
    /// there only. Its probe must connect to that address, and the address
    /// the node chose itself must not trip the loopback check meant for the
    /// caller-supplied host.
    #[test]
    fn health_probe_targets_the_owning_node_published_address() {
        let published: std::net::IpAddr = "10.42.0.22".parse().unwrap();
        for host in ["localhost", "127.0.0.1", "::1", "[::1]"] {
            let mut config = redis_config(serde_json::json!({"host": host, "port": "6379"}));
            resolve_managed_probe_target(&mut config, Some(published))
                .unwrap_or_else(|error| panic!("host {host} should probe the node: {error}"));
            assert_eq!(config.parameters["host"], "10.42.0.22", "host {host}");
        }

        // No host at all means the provider default, localhost.
        let mut config = redis_config(serde_json::json!({"port": "6379"}));
        resolve_managed_probe_target(&mut config, Some(published)).unwrap();
        assert_eq!(config.parameters["host"], "10.42.0.22");
    }

    #[test]
    fn health_probe_keeps_loopback_when_the_node_publishes_on_loopback_or_all_interfaces() {
        for published in [None, Some("127.0.0.1"), Some("0.0.0.0"), Some("::")] {
            let mut config = redis_config(serde_json::json!({"host": "localhost", "port": "6379"}));
            resolve_managed_probe_target(&mut config, published.map(|ip| ip.parse().unwrap()))
                .unwrap();
            assert_eq!(
                config.parameters["host"], "localhost",
                "published {published:?}"
            );
        }
    }

    /// The rewrite must never launder a caller-supplied host: anything that
    /// is not loopback is rejected before the node's address is substituted.
    #[test]
    fn health_probe_still_rejects_caller_supplied_non_loopback_hosts() {
        let published: std::net::IpAddr = "10.42.0.22".parse().unwrap();
        for host in [
            "169.254.169.254",
            "db.example.com",
            "10.42.0.22",
            "10.42.0.99",
        ] {
            let mut config = redis_config(serde_json::json!({"host": host, "port": "6379"}));
            assert!(
                matches!(
                    resolve_managed_probe_target(&mut config, Some(published)),
                    Err(ServiceHealthProbeError::UnsafeTarget { host: ref rejected }) if rejected == host
                ),
                "host {host} must be rejected"
            );
            assert_eq!(
                config.parameters["host"], host,
                "rejected host is untouched"
            );
        }
    }

    #[test]
    fn runtime_provisioning_rejects_non_loopback_managed_target() {
        let config = ServiceConfig {
            name: "orders-db".to_string(),
            service_type: ServiceType::Postgres,
            version: None,
            parameters: serde_json::json!({"host": "169.254.169.254", "port": "5432"}),
        };

        assert!(matches!(
            validate_runtime_target(&config),
            Err(RuntimeProvisioningError::UnsafeTarget { .. })
        ));
    }

    fn postgres_config(parameters: serde_json::Value) -> ServiceConfig {
        ServiceConfig {
            name: "orders-db".to_string(),
            service_type: ServiceType::Postgres,
            version: None,
            parameters,
        }
    }

    /// Provisioning a project's database on a worker connected to
    /// `localhost:<port>` and timed out: the node publishes the port on its
    /// bind address only. It now connects where the health and WAL probes
    /// do.
    #[test]
    fn runtime_provisioning_connects_to_the_node_published_address() {
        let published: std::net::IpAddr = "10.42.0.22".parse().unwrap();
        for host in ["localhost", "127.0.0.1", "::1", "[::1]"] {
            let mut config = postgres_config(serde_json::json!({"host": host, "port": "5561"}));
            resolve_runtime_target(&mut config, Some(published))
                .unwrap_or_else(|error| panic!("host {host} should provision: {error}"));
            assert_eq!(config.parameters["host"], "10.42.0.22", "host {host}");
            assert_eq!(config.parameters["port"], "5561", "the port is kept");
        }

        // Same rewrite as the probe, so the two never disagree on a target.
        let mut probed = postgres_config(serde_json::json!({"host": "localhost", "port": "5561"}));
        resolve_managed_probe_target(&mut probed, Some(published)).unwrap();
        let mut provisioned =
            postgres_config(serde_json::json!({"host": "localhost", "port": "5561"}));
        resolve_runtime_target(&mut provisioned, Some(published)).unwrap();
        assert_eq!(probed.parameters, provisioned.parameters);
    }

    #[test]
    fn runtime_provisioning_keeps_loopback_when_the_node_publishes_there() {
        for published in [None, Some("127.0.0.1"), Some("0.0.0.0"), Some("::")] {
            let mut config =
                postgres_config(serde_json::json!({"host": "localhost", "port": "5561"}));
            resolve_runtime_target(&mut config, published.map(|ip| ip.parse().unwrap())).unwrap();
            assert_eq!(
                config.parameters["host"], "localhost",
                "published {published:?}"
            );
        }
    }

    /// The node's address replaces only a loopback host; any other stored
    /// host is still refused and left as it was.
    #[test]
    fn runtime_provisioning_still_rejects_non_loopback_hosts() {
        let published: std::net::IpAddr = "10.42.0.22".parse().unwrap();
        for host in ["169.254.169.254", "db.example.com", "10.42.0.22"] {
            let mut config = postgres_config(serde_json::json!({"host": host, "port": "5561"}));
            assert!(
                matches!(
                    resolve_runtime_target(&mut config, Some(published)),
                    Err(RuntimeProvisioningError::UnsafeTarget { host: ref rejected }) if rejected == host
                ),
                "host {host} must be rejected"
            );
            assert_eq!(
                config.parameters["host"], host,
                "rejected host is untouched"
            );
        }
    }

    #[test]
    fn adopted_container_name_is_injected_before_provider_initialization() {
        let mut config = ServiceConfig {
            name: "orders-db".to_string(),
            service_type: ServiceType::Postgres,
            version: None,
            parameters: serde_json::json!({"host": "localhost", "port": "5432"}),
        };

        set_runtime_container_name(&mut config, "postgres-orders-db")
            .expect("object parameters should accept the canonical container name");

        assert_eq!(
            config.parameters["container_name"],
            serde_json::Value::String("postgres-orders-db".to_string())
        );
    }

    #[test]
    fn health_probe_redacts_secrets_and_bounds_errors() {
        let secret = "credential-that-must-not-leave-the-agent";
        let mut result =
            HealthProbeResult::down(format!("auth failed for {secret} {}", "x".repeat(3_000)));

        sanitize_probe_result(&mut result, &[secret.to_string()]);

        let message = result.error_message.as_deref().unwrap_or_default();
        assert!(!message.contains(secret));
        assert!(message.contains("[REDACTED]"));
        assert!(message.len() <= 2_051);
    }

    #[test]
    fn existing_service_probes_never_generate_missing_credentials() {
        let postgres = ServiceConfig {
            name: "orders-db".to_string(),
            service_type: ServiceType::Postgres,
            version: None,
            parameters: serde_json::json!({"host": "localhost", "port": "5432"}),
        };
        let mariadb = ServiceConfig {
            name: "orders-maria".to_string(),
            service_type: ServiceType::Mariadb,
            version: None,
            parameters: serde_json::json!({"host": "localhost", "port": "3306"}),
        };
        let redis = ServiceConfig {
            name: "orders-cache".to_string(),
            service_type: ServiceType::Redis,
            version: None,
            parameters: serde_json::json!({"host": "localhost", "port": "6379"}),
        };

        assert_eq!(
            missing_required_probe_credential(&postgres),
            Some("password")
        );
        assert_eq!(
            missing_required_probe_credential(&mariadb),
            Some("root_password")
        );
        assert_eq!(missing_required_probe_credential(&redis), None);
    }
}

#[cfg(test)]
mod engine_naming_tests {
    use super::{mariadb, mongodb, postgres, redis, rustfs, s3};

    /// Pins the Docker names each engine derives from a service name. A
    /// restore into a new service checks these for leftovers before it
    /// provisions, and cancelling removes them: a silent rename here would
    /// make that check miss real data and the teardown remove the wrong
    /// objects.
    #[test]
    fn engine_docker_resource_names_are_stable() {
        assert_eq!(postgres::postgres_container_name("copy"), "postgres-copy");
        assert_eq!(
            postgres::postgres_volume_names("copy"),
            ["postgres-copy_data"]
        );
        assert_eq!(mariadb::mariadb_container_name("copy"), "mariadb-copy");
        assert_eq!(mariadb::mariadb_volume_names("copy"), ["mariadb_data_copy"]);
        assert_eq!(
            mongodb::mongodb_container_name("copy"),
            "temps-mongodb-copy"
        );
        assert_eq!(
            mongodb::mongodb_volume_names("copy"),
            ["temps-mongodb-copy-data"]
        );
        assert_eq!(s3::minio_container_name("copy"), "minio-copy");
        assert_eq!(s3::minio_volume_names("copy"), ["minio_copy_data"]);
        assert_eq!(redis::redis_container_name("copy"), "redis-copy");
        assert_eq!(redis::redis_volume_names("copy"), ["redis_data_copy"]);
        assert_eq!(rustfs::rustfs_container_name("copy"), "rustfs-copy");
        assert_eq!(
            rustfs::rustfs_volume_names("copy"),
            ["rustfs_copy_data", "rustfs_copy_logs"]
        );
    }
}

#[cfg(test)]
mod postgres_upgrade_orchestrator_tests;

// Integration tests for service clusters
#[cfg(test)]
mod cluster_integration_tests;

// Re-export services for easier access
pub use garage::GarageService;
pub use mariadb::{BinlogManifest, MariaDbService};
pub use mongodb::MongodbService;
pub use postgres::PostgresService;
pub use postgres_cluster::PostgresClusterService;
pub use redis::RedisService;
pub use rustfs::RustfsService;
pub use s3::S3Service;

#[derive(Debug, thiserror::Error)]
pub enum RuntimeProvisioningError {
    #[error(
        "External-service runtime provisioning may only target the owning node loopback, got '{host}'"
    )]
    UnsafeTarget { host: String },

    #[error("External-service runtime parameters must be a JSON object")]
    InvalidParameters,

    #[error("Failed to inspect external-service container '{container}': {source}")]
    ContainerInspection {
        container: String,
        #[source]
        source: bollard::errors::Error,
    },

    #[error("External-service provider provisioning failed: {0}")]
    Provider(#[source] EngineError),

    #[error("External-service provider provisioning failed: {0}")]
    Encryption(#[source] temps_core::EncryptionError),

    #[error(
        "Service '{service}' has no container '{container}' on this node, so there is no \
         runtime environment to preview; start or recreate the service first"
    )]
    NoContainer { service: String, container: String },

    /// The service runs in a container an earlier release created under its
    /// bare name, and its engine provisions and addresses only its own
    /// container name ([`ExternalService::addresses_recorded_container`]).
    #[error(
        "Service '{service}' runs in container '{container}', which an earlier release created \
         under the service's name, and its engine can only provision its own container \
         '{canonical}': it would create a second, empty one beside it. Nothing was created or \
         changed; back up the service's data and recreate the service on this node"
    )]
    LegacyContainerNotAddressable {
        service: String,
        container: String,
        canonical: String,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum ServiceHealthProbeError {
    #[error("External-service health probe configuration is invalid: {0}")]
    Configuration(#[source] EngineError),

    #[error("External-service provider health probe failed: {0}")]
    Provider(#[source] EngineError),

    #[error(
        "External-service health probes may only target the owning node loopback, got '{host}'"
    )]
    UnsafeTarget { host: String },
}

impl OwnedContainerTargetError {
    pub(crate) fn into_engine_error(self, service: &str) -> EngineError {
        match self {
            Self::InvalidPort { .. } => EngineError::failed(service, self.to_string()),
            Self::UnresolvedDialAddress { host } => EngineError::EndpointNotVerified {
                service: service.to_string(),
                container: service.to_string(),
                reason: format!(
                    "it is stored with host '{host}', which is not an address this node can \
                     check a published binding against"
                ),
            },
            Self::Endpoint(error) => error,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum OwnedContainerTargetError {
    #[error("managed service parameter '{parameter}' is missing or is not a valid TCP port")]
    InvalidPort { parameter: &'static str },
    /// The stored host is a name, not an address: which address a
    /// connection to it reaches cannot be told here, so no binding can be
    /// checked against it.
    #[error("managed service host '{host}' is not an address a published binding can be checked against")]
    UnresolvedDialAddress { host: String },
    /// The service's own container is not running, or does not publish the
    /// stored port right now ([`verified_endpoint`]).
    #[error(transparent)]
    Endpoint(EngineError),
}

/// Run a provider-authenticated health probe against a service owned by the
/// Docker daemon supplied by the caller.
///
/// This is deliberately a typed provider operation rather than a generic
/// host/port/command probe. The agent derives all network activity from the
/// validated provider configuration, which prevents this endpoint from
/// becoming an arbitrary TCP/HTTP/exec primitive.
///
/// `reach` is how the owning node's operations reach the ports it publishes
/// (its bind address, and whether its agent relays them from loopback),
/// taken from the node's own configuration -- never from the request. See
/// [`resolve_managed_probe_target`].
#[allow(deprecated)]
pub async fn probe_service_health(
    mut config: ServiceConfig,
    docker: Arc<bollard::Docker>,
    reach: PublishedReach,
) -> std::result::Result<HealthProbeResult, ServiceHealthProbeError> {
    resolve_managed_probe_target(&mut config, reach.connect_address())?;
    let secret_values = probe_secret_values(&config);
    if let Some(field) = missing_required_probe_credential(&config) {
        return Ok(HealthProbeResult::down(format!(
            "stored {} configuration is missing required credential field '{}'",
            config.service_type, field
        )));
    }
    let service_type = config.service_type;
    let name = match service_type {
        ServiceType::Kv | ServiceType::Blob => managed_instance_name(&config.name, service_type),
        _ => config.name.clone(),
    };

    let instance: Box<dyn ExternalService> = match service_type {
        ServiceType::Mariadb => Box::new(MariaDbService::new(name, docker.clone())),
        ServiceType::Mongodb => Box::new(MongodbService::new(name, docker.clone())),
        ServiceType::Postgres => Box::new(PostgresService::new(name, docker.clone())),
        ServiceType::Redis | ServiceType::Kv => Box::new(RedisService::new(name, docker.clone())),
        ServiceType::S3 | ServiceType::Blob => {
            let selection = ManagedS3BackendSelection::from_parameters(&config.parameters)
                .map_err(|e| ServiceHealthProbeError::Configuration(e.into()))?;
            let encryption = request_scoped_encryption_service()
                .map_err(ServiceHealthProbeError::Configuration)?;
            match selection.backend {
                ManagedS3BackendKind::Rustfs => {
                    Box::new(RustfsService::new(name, docker.clone(), encryption))
                }
                ManagedS3BackendKind::Minio if service_type == ServiceType::S3 => {
                    Box::new(S3Service::new(name, docker.clone(), encryption))
                }
                ManagedS3BackendKind::Minio => {
                    return Err(ServiceHealthProbeError::Configuration(
                        EngineError::invalid_value(
                            "service",
                            "managed S3 backend 'minio' is only supported for S3 services",
                        ),
                    ));
                }
                ManagedS3BackendKind::Garage => Box::new(GarageService::new(
                    name,
                    docker.clone(),
                    encryption,
                    service_type,
                )),
            }
        }
        ServiceType::Rustfs => Box::new(RustfsService::new(
            name,
            docker.clone(),
            request_scoped_encryption_service().map_err(ServiceHealthProbeError::Configuration)?,
        )),
        ServiceType::Minio => Box::new(S3Service::new(
            name,
            docker.clone(),
            request_scoped_encryption_service().map_err(ServiceHealthProbeError::Configuration)?,
        )),
    };

    validate_owned_container_port(&mut config, instance.as_ref(), &docker, reach)
        .await
        .map_err(|error| {
            ServiceHealthProbeError::Configuration(error.into_engine_error(&config.name))
        })?;

    let mut result = instance
        .health_probe(config)
        .await
        .map_err(ServiceHealthProbeError::Provider)?;
    sanitize_probe_result(&mut result, &secret_values);
    Ok(result)
}

/// Run the Postgres WAL and archive probe against a service owned by the
/// Docker daemon supplied by the caller: the worker-side half of the health
/// monitor's WAL check for a database on a worker node.
///
/// Held to the same rules as [`probe_service_health`]: the caller-supplied
/// host must be loopback and is then pointed at `published_address` (from
/// the node's own configuration), and the stored port must be the one the
/// service's own container publishes, so the probe cannot be aimed at an
/// arbitrary address or at another container. The queries are fixed in
/// [`postgres_wal_health`]; nothing in the request is executed.
///
/// A probe that cannot connect or whose queries fail is not an error here:
/// it answers no snapshot and says why, as the local probe would skip.
pub async fn probe_postgres_wal_health(
    mut config: ServiceConfig,
    docker: Arc<bollard::Docker>,
    reach: PublishedReach,
) -> std::result::Result<temps_service_protocol::RemoteWalHealthResponse, ServiceHealthProbeError> {
    use temps_service_protocol::RemoteWalHealthResponse;

    if config.service_type != ServiceType::Postgres {
        return Err(ServiceHealthProbeError::Configuration(
            EngineError::invalid_value(
                "postgres",
                format!(
                    "the WAL probe only runs for Postgres services; '{}' is {}",
                    config.name, config.service_type
                ),
            ),
        ));
    }
    resolve_managed_probe_target(&mut config, reach.connect_address())?;
    if let Some(field) = missing_required_probe_credential(&config) {
        return Ok(RemoteWalHealthResponse {
            snapshot: None,
            error: Some(format!(
                "stored postgres configuration of '{}' is missing required credential field '{}'",
                config.name, field
            )),
        });
    }
    let instance = PostgresService::new(config.name.clone(), docker.clone());
    validate_owned_container_port(&mut config, &instance, &docker, reach)
        .await
        .map_err(|error| {
            ServiceHealthProbeError::Configuration(error.into_engine_error(&config.name))
        })?;

    let Some(conn_str) = postgres_wal_health::build_conn_str(&config.parameters) else {
        return Ok(RemoteWalHealthResponse {
            snapshot: None,
            error: Some(format!(
                "stored postgres configuration of '{}' lacks the port, username, password or \
                 database the WAL probe connects with",
                config.name
            )),
        });
    };
    let Some(snapshot) = postgres_wal_health::probe_wal_health(&conn_str).await else {
        return Ok(RemoteWalHealthResponse {
            snapshot: None,
            error: Some(format!(
                "the WAL probe could not connect to '{}' or its queries failed",
                config.name
            )),
        });
    };
    let snapshot = serde_json::to_value(&snapshot).map_err(|error| {
        ServiceHealthProbeError::Provider(EngineError::failed(
            &config.name,
            format!("failed to encode the WAL health snapshot: {error}"),
        ))
    })?;
    Ok(RemoteWalHealthResponse {
        snapshot: Some(snapshot),
        error: None,
    })
}

/// Creation-time config parsers may generate credentials for a new service.
/// A health probe must never do that: generated credentials cannot match an
/// already-running container. Redis is the exception because no password is
/// a valid, intentionally unauthenticated configuration.
fn missing_required_probe_credential(config: &ServiceConfig) -> Option<&'static str> {
    let present = |key: &str| {
        config
            .parameters
            .get(key)
            .and_then(serde_json::Value::as_str)
            .is_some_and(|value| !value.is_empty())
    };
    match config.service_type {
        ServiceType::Postgres | ServiceType::Mongodb if !present("password") => Some("password"),
        ServiceType::Mariadb if !present("root_password") => Some("root_password"),
        _ => None,
    }
}

/// Decide which address a node-local health probe connects to.
///
/// The control plane sends the parameters the service was created with, whose
/// host is loopback. That host is caller input, so it is validated first: it
/// must name this node. Only then is it pointed at `published_address`,
/// because a node that publishes managed-service ports on its private address
/// only (never on all interfaces) answers nothing on loopback. Validating
/// after the rewrite would reject the node's own address on every probe; the
/// rewritten value comes from the node, so it does not need the check.
///
/// A loopback or all-interfaces `published_address` already answers on
/// loopback and leaves the host alone.
fn resolve_managed_probe_target(
    config: &mut ServiceConfig,
    published_address: Option<IpAddr>,
) -> std::result::Result<(), ServiceHealthProbeError> {
    validate_managed_probe_target(config)?;
    connect_through_published_address(config, published_address);
    Ok(())
}

/// Point a service whose stored host has been checked to be loopback at the
/// address its node publishes managed-service ports on.
///
/// A worker binds service ports to its own address only (never to all
/// interfaces, never to loopback), so `localhost:<port>` reaches nothing
/// there. A loopback or unspecified published address, or none, keeps the
/// stored host: the node publishes on loopback, or on every interface.
/// Callers validate the stored host first, so this never launders a
/// caller-supplied target.
fn connect_through_published_address(
    config: &mut ServiceConfig,
    published_address: Option<IpAddr>,
) {
    let Some(address) =
        published_address.filter(|address| !address.is_loopback() && !address.is_unspecified())
    else {
        return;
    };
    if let Some(parameters) = config.parameters.as_object_mut() {
        parameters.insert(
            "host".to_string(),
            serde_json::Value::String(address.to_string()),
        );
    }
}

/// Where runtime provisioning connects: the stored loopback host, moved to
/// the node's published address like the health and WAL probes.
fn resolve_runtime_target(
    config: &mut ServiceConfig,
    published_address: Option<IpAddr>,
) -> std::result::Result<(), RuntimeProvisioningError> {
    validate_runtime_target(config)?;
    connect_through_published_address(config, published_address);
    Ok(())
}

fn validate_managed_probe_target(
    config: &ServiceConfig,
) -> std::result::Result<(), ServiceHealthProbeError> {
    let Some(host) = config
        .parameters
        .get("host")
        .and_then(|value| value.as_str())
    else {
        return Ok(());
    };
    if matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]") {
        return Ok(());
    }
    Err(ServiceHealthProbeError::UnsafeTarget {
        host: host.to_string(),
    })
}

fn probe_secret_values(config: &ServiceConfig) -> Vec<String> {
    let Some(parameters) = config.parameters.as_object() else {
        return Vec::new();
    };
    parameters
        .iter()
        .filter(|(key, _)| {
            let key = key.to_ascii_lowercase();
            key.contains("password")
                || key.contains("secret")
                || key.contains("token")
                || key.contains("access_key")
        })
        .filter_map(|(_, value)| value.as_str().map(str::to_string))
        .filter(|value| !value.is_empty())
        .collect()
}

fn sanitize_probe_result(result: &mut HealthProbeResult, secret_values: &[String]) {
    const MAX_ERROR_BYTES: usize = 2_048;
    let Some(message) = result.error_message.as_mut() else {
        return;
    };
    for secret in secret_values {
        *message = message.replace(secret, "[REDACTED]");
    }
    if message.len() > MAX_ERROR_BYTES {
        let mut boundary = MAX_ERROR_BYTES;
        while !message.is_char_boundary(boundary) {
            boundary -= 1;
        }
        message.truncate(boundary);
        message.push('…');
    }
}

fn request_scoped_encryption_service() -> Result<Arc<temps_core::EncryptionService>> {
    let key = temps_core::EncryptionService::generate_raw_key()?;
    Ok(Arc::new(temps_core::EncryptionService::new(&key)?))
}

fn is_container_not_found(error: &bollard::errors::Error) -> bool {
    matches!(
        error,
        bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            ..
        }
    )
}

/// What a container name refers to on this node, for a managed service whose
/// ownership label names `owner`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuntimeContainer {
    Absent,
    /// Carries Temps's ownership label for the service.
    Owned,
    /// Exists but is not labelled as the service's: someone else's.
    NotOwned,
}

impl RuntimeContainer {
    fn exists(self) -> bool {
        !matches!(self, Self::Absent)
    }
}

async fn runtime_container(
    docker: &bollard::Docker,
    container: &str,
    owner: &str,
) -> std::result::Result<RuntimeContainer, RuntimeProvisioningError> {
    match docker
        .inspect_container(
            container,
            None::<bollard::query_parameters::InspectContainerOptions>,
        )
        .await
    {
        Ok(info) if temps_providers_core::externalsvc::owned_by(&info, owner, container) => {
            Ok(RuntimeContainer::Owned)
        }
        Ok(_) => Ok(RuntimeContainer::NotOwned),
        Err(error) if is_container_not_found(&error) => Ok(RuntimeContainer::Absent),
        Err(source) => Err(RuntimeProvisioningError::ContainerInspection {
            container: container.to_string(),
            source,
        }),
    }
}

async fn runtime_container_exists(
    docker: &bollard::Docker,
    container: &str,
) -> std::result::Result<bool, RuntimeProvisioningError> {
    match docker
        .inspect_container(
            container,
            None::<bollard::query_parameters::InspectContainerOptions>,
        )
        .await
    {
        Ok(_) => Ok(true),
        Err(error) if is_container_not_found(&error) => Ok(false),
        Err(source) => Err(RuntimeProvisioningError::ContainerInspection {
            container: container.to_string(),
            source,
        }),
    }
}

/// Refused: `container` has a name Temps would use for service `service`
/// but not its ownership label, so it is never adopted or trusted with the
/// service's credentials.
fn not_owned(service: &str, container: &str) -> RuntimeProvisioningError {
    RuntimeProvisioningError::Provider(EngineError::EndpointNotVerified {
        service: service.to_string(),
        container: container.to_string(),
        reason: format!(
            "container '{container}' does not carry Temps's ownership label for service \
             '{service}', so it is not this service's container"
        ),
    })
}

/// Point `config` at the container this node runs the service of
/// `instance` in, as it is named: the canonical name, else the legacy one
/// (the raw service name older control planes created it under), when it
/// carries the service's ownership labels. Neither is a container to adopt:
/// the init that follows creates the canonical one.
///
/// A worker runs no imported service (an import creates the service on the
/// control plane's host), so this is always a service Temps created, and
/// only a container carrying its ownership labels is adopted or trusted with
/// the credentials. A stored `container_name` is the name the agent
/// reported when it created the container, never an import marker (#2555
/// review).
///
/// A legacy container is adopted under its own name, never renamed: Docker
/// cannot change a container's labels, and the agent labels it with the name
/// it was created under (`sh.temps.service.name`), so a renamed container
/// would no longer be the service's own on the next check, and the control
/// plane, which stops and starts the legacy name while no canonical
/// container exists, would lose it (#2555 review).
async fn adopt_runtime_container(
    docker: &bollard::Docker,
    instance: &dyn ExternalService,
    config: &mut ServiceConfig,
) -> std::result::Result<(), RuntimeProvisioningError> {
    let owner = instance.get_name();
    let legacy_name = owner.clone();
    let canonical_name = instance.get_docker_container_name();
    let canonical = runtime_container(docker, &canonical_name, &owner).await?;
    if canonical == RuntimeContainer::NotOwned {
        return Err(not_owned(&config.name, &canonical_name));
    }
    if canonical.exists() {
        return set_runtime_container_name(config, &canonical_name);
    }
    if legacy_name == canonical_name {
        return Ok(());
    }
    match runtime_container(docker, &legacy_name, &owner).await? {
        RuntimeContainer::NotOwned => Err(not_owned(&config.name, &legacy_name)),
        RuntimeContainer::Absent => Ok(()),
        // An engine that only knows its own container name (RustFS,
        // Garage) would provision a second, empty container under it, and
        // address that one: refused before anything is created (#2555
        // review).
        RuntimeContainer::Owned if !instance.addresses_recorded_container() => {
            Err(RuntimeProvisioningError::LegacyContainerNotAddressable {
                service: config.name.clone(),
                container: legacy_name,
                canonical: canonical_name,
            })
        }
        RuntimeContainer::Owned => {
            tracing::info!(
                legacy_container = %legacy_name,
                canonical_container = %canonical_name,
                "Adopting a legacy remote external-service container under its own name"
            );
            set_runtime_container_name(config, &legacy_name)
        }
    }
}

/// Provision one project's logical resource on the worker that owns the
/// service container.
///
/// Older control planes created remote containers using the raw service name,
/// while providers use a type-prefixed canonical name. Before initializing the
/// provider, the container is adopted under the name it has
/// ([`adopt_runtime_container`]), so no second container is created during
/// the first deployment after upgrading.
#[allow(deprecated)]
#[allow(
    clippy::too_many_arguments,
    reason = "matches the sealed runtime provisioning request"
)]
pub async fn provision_runtime_environment(
    name: String,
    service_type: ServiceType,
    mut config: ServiceConfig,
    project_slug: &str,
    environment_slug: &str,
    docker: Arc<bollard::Docker>,
    reach: PublishedReach,
    postgres_login: Option<temps_service_protocol::RuntimePostgresLogin>,
) -> std::result::Result<HashMap<String, String>, RuntimeProvisioningError> {
    // The admin connection that creates the database and user must reach the
    // port where the node actually published it. The app's variables do not
    // change: the engines build them from the container name and internal
    // port, never from this host.
    resolve_runtime_target(&mut config, reach.connect_address())?;
    let instance = runtime_instance(&name, service_type, &config.parameters, docker.clone())?;

    adopt_runtime_container(&docker, instance.as_ref(), &mut config).await?;

    validate_owned_container_port(&mut config, instance.as_ref(), &docker, reach)
        .await
        .map_err(|error| {
            RuntimeProvisioningError::Provider(error.into_engine_error(&config.name))
        })?;

    if let Some(login) = postgres_login {
        if service_type != ServiceType::Postgres {
            return Err(RuntimeProvisioningError::Provider(
                EngineError::invalid_input(
                    &name,
                    "A project PostgreSQL login can only be used with a PostgreSQL service",
                ),
            ));
        }
        let id = uuid::Uuid::parse_str(&login.id).map_err(|_| {
            RuntimeProvisioningError::Provider(EngineError::invalid_input(
                &name,
                "The PostgreSQL project login identifier is invalid",
            ))
        })?;
        let postgres = postgres::PostgresService::new(name, docker);
        let database = postgres::PostgresService::normalize_database_name(&scoped_resource_name(
            project_slug,
            environment_slug,
        ));
        return postgres
            .project_runtime_env_vars(config, &database, id, &login.password, login.adopt_existing)
            .await
            .map_err(RuntimeProvisioningError::Provider);
    }

    instance
        .init(config.clone())
        .await
        .map_err(RuntimeProvisioningError::Provider)?;
    instance
        .get_runtime_env_vars(config, project_slug, environment_slug)
        .await
        .map_err(RuntimeProvisioningError::Provider)
}

/// Preview one project's runtime environment of a service this node runs:
/// what [`provision_runtime_environment`] would return, through the engine's
/// side-effect-free `preview_runtime_env_vars`.
///
/// Like provisioning, a preview never renames a legacy container, and it
/// refuses a service whose
/// container does not exist here rather than letting the engine's `init`
/// create one.
pub async fn preview_runtime_environment(
    name: String,
    service_type: ServiceType,
    mut config: ServiceConfig,
    project_slug: &str,
    environment_slug: &str,
    docker: Arc<bollard::Docker>,
    reach: PublishedReach,
) -> std::result::Result<HashMap<String, String>, RuntimeProvisioningError> {
    resolve_runtime_target(&mut config, reach.connect_address())?;
    let instance = runtime_instance(&name, service_type, &config.parameters, docker.clone())?;
    // A worker runs no imported service, so this is a service Temps
    // created: its container is the one the agent reported at creation (the
    // stored `container_name`), else the canonical or legacy name, and only
    // when it carries the service's ownership labels; the endpoint check
    // below refuses any other (#2555 review).
    let mut container = None;
    for candidate in managed_candidates(&config, instance.as_ref()) {
        if runtime_container_exists(&docker, &candidate).await? {
            container = Some(candidate);
            break;
        }
    }
    let Some(container) = container else {
        return Err(RuntimeProvisioningError::NoContainer {
            service: name,
            container: instance.get_docker_container_name(),
        });
    };
    // As provisioning refuses it: the preview would name a container the
    // engine does not run in.
    let canonical = instance.get_docker_container_name();
    if container != canonical && !instance.addresses_recorded_container() {
        return Err(RuntimeProvisioningError::LegacyContainerNotAddressable {
            service: name,
            container,
            canonical,
        });
    }
    validate_owned_container_port(&mut config, instance.as_ref(), &docker, reach)
        .await
        .map_err(|error| {
            RuntimeProvisioningError::Provider(error.into_engine_error(&config.name))
        })?;
    set_runtime_container_name(&mut config, &container)?;
    // Configuration only: no `init`, so nothing touches the container.
    instance
        .preview_runtime_env_vars(config, project_slug, environment_slug)
        .await
        .map_err(RuntimeProvisioningError::Provider)
}

/// Confirm, on the node that runs it, that the service `config` describes is
/// its own container there: running, and publishing every port its
/// credentials are sent to on the host port `config` stores
/// ([`verified_service_endpoint`]), on a binding that receives a connection
/// made to `dial`, the address the control plane connects to it at.
/// Connects to nothing. The control plane asks this before it connects to a
/// service on a worker directly (the data browser, `pg_stat_statements`), so
/// a worker service is held to the same check as a local one (#2555 review).
pub async fn verify_service_endpoint_on_node(
    config: ServiceConfig,
    dial: IpAddr,
    docker: Arc<bollard::Docker>,
) -> std::result::Result<VerifiedEndpoint, RuntimeProvisioningError> {
    validate_runtime_target(&config)?;
    let instance = runtime_instance(
        &config.name,
        config.service_type,
        &config.parameters,
        docker.clone(),
    )?;
    verified_service_endpoint_at(
        &config,
        instance.as_ref(),
        &docker,
        EndpointPath::Published(dial),
        &ServiceOrigin::Managed,
    )
    .await
    .map_err(|error| RuntimeProvisioningError::Provider(error.into_engine_error(&config.name)))
}

/// Revoke the credentials [`provision_runtime_environment`] minted for one
/// project environment, on the Docker daemon supplied by the caller.
///
/// The control plane cannot reach a worker's storage engine directly, so a
/// remote service's unlink asks the owning agent to run this. Only managed
/// S3 engines (RustFS, Garage) have per-environment credentials; any other
/// service type is rejected rather than silently reported as revoked.
#[allow(deprecated)]
pub async fn revoke_runtime_environment(
    name: String,
    service_type: ServiceType,
    mut config: ServiceConfig,
    project_slug: &str,
    environment_slug: &str,
    docker: Arc<bollard::Docker>,
    reach: PublishedReach,
) -> std::result::Result<(), RuntimeProvisioningError> {
    // Garage's admin API is reached at the port the node publishes, like
    // provisioning's connection; RustFS's `rc` session reaches its
    // container over the internal Docker network.
    resolve_runtime_target(&mut config, reach.connect_address())?;
    let unsupported = |reason: &str| {
        RuntimeProvisioningError::Provider(EngineError::engine_failure(
            "service",
            format!(
                "service '{}' ({}) has no revocable managed S3 credentials: {}",
                name, service_type, reason
            ),
        ))
    };
    let encryption = Arc::new(
        temps_core::EncryptionService::new(
            &temps_core::EncryptionService::generate_raw_key()
                .map_err(RuntimeProvisioningError::Encryption)?,
        )
        .map_err(RuntimeProvisioningError::Encryption)?,
    );
    let (backend, over_container_network): (Box<dyn ManagedS3Backend>, bool) = match service_type {
        ServiceType::S3 | ServiceType::Blob => {
            let selection = ManagedS3BackendSelection::from_parameters(&config.parameters)
                .map_err(|e| RuntimeProvisioningError::Provider(e.into()))?;
            match selection.backend {
                ManagedS3BackendKind::Rustfs => (
                    Box::new(RustfsService::new(name.clone(), docker.clone(), encryption)),
                    true,
                ),
                ManagedS3BackendKind::Garage => (
                    Box::new(GarageService::new(
                        name.clone(),
                        docker.clone(),
                        encryption,
                        service_type,
                    )),
                    false,
                ),
                ManagedS3BackendKind::Minio => {
                    return Err(unsupported("legacy MinIO services use one shared key"));
                }
            }
        }
        ServiceType::Rustfs => (
            Box::new(RustfsService::new(name.clone(), docker.clone(), encryption)),
            true,
        ),
        ServiceType::Mariadb
        | ServiceType::Mongodb
        | ServiceType::Postgres
        | ServiceType::Redis
        | ServiceType::Kv
        | ServiceType::Minio => {
            return Err(unsupported("the service is not managed S3 storage"));
        }
    };
    // Revocation authenticates with the service's admin credentials: only
    // at its own running container (#2555 review). Over a published port,
    // every port they are sent to must be bound where the connection
    // reaches; over the internal Docker network no host binding is
    // involved, so the container's identity is what is confirmed. A key
    // that cannot be reached is not reported revoked.
    let instance = runtime_instance(&name, service_type, &config.parameters, docker.clone())?;
    let checked = if over_container_network {
        verified_service_endpoint_at(
            &config,
            instance.as_ref(),
            &docker,
            EndpointPath::ContainerNetwork,
            &ServiceOrigin::Managed,
        )
        .await
        .map(|_| ())
    } else {
        validate_owned_container_port(&mut config, instance.as_ref(), &docker, reach).await
    };
    checked.map_err(|error| RuntimeProvisioningError::Provider(error.into_engine_error(&name)))?;
    backend
        .revoke_access_key(&config, project_slug, environment_slug)
        .await
        .map_err(|e| RuntimeProvisioningError::Provider(e.into()))
}

/// The provider of `service_type` for the container this node runs as
/// `name`, around `docker`: the engine that provisions (or previews) one
/// project's runtime resource.
#[allow(
    deprecated,
    reason = "the legacy MinIO S3 provider is still constructed for its services"
)]
fn runtime_instance(
    name: &str,
    service_type: ServiceType,
    parameters: &serde_json::Value,
    docker: Arc<bollard::Docker>,
) -> std::result::Result<Box<dyn ExternalService>, RuntimeProvisioningError> {
    let instance_name = match service_type {
        ServiceType::Kv | ServiceType::Blob => managed_instance_name(name, service_type),
        _ => name.to_string(),
    };

    let instance: Box<dyn ExternalService> = match service_type {
        ServiceType::Mariadb => Box::new(MariaDbService::new(instance_name, docker.clone())),
        ServiceType::Mongodb => Box::new(MongodbService::new(instance_name, docker.clone())),
        ServiceType::Postgres => Box::new(PostgresService::new(instance_name, docker.clone())),
        ServiceType::Redis | ServiceType::Kv => {
            Box::new(RedisService::new(instance_name, docker.clone()))
        }
        ServiceType::S3 | ServiceType::Blob => {
            let selection = ManagedS3BackendSelection::from_parameters(parameters)
                .map_err(|e| RuntimeProvisioningError::Provider(e.into()))?;

            // Runtime provisioning does not use the backup encryption APIs,
            // but these providers require the dependency at construction.
            // Use a fresh request-local key so this narrow function cannot
            // expose a provider carrying a fixed or reusable key.
            let encryption = Arc::new(
                temps_core::EncryptionService::new(
                    &temps_core::EncryptionService::generate_raw_key()
                        .map_err(RuntimeProvisioningError::Encryption)?,
                )
                .map_err(RuntimeProvisioningError::Encryption)?,
            );
            match selection.backend {
                ManagedS3BackendKind::Rustfs => Box::new(RustfsService::new(
                    instance_name,
                    docker.clone(),
                    encryption,
                )),
                ManagedS3BackendKind::Minio if service_type == ServiceType::S3 => {
                    Box::new(S3Service::new(instance_name, docker.clone(), encryption))
                }
                ManagedS3BackendKind::Minio => {
                    return Err(RuntimeProvisioningError::Provider(
                        EngineError::invalid_value(
                            "service",
                            "managed S3 backend 'minio' is only supported for S3 services",
                        ),
                    ));
                }
                ManagedS3BackendKind::Garage => Box::new(GarageService::new(
                    instance_name,
                    docker.clone(),
                    encryption,
                    service_type,
                )),
            }
        }
        ServiceType::Rustfs => {
            let encryption = Arc::new(
                temps_core::EncryptionService::new(
                    &temps_core::EncryptionService::generate_raw_key()
                        .map_err(RuntimeProvisioningError::Encryption)?,
                )
                .map_err(RuntimeProvisioningError::Encryption)?,
            );
            Box::new(RustfsService::new(
                instance_name,
                docker.clone(),
                encryption,
            ))
        }
        ServiceType::Minio => {
            let encryption = Arc::new(
                temps_core::EncryptionService::new(
                    &temps_core::EncryptionService::generate_raw_key()
                        .map_err(RuntimeProvisioningError::Encryption)?,
                )
                .map_err(RuntimeProvisioningError::Encryption)?,
            );
            Box::new(S3Service::new(instance_name, docker.clone(), encryption))
        }
    };
    Ok(instance)
}

fn set_runtime_container_name(
    config: &mut ServiceConfig,
    container_name: &str,
) -> std::result::Result<(), RuntimeProvisioningError> {
    let parameters = config
        .parameters
        .as_object_mut()
        .ok_or(RuntimeProvisioningError::InvalidParameters)?;
    parameters.insert(
        "container_name".to_string(),
        serde_json::Value::String(container_name.to_string()),
    );
    Ok(())
}

fn validate_runtime_target(
    config: &ServiceConfig,
) -> std::result::Result<(), RuntimeProvisioningError> {
    let Some(host) = config
        .parameters
        .get("host")
        .and_then(serde_json::Value::as_str)
    else {
        return Ok(());
    };
    if matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]") {
        return Ok(());
    }
    Err(RuntimeProvisioningError::UnsafeTarget {
        host: host.to_string(),
    })
}

/// [`verified_service_endpoint_via`] for a service on this worker, which is
/// always one Temps created ([`ServiceOrigin::Managed`]): a worker runs no
/// imported service.
async fn validate_owned_container_port(
    config: &mut ServiceConfig,
    instance: &dyn ExternalService,
    docker: &bollard::Docker,
    reach: PublishedReach,
) -> std::result::Result<(), OwnedContainerTargetError> {
    verified_service_endpoint_via(config, instance, docker, reach, &ServiceOrigin::Managed)
        .await
        .map(|_| ())
}

/// Who created a service's container, as the service's record says: never
/// inferred from its configuration's `container_name`, which a worker's
/// create also stores for a service Temps created (#2555 review).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceOrigin {
    /// Temps created it: only a container carrying the service's ownership
    /// labels is its container.
    Managed,
    /// Imported from the operator's container, named here: that container
    /// and no other, which carries no Temps label.
    Imported(String),
}

impl ServiceOrigin {
    /// The origin of a service on this host whose record stores
    /// `recorded_container_name` (set only by an import) and whose
    /// configuration holds `parameters`. A service imported before the
    /// record had that column has it empty: on this host only an import
    /// writes `container_name` into the configuration, so that is read in
    /// its place. Not for a worker's service, which is always
    /// [`Self::Managed`].
    pub fn of_local_service(
        recorded_container_name: Option<&str>,
        parameters: &serde_json::Value,
    ) -> Self {
        recorded_container_name
            .or_else(|| {
                parameters
                    .get("container_name")
                    .and_then(serde_json::Value::as_str)
            })
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map_or(Self::Managed, |name| Self::Imported(name.to_string()))
    }
}

/// The names a container Temps created for the service `config` describes
/// may have, in order of preference: the one stored at creation (a worker's
/// agent reports it), the engine's canonical name, then the bare service
/// name an earlier release used.
fn managed_candidates(config: &ServiceConfig, instance: &dyn ExternalService) -> Vec<String> {
    let stored = config
        .parameters
        .get("container_name")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string);
    let mut names = Vec::new();
    for candidate in stored
        .into_iter()
        .chain([instance.get_docker_container_name(), instance.get_name()])
    {
        if !names.contains(&candidate) {
            names.push(candidate);
        }
    }
    names
}

/// The host port `config` stores under `parameter`, as a number or numeric
/// text; `None` when it is missing, zero or not a TCP port.
fn stored_host_port(config: &ServiceConfig, parameter: &str) -> Option<u16> {
    config
        .parameters
        .get(parameter)
        .and_then(|value| {
            value
                .as_u64()
                .and_then(|port| u16::try_from(port).ok())
                .or_else(|| {
                    value
                        .as_str()
                        .and_then(|port| port.trim().parse::<u16>().ok())
                })
        })
        .filter(|port| *port > 0)
}

/// The check every credentialed connection to a managed service makes first,
/// on a worker and on the control plane alike: the service's own container
/// is running and publishes every port its credentials are sent to
/// ([`ExternalService::credentialed_ports`]) on the host port `config` stores
/// for it, right now ([`verified_endpoint`]). An imported service's own
/// container is the recorded `container_name` and no other; a service Temps
/// created is the engine's names for it. Anything it cannot confirm is an
/// error, and nothing is connected to (#2555 review).
///
/// On success `config`'s host is pinned to the address the binding was
/// checked against ([`temps_providers_core::externalsvc::pin_dialled_host`]),
/// so whatever connects with it next dials exactly that address.
pub(crate) async fn verified_service_endpoint(
    config: &mut ServiceConfig,
    instance: &dyn ExternalService,
    docker: &bollard::Docker,
    origin: &ServiceOrigin,
) -> std::result::Result<VerifiedEndpoint, OwnedContainerTargetError> {
    verified_service_endpoint_via(config, instance, docker, PublishedReach::default(), origin).await
}

/// [`verified_service_endpoint`] on a node whose operations reach the ports
/// it publishes as `reach` says: the binding is checked where the
/// connection reaches that host (a Mac worker's relay forwards loopback to
/// its bind address), and `config`'s host is pinned to the address the
/// client dials (#2555 review).
pub(crate) async fn verified_service_endpoint_via(
    config: &mut ServiceConfig,
    instance: &dyn ExternalService,
    docker: &bollard::Docker,
    reach: PublishedReach,
    origin: &ServiceOrigin,
) -> std::result::Result<VerifiedEndpoint, OwnedContainerTargetError> {
    let host = config
        .parameters
        .get("host")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let dial = temps_providers_core::externalsvc::dial_address(host).ok_or_else(|| {
        OwnedContainerTargetError::UnresolvedDialAddress {
            host: host.to_string(),
        }
    })?;
    let verified = verified_service_endpoint_at(
        config,
        instance,
        docker,
        EndpointPath::Published(reach.reached_at(dial)),
        origin,
    )
    .await?;
    temps_providers_core::externalsvc::pin_dialled_host(&mut config.parameters, dial);
    Ok(verified)
}

/// [`verified_service_endpoint`] for a connection that takes `path`, rather
/// than one to the host `config` stores: the control plane dials a worker's
/// service at the node's data address, and RustFS's `rc` session reaches its
/// container over the internal Docker network.
pub(crate) async fn verified_service_endpoint_at(
    config: &ServiceConfig,
    instance: &dyn ExternalService,
    docker: &bollard::Docker,
    path: EndpointPath,
    origin: &ServiceOrigin,
) -> std::result::Result<VerifiedEndpoint, OwnedContainerTargetError> {
    // Over the internal Docker network no host port is involved, so none
    // is required or checked.
    let mut ports = Vec::new();
    if matches!(path, EndpointPath::Published(_)) {
        for (container_port, parameter) in instance.credentialed_ports() {
            let host_port = stored_host_port(config, parameter)
                .ok_or(OwnedContainerTargetError::InvalidPort { parameter })?;
            ports.push((container_port, host_port));
        }
    }

    // Imported or managed is the record's word, carried here by the
    // caller; the configuration's `container_name` only names a managed
    // container's preferred candidate (#2555 review).
    let managed;
    let owner = instance.get_name();
    let container = match origin {
        ServiceOrigin::Imported(name) => EndpointContainer::Imported(name),
        ServiceOrigin::Managed => {
            managed = managed_candidates(config, instance);
            EndpointContainer::Managed {
                names: &managed,
                owner: &owner,
            }
        }
    };

    verified_endpoint(docker, &config.name, container, path, &ports)
        .await
        .map_err(OwnedContainerTargetError::Endpoint)
}

#[cfg(test)]
mod revoke_runtime_environment_tests {
    use super::*;

    /// A client that is never asked to talk to a daemon: every case below
    /// fails before the first Docker call.
    fn unused_docker() -> Arc<bollard::Docker> {
        Arc::new(
            bollard::Docker::connect_with_http(
                "http://127.0.0.1:1",
                1,
                bollard::API_DEFAULT_VERSION,
            )
            .expect("a lazily connecting client"),
        )
    }

    fn config(service_type: ServiceType, parameters: serde_json::Value) -> ServiceConfig {
        ServiceConfig {
            name: "media".to_string(),
            service_type,
            version: None,
            parameters,
        }
    }

    #[tokio::test]
    async fn only_managed_s3_services_have_credentials_to_revoke() {
        let error = revoke_runtime_environment(
            "media".to_string(),
            ServiceType::Postgres,
            config(ServiceType::Postgres, serde_json::json!({})),
            "shop",
            "prod",
            unused_docker(),
            PublishedReach::default(),
        )
        .await
        .expect_err("a database has no managed S3 credentials");

        assert!(
            error.to_string().contains("not managed S3 storage"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn legacy_minio_shares_one_key_and_cannot_be_revoked_per_environment() {
        let error = revoke_runtime_environment(
            "media".to_string(),
            ServiceType::S3,
            config(ServiceType::S3, serde_json::json!({ "backend": "minio" })),
            "shop",
            "prod",
            unused_docker(),
            PublishedReach::default(),
        )
        .await
        .expect_err("legacy MinIO has no per-environment keys");

        assert!(error.to_string().contains("legacy MinIO"), "{error}");
    }

    #[tokio::test]
    async fn revocation_refuses_a_target_that_is_not_the_node_loopback() {
        let error = revoke_runtime_environment(
            "media".to_string(),
            ServiceType::S3,
            config(
                ServiceType::S3,
                serde_json::json!({ "backend": "garage", "host": "10.0.0.5" }),
            ),
            "shop",
            "prod",
            unused_docker(),
            PublishedReach::default(),
        )
        .await
        .expect_err("only the owning node's loopback is a valid target");

        assert!(matches!(
            error,
            RuntimeProvisioningError::UnsafeTarget { .. }
        ));
    }
}

#[cfg(test)]
mod verified_endpoint_tests {
    use super::*;

    /// Something else listening on the port a service is stored with: it
    /// must never be connected to.
    pub(crate) async fn stranger() -> (tokio::net::TcpListener, u16) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind a loopback port");
        let port = listener.local_addr().expect("local address").port();
        (listener, port)
    }

    pub(crate) async fn assert_never_contacted(listener: &tokio::net::TcpListener) {
        let contacted =
            tokio::time::timeout(std::time::Duration::from_millis(300), listener.accept()).await;
        assert!(contacted.is_err(), "the port was connected to");
    }

    /// The service's container `name`, created for `stored` host port 5432
    /// but publishing `published` now (nothing when stopped).
    pub(crate) fn container(
        fake: &temps_docker_capture::FakeDocker,
        name: &str,
        running: bool,
        configured: u16,
        published: Option<u16>,
    ) {
        let published: Vec<_> = published
            .map(|port| serde_json::json!({ "HostIp": "127.0.0.1", "HostPort": port.to_string() }))
            .into_iter()
            .collect();
        fake.respond(
            temps_docker_capture::Method::GET,
            &format!("/containers/{name}/json"),
            200,
            serde_json::json!({
                "Id": name,
                "Name": format!("/{name}"),
                // Labelled as the service's, as Temps creates it.
                "Config": { "Labels": {
                    "temps.service_type": "postgres",
                    "temps.service_name": name.strip_prefix("postgres-").unwrap_or(name),
                } },
                "State": { "Running": running, "Status": if running { "running" } else { "exited" } },
                "HostConfig": {
                    "PortBindings": {
                        "5432/tcp": [{ "HostIp": "127.0.0.1", "HostPort": configured.to_string() }]
                    }
                },
                "NetworkSettings": { "Ports": { "5432/tcp": published } },
            }),
        );
    }

    fn postgres_config(port: u16) -> ServiceConfig {
        ServiceConfig {
            name: "orders".to_string(),
            service_type: ServiceType::Postgres,
            version: None,
            parameters: serde_json::json!({
                "host": "localhost",
                "port": port.to_string(),
                "database": "postgres",
                "username": "postgres",
                "password": "service-admin-password",
            }),
        }
    }

    /// Review of #2555: a project login was provisioned by authenticating as
    /// the service's administrator at the stored port, before anything
    /// checked whose port that was. A stopped container still carries its
    /// configured binding, and was taken for the owner of the port.
    #[tokio::test]
    async fn a_project_login_is_never_provisioned_at_a_port_the_container_does_not_publish() {
        for (running, published) in [(false, None), (true, Some(5433))] {
            let (listener, port) = stranger().await;
            let fake = temps_docker_capture::FakeDocker::start()
                .await
                .expect("start the fake Docker API");
            container(&fake, "postgres-orders", running, port, published);

            let result = provision_runtime_environment(
                "orders".to_string(),
                ServiceType::Postgres,
                postgres_config(port),
                "shop",
                "production",
                Arc::new(fake.docker()),
                PublishedReach::default(),
                Some(temps_service_protocol::RuntimePostgresLogin {
                    id: uuid::Uuid::new_v4().to_string(),
                    password: "project-password".to_string(),
                    adopt_existing: false,
                }),
            )
            .await;
            let Err(RuntimeProvisioningError::Provider(EngineError::EndpointNotVerified {
                reason,
                ..
            })) = &result
            else {
                panic!("expected EndpointNotVerified, got {result:?}");
            };
            let expected = if running {
                "publishes it on host port 5433"
            } else {
                "not running"
            };
            assert!(reason.contains(expected), "{reason}");
            assert_never_contacted(&listener).await;
        }
    }

    /// The same check on a worker's health probe: a stopped container's
    /// configured binding is no proof the port is its own.
    #[tokio::test]
    async fn a_health_probe_never_authenticates_at_a_stopped_containers_port() {
        let (listener, port) = stranger().await;
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        container(&fake, "postgres-orders", false, port, None);

        let result = probe_service_health(
            postgres_config(port),
            Arc::new(fake.docker()),
            PublishedReach::default(),
        )
        .await;
        assert!(
            matches!(
                &result,
                Err(ServiceHealthProbeError::Configuration(
                    EngineError::EndpointNotVerified { .. }
                ))
            ),
            "{result:?}"
        );
        assert_never_contacted(&listener).await;
    }

    /// Review of #2555: an imported service's recorded container was
    /// missing, and the check fell back to a container with the name Temps
    /// would have derived, which published the stored port. The imported
    /// container, as the service's record names it, is the only one its
    /// credentials go to. (A worker runs no imported service.)
    #[tokio::test]
    async fn an_imported_service_is_only_its_recorded_container() {
        let (listener, port) = stranger().await;
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        container(&fake, "postgres-orders", true, port, Some(port));

        let instance = PostgresService::new("orders".to_string(), Arc::new(fake.docker()));
        let mut config = postgres_config(port);
        config.parameters["container_name"] = serde_json::json!("imported-orders-db");
        let origin =
            ServiceOrigin::of_local_service(Some("imported-orders-db"), &config.parameters);
        let refused = verified_service_endpoint(&mut config, &instance, &fake.docker(), &origin)
            .await
            .expect_err("the derived container is not the imported one");
        assert!(
            refused.to_string().contains("imported from does not exist"),
            "{refused}"
        );
        assert_never_contacted(&listener).await;
    }

    /// A running container named `name` that publishes `port` exactly as the
    /// service's would, but carries no Temps ownership label.
    fn unlabelled_container(fake: &temps_docker_capture::FakeDocker, name: &str, port: u16) {
        let binding = serde_json::json!([{ "HostIp": "127.0.0.1", "HostPort": port.to_string() }]);
        fake.respond(
            temps_docker_capture::Method::GET,
            &format!("/containers/{name}/json"),
            200,
            serde_json::json!({
                "Id": name,
                "Name": format!("/{name}"),
                "Config": { "Labels": {} },
                "State": { "Running": true, "Status": "running" },
                "HostConfig": { "PortBindings": { "5432/tcp": binding.clone() } },
                "NetworkSettings": { "Ports": { "5432/tcp": binding } },
            }),
        );
    }

    /// Review of #2555: a worker filled `container_name` with the derived
    /// name before verifying, so a managed service was checked as an
    /// imported one and a running container with the expected name and
    /// binding but no ownership label was trusted with the admin password.
    /// Managed or imported is decided from the stored configuration, so the
    /// container is refused on provisioning and on preview, and nothing
    /// connects to its port.
    #[tokio::test]
    async fn an_unlabelled_container_with_the_managed_name_is_refused_on_a_worker() {
        let (listener, port) = stranger().await;
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        unlabelled_container(&fake, "postgres-orders", port);

        let provisioned = provision_runtime_environment(
            "orders".to_string(),
            ServiceType::Postgres,
            postgres_config(port),
            "shop",
            "production",
            Arc::new(fake.docker()),
            PublishedReach::default(),
            None,
        )
        .await;
        let previewed = preview_runtime_environment(
            "orders".to_string(),
            ServiceType::Postgres,
            postgres_config(port),
            "shop",
            "production",
            Arc::new(fake.docker()),
            PublishedReach::default(),
        )
        .await;
        for result in [provisioned, previewed] {
            let Err(RuntimeProvisioningError::Provider(EngineError::EndpointNotVerified {
                reason,
                container,
                ..
            })) = &result
            else {
                panic!("expected EndpointNotVerified, got {result:?}");
            };
            assert_eq!(container, "postgres-orders");
            assert!(reason.contains("label"), "{reason}");
        }
        assert_never_contacted(&listener).await;
    }

    /// A legacy container (the raw service name) is adopted only when it
    /// carries the service's ownership label: an operator's container that
    /// happens to have the name is never adopted.
    #[tokio::test]
    async fn an_unlabelled_legacy_container_is_never_adopted() {
        let (listener, port) = stranger().await;
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        unlabelled_container(&fake, "orders", port);

        let result = provision_runtime_environment(
            "orders".to_string(),
            ServiceType::Postgres,
            postgres_config(port),
            "shop",
            "production",
            Arc::new(fake.docker()),
            PublishedReach::default(),
            None,
        )
        .await;
        let Err(RuntimeProvisioningError::Provider(EngineError::EndpointNotVerified {
            container,
            ..
        })) = &result
        else {
            panic!("expected EndpointNotVerified, got {result:?}");
        };
        assert_eq!(container, "orders");
        assert!(
            !fake
                .calls()
                .iter()
                .any(|call| call.to_string().contains("/rename")),
            "nothing is adopted: {:?}",
            fake.calls()
        );
        assert_never_contacted(&listener).await;
    }

    /// Review of #2555: provisioning renamed a legacy worker Redis container
    /// `cache` to `redis-cache`. Docker keeps its labels, which name `cache`,
    /// so the next ownership check refused `redis-cache` and provisioning
    /// failed then and on every retry, while the control plane still
    /// stopped and started `cache` (it resolves the legacy name while no
    /// canonical container exists). It is adopted under its own name, as
    /// often as it is provisioned, and nothing is renamed.
    #[tokio::test]
    async fn a_legacy_worker_container_is_adopted_under_its_own_name() {
        let (_listener, port) = stranger().await;
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        redis_container(
            &fake,
            "cache",
            port,
            serde_json::json!({
                "sh.temps.managed": "true",
                "sh.temps.service": "true",
                "sh.temps.service.type": "redis",
                "sh.temps.service.name": "cache",
            }),
        );
        // A rename would succeed: what is checked is that none is asked for.
        fake.respond(
            temps_docker_capture::Method::POST,
            "/containers/cache/rename",
            204,
            serde_json::json!({}),
        );
        let docker = Arc::new(fake.docker());
        let mut config = managed_worker_redis(port);
        if let Some(parameters) = config.parameters.as_object_mut() {
            parameters.remove("container_name");
            parameters.remove("container_id");
        }
        let instance = runtime_instance(
            "cache",
            ServiceType::Redis,
            &config.parameters,
            docker.clone(),
        )
        .expect("a Redis engine");

        for attempt in 1..=2 {
            let mut provisioned = config.clone();
            adopt_runtime_container(&docker, instance.as_ref(), &mut provisioned)
                .await
                .unwrap_or_else(|error| panic!("attempt {attempt}: {error}"));
            assert_eq!(
                provisioned.parameters["container_name"], "cache",
                "attempt {attempt}"
            );
            validate_owned_container_port(
                &mut provisioned,
                instance.as_ref(),
                &docker,
                PublishedReach::default(),
            )
            .await
            .unwrap_or_else(|error| panic!("attempt {attempt}: {error:?}"));
        }
        assert!(
            !fake
                .calls()
                .iter()
                .any(|call| call.to_string().contains("/rename")),
            "nothing is renamed: {:?}",
            fake.calls()
        );
    }

    /// Review of #2555: a legacy RustFS worker container `assets` passed
    /// adoption, but RustFS's `init` knows only its own container,
    /// `rustfs-assets`: it created that one, empty, on another volume, and
    /// the service's environment pointed at it, away from the buckets. An
    /// engine that cannot address the legacy container is refused, before
    /// any container is created or changed.
    #[tokio::test]
    async fn a_legacy_container_its_engine_cannot_address_is_refused() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/assets/json",
            200,
            serde_json::json!({
                "Id": "legacy-container-id",
                "Name": "/assets",
                "Config": { "Labels": {
                    "sh.temps.managed": "true",
                    "sh.temps.service": "true",
                    "sh.temps.service.type": "rustfs",
                    "sh.temps.service.name": "assets",
                } },
                "State": { "Running": true, "Status": "running" },
            }),
        );
        let config = ServiceConfig {
            name: "assets".to_string(),
            service_type: ServiceType::Rustfs,
            version: None,
            parameters: serde_json::json!({
                "host": "localhost",
                "port": "9000",
                "access_key": "rustfs-access-key",
                "secret_key": "rustfs-secret-key",
            }),
        };

        let result = provision_runtime_environment(
            "assets".to_string(),
            ServiceType::Rustfs,
            config,
            "shop",
            "production",
            Arc::new(fake.docker()),
            PublishedReach::default(),
            None,
        )
        .await;

        let Err(RuntimeProvisioningError::LegacyContainerNotAddressable {
            container,
            canonical,
            ..
        }) = &result
        else {
            panic!("expected LegacyContainerNotAddressable, got {result:?}");
        };
        assert_eq!(
            (container.as_str(), canonical.as_str()),
            ("assets", "rustfs-assets")
        );
        assert!(
            fake.calls()
                .iter()
                .all(|call| call.to_string().starts_with("GET ")),
            "nothing is created or changed: {:?}",
            fake.calls()
        );
    }

    /// A running Redis container named `name` publishing `port` as the
    /// service's would, labelled with `labels`.
    fn redis_container(
        fake: &temps_docker_capture::FakeDocker,
        name: &str,
        port: u16,
        labels: serde_json::Value,
    ) {
        let binding = serde_json::json!([{ "HostIp": "127.0.0.1", "HostPort": port.to_string() }]);
        fake.respond(
            temps_docker_capture::Method::GET,
            &format!("/containers/{name}/json"),
            200,
            serde_json::json!({
                "Id": "found-container-id",
                "Name": format!("/{name}"),
                "Config": { "Labels": labels },
                "State": { "Running": true, "Status": "running" },
                "HostConfig": { "PortBindings": { "6379/tcp": binding.clone() } },
                "NetworkSettings": { "Ports": { "6379/tcp": binding } },
            }),
        );
    }

    /// A managed Redis service on a worker, stored as the control plane
    /// stores it after the agent created its container: with the
    /// `container_name` and `container_id` the agent reported.
    fn managed_worker_redis(port: u16) -> ServiceConfig {
        ServiceConfig {
            name: "cache".to_string(),
            service_type: ServiceType::Redis,
            version: None,
            parameters: serde_json::json!({
                "host": "localhost",
                "port": port.to_string(),
                "password": "redis-admin-password",
                "container_name": "redis-cache",
                "container_id": "created-container-id",
            }),
        }
    }

    /// Review of #2555: a worker decided "imported" from `container_name`,
    /// which the control plane also stores for every service a worker
    /// created. A managed Redis on a worker was therefore checked as an
    /// imported one, and an unlabelled container with its name and binding
    /// was sent the admin password. A worker runs no imported service: the
    /// container must carry the service's ownership labels, on preview, on
    /// provisioning and on the endpoint check, and nothing connects to it.
    #[tokio::test]
    async fn a_managed_worker_service_with_a_stored_container_name_still_needs_its_labels() {
        let (listener, port) = stranger().await;
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        redis_container(&fake, "redis-cache", port, serde_json::json!({}));

        let provisioned = provision_runtime_environment(
            "cache".to_string(),
            ServiceType::Redis,
            managed_worker_redis(port),
            "shop",
            "production",
            Arc::new(fake.docker()),
            PublishedReach::default(),
            None,
        )
        .await;
        let previewed = preview_runtime_environment(
            "cache".to_string(),
            ServiceType::Redis,
            managed_worker_redis(port),
            "shop",
            "production",
            Arc::new(fake.docker()),
            PublishedReach::default(),
        )
        .await;
        let verified = verify_service_endpoint_on_node(
            managed_worker_redis(port),
            IpAddr::from([127, 0, 0, 1]),
            Arc::new(fake.docker()),
        )
        .await
        .map(|_| ());
        for result in [provisioned.map(|_| ()), previewed.map(|_| ()), verified] {
            let Err(RuntimeProvisioningError::Provider(EngineError::EndpointNotVerified {
                reason,
                container,
                ..
            })) = &result
            else {
                panic!("expected EndpointNotVerified, got {result:?}");
            };
            assert_eq!(container, "redis-cache");
            assert!(reason.contains("label"), "{reason}");
        }
        assert_never_contacted(&listener).await;
    }

    /// The labels a worker's agent creates a service's container with make it
    /// the service's own: a service created through the agent is verified,
    /// while the same labels naming another container are not.
    #[tokio::test]
    async fn a_container_the_agent_created_for_the_service_is_its_own() {
        let (_listener, port) = stranger().await;
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let agent_labels = |container: &str| {
            serde_json::json!({
                "sh.temps.managed": "true",
                "sh.temps.service": "true",
                "sh.temps.service.type": "redis",
                "sh.temps.service.name": container,
            })
        };
        redis_container(&fake, "redis-cache", port, agent_labels("redis-cache"));
        let verified = verify_service_endpoint_on_node(
            managed_worker_redis(port),
            IpAddr::from([127, 0, 0, 1]),
            Arc::new(fake.docker()),
        )
        .await
        .expect("the agent's own container is the service's");
        assert_eq!(verified.container, "redis-cache");

        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        redis_container(&fake, "redis-cache", port, agent_labels("redis-other"));
        let refused = verify_service_endpoint_on_node(
            managed_worker_redis(port),
            IpAddr::from([127, 0, 0, 1]),
            Arc::new(fake.docker()),
        )
        .await;
        assert!(
            matches!(
                refused,
                Err(RuntimeProvisioningError::Provider(
                    EngineError::EndpointNotVerified { .. }
                ))
            ),
            "{refused:?}"
        );
    }

    /// The origin of a service on this host is its record's: a recorded
    /// import, or (for one imported before the record had the column) the
    /// `container_name` only an import writes on this host.
    #[test]
    fn a_local_service_is_imported_only_as_its_record_says() {
        let none = serde_json::json!({});
        let legacy = serde_json::json!({ "container_name": "operator-db" });
        assert_eq!(
            ServiceOrigin::of_local_service(None, &none),
            ServiceOrigin::Managed
        );
        assert_eq!(
            ServiceOrigin::of_local_service(Some("operator-db"), &none),
            ServiceOrigin::Imported("operator-db".to_string())
        );
        assert_eq!(
            ServiceOrigin::of_local_service(None, &legacy),
            ServiceOrigin::Imported("operator-db".to_string())
        );
        assert_eq!(
            ServiceOrigin::of_local_service(Some("  "), &none),
            ServiceOrigin::Managed
        );
    }

    fn garage_config(s3_port: u16, admin_port: u16) -> ServiceConfig {
        ServiceConfig {
            name: "media".to_string(),
            service_type: ServiceType::S3,
            version: None,
            parameters: serde_json::json!({
                "backend": "garage",
                "host": "localhost",
                "port": s3_port.to_string(),
                "admin_port": admin_port.to_string(),
                "access_key": "GK0123456789abcdef01234567",
                "secret_key": "s".repeat(64),
                "admin_token": "admin-token-value",
                "rpc_secret": "r".repeat(64),
                "region": "us-east-1",
                "buckets": ["uploads"],
            }),
        }
    }

    fn garage_container(
        fake: &temps_docker_capture::FakeDocker,
        name: &str,
        s3_port: u16,
        admin_port: u16,
    ) {
        garage_container_on(fake, name, "127.0.0.1", s3_port, admin_port);
    }

    /// A Garage container labelled as service `media`'s, publishing both its
    /// ports on `host_ip`.
    fn garage_container_on(
        fake: &temps_docker_capture::FakeDocker,
        name: &str,
        host_ip: &str,
        s3_port: u16,
        admin_port: u16,
    ) {
        fake.respond(
            temps_docker_capture::Method::GET,
            &format!("/containers/{name}/json"),
            200,
            serde_json::json!({
                "Id": "garage-container-id",
                "Name": format!("/{name}"),
                "Config": { "Labels": {
                    "temps.service_type": "s3",
                    "temps.service_name": "media",
                } },
                "State": { "Running": true, "Status": "running" },
                "NetworkSettings": { "Ports": {
                    "3900/tcp": [{ "HostIp": host_ip, "HostPort": s3_port.to_string() }],
                    "3903/tcp": [{ "HostIp": host_ip, "HostPort": admin_port.to_string() }]
                } },
            }),
        );
    }

    /// Review of #2555: a Garage key was revoked with the admin token at the
    /// stored admin port, which nothing checked: only the S3 port was. Every
    /// port the token is sent to must be the container's own.
    #[tokio::test]
    async fn a_garage_key_is_never_revoked_at_an_admin_port_the_container_does_not_publish() {
        let (listener, admin_port) = stranger().await;
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let config = garage_config(39000, admin_port);
        let name = runtime_instance(
            "media",
            ServiceType::S3,
            &config.parameters,
            Arc::new(fake.docker()),
        )
        .expect("a Garage engine")
        .get_docker_container_name();
        // The S3 port is its own; the admin port is published elsewhere.
        garage_container(&fake, &name, 39000, admin_port.wrapping_add(1));

        let result = revoke_runtime_environment(
            "media".to_string(),
            ServiceType::S3,
            config.clone(),
            "shop",
            "production",
            Arc::new(fake.docker()),
            PublishedReach::default(),
        )
        .await;
        let Err(RuntimeProvisioningError::Provider(EngineError::EndpointNotVerified {
            reason,
            ..
        })) = &result
        else {
            panic!("expected EndpointNotVerified, got {result:?}");
        };
        assert!(
            reason.contains(&format!("host port {admin_port} for 3903/tcp")),
            "{reason}"
        );
        assert_never_contacted(&listener).await;

        // Both ports where they are stored: the node confirms the endpoint,
        // naming the container it saw.
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        garage_container(&fake, &name, 39000, admin_port);
        let loopback = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let verified =
            verify_service_endpoint_on_node(config.clone(), loopback, Arc::new(fake.docker()))
                .await
                .expect("its own container on both ports");
        assert_eq!(verified.container_id, "garage-container-id");
        assert_eq!(
            verified.ports,
            vec![
                ("3900".to_string(), 39000),
                ("3903".to_string(), admin_port)
            ]
        );
    }

    /// Review of #2555: a worker confirmed a service published on its
    /// stored ports without asking on which address. The control plane dials
    /// the node's data address, and only a binding there (or on every
    /// interface) receives that connection.
    #[tokio::test]
    async fn a_worker_confirms_only_a_binding_on_the_address_it_is_dialled_at() {
        let config = garage_config(39000, 39030);
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let name = runtime_instance(
            "media",
            ServiceType::S3,
            &config.parameters,
            Arc::new(fake.docker()),
        )
        .expect("a Garage engine")
        .get_docker_container_name();
        garage_container_on(&fake, &name, "10.100.0.8", 39000, 39030);
        let data_address: IpAddr = "10.100.0.7".parse().expect("an address");

        let error =
            verify_service_endpoint_on_node(config.clone(), data_address, Arc::new(fake.docker()))
                .await
                .expect_err("published on another interface");
        assert!(error.to_string().contains("not on 10.100.0.7"), "{error}");

        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        garage_container_on(&fake, &name, "10.100.0.7", 39000, 39030);
        verify_service_endpoint_on_node(config, data_address, Arc::new(fake.docker()))
            .await
            .expect("published on the address it is dialled at");
    }

    fn garage_instance(
        config: &ServiceConfig,
        fake: &temps_docker_capture::FakeDocker,
    ) -> Box<dyn ExternalService> {
        runtime_instance(
            "media",
            ServiceType::S3,
            &config.parameters,
            Arc::new(fake.docker()),
        )
        .expect("a Garage engine")
    }

    /// Review of #2555: a Mac worker's relay listens on loopback and
    /// forwards to the address the worker publishes on, so a client dialling
    /// loopback reaches the binding on that address. The binding is checked
    /// where the relay delivers the connection, and the client still dials
    /// loopback.
    #[tokio::test]
    async fn a_mac_relay_is_checked_against_the_address_it_forwards_to() {
        let mesh: IpAddr = "10.100.0.8".parse().expect("an address");
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let mut config = garage_config(39000, 39030);
        let instance = garage_instance(&config, &fake);
        garage_container_on(
            &fake,
            &instance.get_docker_container_name(),
            "10.100.0.8",
            39000,
            39030,
        );
        let docker = fake.docker();

        let relayed = PublishedReach::relayed(mesh);
        assert_eq!(relayed.connect_address(), None, "the client dials loopback");
        let verified = verified_service_endpoint_via(
            &mut config,
            instance.as_ref(),
            &docker,
            relayed,
            &ServiceOrigin::Managed,
        )
        .await
        .expect("the relay delivers loopback connections to the mesh binding");
        assert_eq!(verified.container_id, "garage-container-id");
        assert_eq!(config.parameters["host"], "127.0.0.1");

        // Without the relay, loopback reaches nothing on this node.
        let mut config = garage_config(39000, 39030);
        let error = verified_service_endpoint_via(
            &mut config,
            instance.as_ref(),
            &docker,
            PublishedReach::direct(None),
            &ServiceOrigin::Managed,
        )
        .await
        .expect_err("nothing is bound on loopback");
        assert!(error.to_string().contains("not on 127.0.0.1"), "{error}");
    }

    /// Review of #2555: a worker checked its own services against the stored
    /// `localhost`, while it publishes them on its bind address. The check
    /// uses the address the worker connects through, the one it publishes
    /// on; `localhost` with nothing bound there is still refused.
    #[tokio::test]
    async fn a_worker_checks_its_services_at_the_address_it_publishes_on() {
        let bind: IpAddr = "10.100.0.8".parse().expect("an address");
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let mut config = garage_config(39000, 39030);
        let instance = garage_instance(&config, &fake);
        garage_container_on(
            &fake,
            &instance.get_docker_container_name(),
            "10.100.0.8",
            39000,
            39030,
        );
        let docker = fake.docker();

        let reach = PublishedReach::direct(Some(bind));
        resolve_runtime_target(&mut config, reach.connect_address())
            .expect("the stored loopback host resolves to the bind address");
        verified_service_endpoint_via(
            &mut config,
            instance.as_ref(),
            &docker,
            reach,
            &ServiceOrigin::Managed,
        )
        .await
        .expect("published on the worker's bind address");
        assert_eq!(config.parameters["host"], "10.100.0.8");

        let mut config = garage_config(39000, 39030);
        let error = verified_service_endpoint_via(
            &mut config,
            instance.as_ref(),
            &docker,
            PublishedReach::direct(None),
            &ServiceOrigin::Managed,
        )
        .await
        .expect_err("nothing is bound on loopback");
        assert!(error.to_string().contains("not on 127.0.0.1"), "{error}");
    }

    fn rustfs_config() -> ServiceConfig {
        ServiceConfig {
            name: "media".to_string(),
            service_type: ServiceType::S3,
            version: None,
            parameters: serde_json::json!({
                "backend": "rustfs",
                "host": "localhost",
                "port": "39100",
                "access_key": "rustfs-admin",
                "secret_key": "s".repeat(40),
                "region": "us-east-1",
            }),
        }
    }

    /// A RustFS container named `name` publishing its API on `host_ip`,
    /// labelled as service `media`'s when `labelled`.
    fn rustfs_container(
        fake: &temps_docker_capture::FakeDocker,
        name: &str,
        host_ip: &str,
        labelled: bool,
    ) {
        let labels = if labelled {
            serde_json::json!({
                "temps.service_type": "s3",
                "temps.service_name": "media",
            })
        } else {
            serde_json::json!({})
        };
        fake.respond(
            temps_docker_capture::Method::GET,
            &format!("/containers/{name}/json"),
            200,
            serde_json::json!({
                "Id": "rustfs-container-id",
                "Name": format!("/{name}"),
                "Config": { "Labels": labels },
                "State": { "Running": true, "Status": "running" },
                "NetworkSettings": { "Ports": {
                    "9000/tcp": [{ "HostIp": host_ip, "HostPort": "39100" }]
                } },
            }),
        );
    }

    fn rustfs_container_name(fake: &temps_docker_capture::FakeDocker) -> String {
        runtime_instance(
            "media",
            ServiceType::S3,
            &rustfs_config().parameters,
            Arc::new(fake.docker()),
        )
        .expect("a RustFS engine")
        .get_docker_container_name()
    }

    /// Review of #2555: RustFS revokes a key through an `rc` session that
    /// reaches the container over the internal Docker network, yet the
    /// revoke required a host binding on loopback, so a worker publishing
    /// only on its private address could never unlink a project. No host
    /// binding is involved on that path: the container's identity is what
    /// is confirmed, and the revoke goes on to the `rc` helper.
    #[tokio::test]
    async fn a_rustfs_key_is_revoked_over_the_container_network_on_a_private_binding() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let name = rustfs_container_name(&fake);
        rustfs_container(&fake, &name, "10.100.0.8", true);

        let result = revoke_runtime_environment(
            "media".to_string(),
            ServiceType::S3,
            rustfs_config(),
            "shop",
            "production",
            Arc::new(fake.docker()),
            PublishedReach::direct(Some("10.100.0.8".parse().expect("an address"))),
        )
        .await;
        // The fake daemon refuses to create the helper: everything before it,
        // the endpoint check included, passed.
        let error = result.expect_err("the fake daemon creates no helper");
        assert!(
            error
                .to_string()
                .contains("creating the rc helper container"),
            "{error}"
        );
        assert!(
            fake.calls()
                .iter()
                .any(|call| call.method == "POST" && call.path == "/containers/create"),
            "the revoke reached the rc helper"
        );
    }

    /// Over the internal Docker network the container's ownership label is
    /// what proves it is the service's: an unlabelled container with the
    /// expected name is never sent the service's admin credentials.
    #[tokio::test]
    async fn an_unlabelled_container_is_refused_over_the_container_network() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let name = rustfs_container_name(&fake);
        rustfs_container(&fake, &name, "10.100.0.8", false);

        let result = revoke_runtime_environment(
            "media".to_string(),
            ServiceType::S3,
            rustfs_config(),
            "shop",
            "production",
            Arc::new(fake.docker()),
            PublishedReach::direct(Some("10.100.0.8".parse().expect("an address"))),
        )
        .await;
        assert!(
            matches!(
                &result,
                Err(RuntimeProvisioningError::Provider(
                    EngineError::EndpointNotVerified { .. }
                ))
            ),
            "{result:?}"
        );
        assert!(
            !fake
                .calls()
                .iter()
                .any(|call| call.path == "/containers/create"),
            "no helper was started for a container that is not the service's"
        );
    }
}
