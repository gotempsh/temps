// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use temps_core::url_validation::{resolve_and_validate_domain, validate_outbound_ip};
use temps_providers_core::query::{
    ContainerInfo, ContainerPath, DataError, DataSource, EntityInfo, QueryOptions, QueryResult,
    Result,
};
use temps_providers_mongodb::query::MongoDBSource;
use temps_providers_postgres::query::PostgresSource;
use temps_providers_redis::query::RedisSource;
use temps_providers_s3::query::S3Source;
use tokio::sync::RwLock;
use tracing::{debug, error, info, warn};

use crate::externalsvc::mariadb::MariaDbInputConfig;
use crate::externalsvc::mongodb::MongodbInputConfig;
use crate::externalsvc::postgres::PostgresInputConfig;
use crate::externalsvc::redis::RedisInputConfig;
use crate::externalsvc::rustfs::RustfsConfig;
use crate::externalsvc::s3::S3InputConfig;
use crate::ExternalServiceManager;
use temps_providers_mariadb::query::MariaDbSource;

/// Domain separation for the explorer role's password. Changing it changes
/// every derived password, which is safe only because
/// [`QueryService::ensure_readonly_user`] sets the password on each new
/// connection instead of assuming the stored one still matches.
const EXPLORER_PASSWORD_TAG: &str = "temps-explorer-password-v1";

/// The password of the read-only explorer role on `host`. It is derived rather
/// than stored, and changes when the administrator password does.
fn derive_explorer_password(
    host: &str,
    admin_password: &str,
) -> std::result::Result<String, DataError> {
    let mut mac = Hmac::<Sha256>::new_from_slice(admin_password.as_bytes()).map_err(|error| {
        DataError::InvalidConfiguration(format!(
            "Cannot derive the explorer password for PostgreSQL host '{host}': {error}"
        ))
    })?;
    mac.update(format!("{EXPLORER_PASSWORD_TAG}:{host}").as_bytes());
    Ok(format!("te_{}", hex::encode(mac.finalize().into_bytes())))
}

/// Cache of active connections by (service_id, database_name)
type ConnectionCache = HashMap<(i32, String), CachedSource>;

/// A cached data source, and the container address it was built for when it
/// dials a service's container over the Temps network. A source reconnects
/// on its own (a Redis connection manager, a database pool) to the address
/// it was built with, sending the service's credentials; once Docker gives
/// that address to another container the source must be rebuilt, so the
/// address is confirmed again before every reuse.
#[derive(Clone)]
struct CachedSource {
    source: Arc<dyn DataSource>,
    pinned: Option<crate::services::LocalContainerAddress>,
}

/// Whether a source built for `pinned` may still be used when the daemon now
/// confirms `current` for the service's container.
fn pinned_address_unchanged(
    pinned: Option<crate::services::LocalContainerAddress>,
    current: Option<crate::services::LocalContainerAddress>,
) -> bool {
    pinned.is_none() || pinned == current
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum PostgresConnectionPolicy {
    Standard,
    ManagedPrivate,
    /// The host is the daemon-reported address of the service's container on
    /// the Temps network (see [`use_container_address`]).
    LocalContainer,
}

impl PostgresConnectionPolicy {
    async fn connect(
        self,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
        database: &str,
    ) -> Result<PostgresSource> {
        match self {
            Self::Standard => {
                PostgresSource::connect(host, port, username, password, database).await
            }
            Self::ManagedPrivate => {
                PostgresSource::connect_private(host, port, username, password, database).await
            }
            Self::LocalContainer => {
                let address = host.parse::<IpAddr>().map_err(|_| {
                    DataError::InvalidConfiguration(format!(
                        "PostgreSQL container address '{host}' is not an IP address"
                    ))
                })?;
                PostgresSource::connect_local_container(address, port, username, password, database)
                    .await
            }
        }
    }
}

/// Where a standalone service's dial host came from, which decides how it is
/// vetted and which transport it may use.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum StandaloneHostOrigin {
    /// The service's own parameters, set by whoever created it.
    Service,
    /// The data address of the worker node it is placed on.
    Node,
    /// The address the Docker daemon reported for its container on the Temps
    /// network, for a control plane that itself runs in a container.
    LocalContainer,
}

impl StandaloneHostOrigin {
    /// Whether the host came from a record Temps wrote itself rather than
    /// from the service's parameters (see [`vet_dial_target`]).
    fn is_trusted_record(self) -> bool {
        !matches!(self, Self::Service)
    }
}

/// Point a service on this control plane's own Docker daemon at its
/// container's address on the Temps network, and the port its engine listens
/// on there. Every engine but Postgres embeds the host in a URL, where an IPv6
/// literal must be bracketed.
fn use_container_address(
    parameters: &mut serde_json::Value,
    service_type: &crate::externalsvc::ServiceType,
    container: crate::services::LocalContainerAddress,
) -> bool {
    let Some(params) = parameters.as_object_mut() else {
        return false;
    };
    let host = match service_type {
        crate::externalsvc::ServiceType::Postgres => container.address.to_string(),
        _ => url_host(container.address),
    };
    params.insert("host".to_string(), serde_json::Value::String(host));
    params.insert(
        "port".to_string(),
        serde_json::Value::String(container.port.to_string()),
    );
    true
}

/// Replace a worker-placed service's loopback `host` with its node's data
/// address. Every engine but Postgres embeds the host in a URL, where an IPv6
/// literal must be bracketed; the Postgres source takes a bare host. A host
/// the operator set explicitly is kept.
///
/// Returns whether the host was replaced, i.e. whether it now comes from the
/// node record rather than from the service's own parameters. That decides
/// how it is vetted: see [`vet_dial_target`].
fn use_worker_host(
    parameters: &mut serde_json::Value,
    service_type: &crate::externalsvc::ServiceType,
    data_address: &str,
) -> bool {
    let Some(params) = parameters.as_object_mut() else {
        return false;
    };
    let stored = params.get("host").and_then(|v| v.as_str()).unwrap_or("");
    if !temps_core::node_address::is_local_service_host(stored) {
        return false;
    }
    let host = match service_type {
        crate::externalsvc::ServiceType::Postgres => data_address.to_string(),
        _ => temps_core::node_address::url_host(data_address),
    };
    params.insert("host".to_string(), serde_json::Value::String(host));
    true
}

fn postgres_connection_target(
    cluster_primary: Option<(String, u16)>,
    standalone_host: String,
    standalone_port: u16,
    standalone_host_origin: StandaloneHostOrigin,
) -> (String, u16, PostgresConnectionPolicy) {
    let policy = match (&cluster_primary, standalone_host_origin) {
        (Some(_), _) => PostgresConnectionPolicy::ManagedPrivate,
        // A standalone service on a worker is dialled at the node's private
        // data address, like a cluster primary: it must stay on that network.
        (None, StandaloneHostOrigin::Node) => PostgresConnectionPolicy::ManagedPrivate,
        (None, StandaloneHostOrigin::LocalContainer) => PostgresConnectionPolicy::LocalContainer,
        (None, StandaloneHostOrigin::Service) => PostgresConnectionPolicy::Standard,
    };
    match cluster_primary {
        Some((host, port)) => (host, port, policy),
        None => (standalone_host, standalone_port, policy),
    }
}

/// Parse a stored port string, refusing anything that is not a plain `u16`.
///
/// The port is interpolated into Redis / MongoDB / S3 / MariaDB connection
/// strings, so a value such as `6379/evil?x=y` must never reach them.
fn parse_query_port(service_id: i32, raw: &str) -> Result<u16> {
    raw.trim().parse::<u16>().map_err(|e| {
        DataError::InvalidConfiguration(format!("Service {service_id}: invalid port '{raw}': {e}"))
    })
}

/// `host` in the form a URL authority needs: IPv6 literals bracketed.
fn url_host(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    }
}

/// The host to dial for a data-browser connection.
///
/// `trusted_record` hosts were not typed by whoever created the service: they
/// come from the node record (see [`use_worker_host`]), which the control
/// plane wrote when the worker joined, or from the Docker daemon's report of
/// the service's own container (see [`use_container_address`]). Both are
/// normally private or non-routable, so the operator-trust check in
/// [`vet_query_target`] would refuse them. They must still be IP literals, so
/// nothing else can be spliced into a connection string. Every other host
/// goes through [`vet_query_target`].
async fn vet_dial_target(
    service_id: i32,
    host: &str,
    port: u16,
    trusted_record: bool,
) -> Result<String> {
    if !trusted_record {
        return vet_query_target(service_id, host, port).await;
    }
    let trimmed = host.trim();
    let bare = trimmed
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(trimmed);
    bare.parse::<IpAddr>().map(url_host).map_err(|_| {
        DataError::InvalidConfiguration(format!(
            "Service {service_id}: the address '{bare}' Temps recorded for it (its node's data \
             address or its container's address) is not an IP address"
        ))
    })
}

/// SSRF guard for data-browser connections, mirroring the data-import guard
/// (`data_import::source::pin_source_hosts`).
///
/// The host and port of an external service come from the user who created
/// it, so without this check the query path was a way to make the control
/// plane open TCP connections to any internal address. Returns the host to
/// put in the connection string:
///
/// * an explicit loopback host (`localhost`, `127.0.0.0/8`, `::1`) is
///   returned unchanged: Temps-managed service containers publish their port
///   on the Temps host, so this is the default and only way the control plane
///   reaches a standalone managed service;
/// * any other IP literal must pass [`validate_outbound_ip`] (public, or
///   inside the operator's trusted private networks; cloud metadata never);
/// * a name is resolved with [`resolve_and_validate_domain`] -- every address
///   must pass the same policy -- and one validated address is returned so the
///   caller dials exactly what was checked (DNS pinning). A name that merely
///   *resolves* to loopback is refused like any other internal address.
async fn vet_query_target(service_id: i32, host: &str, port: u16) -> Result<String> {
    let trimmed = host.trim();
    let bare = trimmed
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(trimmed);
    let refused = |reason: String| {
        DataError::InvalidConfiguration(format!(
            "Service {service_id}: host '{bare}' cannot be queried: {reason} -- the host must be \
             this server (localhost), a publicly reachable address, or inside a trusted private \
             network (Settings > Security > Trusted private networks)"
        ))
    };
    if bare.is_empty() {
        return Err(refused("the host is empty".to_string()));
    }

    if let Ok(ip) = bare.parse::<IpAddr>() {
        let canonical = match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
            IpAddr::V4(_) => ip,
        };
        if !canonical.is_loopback() {
            validate_outbound_ip(canonical).map_err(|e| refused(e.to_string()))?;
        }
        return Ok(url_host(canonical));
    }

    let lower = bare.to_ascii_lowercase();
    if lower == "localhost" {
        return Ok(bare.to_string());
    }

    // Names are spliced into connection strings; anything outside DNS
    // label syntax could smuggle userinfo, extra hosts or options.
    let valid_name = bare.split('.').all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && label
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    });
    if !valid_name {
        return Err(refused("it is not a valid host name".to_string()));
    }
    if lower.ends_with(".localhost") {
        return Err(refused("it is a loopback name".to_string()));
    }

    let addresses = resolve_and_validate_domain(bare, port)
        .await
        .map_err(|e| refused(e.to_string()))?;
    // Prefer IPv4, like the data-import guard; every address was validated.
    let ip = addresses
        .iter()
        .map(|a| a.ip())
        .find(IpAddr::is_ipv4)
        .or_else(|| addresses.first().map(|a| a.ip()))
        .ok_or_else(|| refused("it resolves to no address".to_string()))?;
    Ok(url_host(ip))
}

/// Wall-clock ceiling applied to a data-browser query when the caller does not
/// supply one.
///
/// Matches `QueryOptions::default()`. Long enough that an honest query over a
/// large table on a busy box still completes; short enough that a request which
/// is never going to finish stops holding a connection. This is a browser, not
/// a reporting tool — anything slower than this wants a real client.
pub const DEFAULT_QUERY_TIMEOUT_MS: u64 = 30_000;

/// Hard ceiling on the caller-supplied timeout.
///
/// The deadline is the only thing bounding how long one request can hold a
/// control-plane task and a connection to the operator's database, so it must
/// not itself be caller-controlled without limit.
pub const MAX_QUERY_TIMEOUT_MS: u64 = 60_000;

/// Resolve the effective query deadline, clamped to [`MAX_QUERY_TIMEOUT_MS`].
///
/// Split out and public so the handler layer and the tests agree on the value
/// without duplicating the clamp.
pub fn effective_timeout_ms(requested: Option<u64>) -> u64 {
    requested
        .unwrap_or(DEFAULT_QUERY_TIMEOUT_MS)
        .clamp(1, MAX_QUERY_TIMEOUT_MS)
}

/// Service for managing query connections to external services
pub struct QueryService {
    external_service_manager: Arc<ExternalServiceManager>,
    connections: Arc<RwLock<ConnectionCache>>,
}

impl QueryService {
    pub fn new(external_service_manager: Arc<ExternalServiceManager>) -> Self {
        Self {
            external_service_manager,
            connections: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// The read-only user name used for explorer/query connections.
    const EXPLORER_USER: &'static str = "temps_explorer";

    /// Ensure a read-only `temps_explorer` user exists on the PostgreSQL instance
    /// and has SELECT-only access to the target database schemas.
    /// Connects as the admin user, creates the role if missing, and grants permissions.
    /// Returns the password for the explorer user.
    async fn ensure_readonly_user(
        host: &str,
        port: u16,
        admin_user: &str,
        admin_password: &str,
        database: &str,
        connection_policy: PostgresConnectionPolicy,
    ) -> std::result::Result<String, DataError> {
        // The role statement below sets this password even when the role
        // already exists, so a role provisioned with an earlier derivation
        // moves to this one the next time a connection is opened.
        let explorer_password = derive_explorer_password(host, admin_password)?;

        // Connect as admin to the target database
        let pg_source = connection_policy
            .connect(host, port, admin_user, admin_password, database)
            .await
            .map_err(|e| {
                DataError::ConnectionFailed(format!(
                    "Failed to connect as admin to provision read-only user: {}",
                    e
                ))
            })?;

        // Create the role if it doesn't exist (role is cluster-wide)
        let create_role_sql = format!(
            "DO $$ BEGIN \
               IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = '{}') THEN \
                 CREATE ROLE {} LOGIN PASSWORD '{}'; \
               ELSE \
                 ALTER ROLE {} PASSWORD '{}'; \
               END IF; \
             END $$",
            Self::EXPLORER_USER,
            Self::EXPLORER_USER,
            explorer_password.replace('\'', "''"),
            Self::EXPLORER_USER,
            explorer_password.replace('\'', "''"),
        );

        pg_source.execute_raw(&create_role_sql).await.map_err(|e| {
            DataError::QueryFailed(format!("Failed to create read-only role: {}", e))
        })?;

        // Grant CONNECT on the database
        let grant_connect = format!(
            "GRANT CONNECT ON DATABASE \"{}\" TO {}",
            database.replace('"', "\"\""),
            Self::EXPLORER_USER,
        );
        pg_source
            .execute_raw(&grant_connect)
            .await
            .map_err(|e| DataError::QueryFailed(format!("Failed to grant CONNECT: {}", e)))?;

        // Grant USAGE on all schemas and SELECT on all tables
        let grant_sql = format!(
            "DO $$ DECLARE s record; BEGIN \
               FOR s IN SELECT schema_name FROM information_schema.schemata \
                 WHERE schema_name NOT IN ('information_schema') LOOP \
                 EXECUTE format('GRANT USAGE ON SCHEMA %I TO {}', s.schema_name); \
                 EXECUTE format('GRANT SELECT ON ALL TABLES IN SCHEMA %I TO {}', s.schema_name); \
                 EXECUTE format('ALTER DEFAULT PRIVILEGES IN SCHEMA %I GRANT SELECT ON TABLES TO {}', s.schema_name); \
               END LOOP; \
             END $$",
            Self::EXPLORER_USER,
            Self::EXPLORER_USER,
            Self::EXPLORER_USER,
        );
        pg_source.execute_raw(&grant_sql).await.map_err(|e| {
            DataError::QueryFailed(format!("Failed to grant SELECT privileges: {}", e))
        })?;

        info!(
            "Read-only explorer user '{}' provisioned for database '{}'",
            Self::EXPLORER_USER,
            database
        );

        Ok(explorer_password)
    }

    /// Get or create a connection to a specific database
    /// If force_new is true, bypass cache and create a new connection
    async fn get_connection_for_database_internal(
        &self,
        service_id: i32,
        database: &str,
        force_new: bool,
    ) -> Result<Arc<dyn DataSource>> {
        let cache_key = (service_id, database.to_string());

        // Check if we already have a connection (unless force_new)
        if !force_new {
            let cached = self.connections.read().await.get(&cache_key).cloned();
            if let Some(cached) = cached {
                let current = match cached.pinned {
                    None => None,
                    Some(_) => self.current_container_address(service_id).await?,
                };
                if pinned_address_unchanged(cached.pinned, current) {
                    debug!(
                        "Reusing existing connection for service {} database {}",
                        service_id, database
                    );
                    return Ok(cached.source);
                }
                warn!(
                    service_id,
                    database,
                    "The container of service {} is no longer at the address its cached connection \
                     was built for; reconnecting",
                    service_id
                );
                // Only the source this check was about: a concurrent request
                // may already have replaced it, and that one is in use. The
                // lock is released before closing, which waits for the
                // source's connections to come back.
                let stale = {
                    let mut connections = self.connections.write().await;
                    match connections.get(&cache_key) {
                        Some(current) if Arc::ptr_eq(&current.source, &cached.source) => {
                            connections.remove(&cache_key)
                        }
                        _ => None,
                    }
                };
                if let Some(stale) = stale {
                    let _ = stale.source.close().await;
                }
            }
        }

        debug!(
            "Creating new connection for service {} database {}",
            service_id, database
        );

        // Get service configuration
        let mut service = self
            .external_service_manager
            .get_service_config(service_id)
            .await
            .map_err(|e| DataError::ConnectionFailed(format!("Service not found: {}", e)))?;

        // A standalone service on a worker node is stored with a loopback
        // host, which is the wrong machine from here: dial the worker's data
        // address instead. Cluster services resolve their primary below.
        let placement = self
            .external_service_manager
            .get_service(service_id)
            .await
            .map_err(|e| DataError::ConnectionFailed(format!("Service not found: {}", e)))?;
        let mut host_origin = StandaloneHostOrigin::Service;
        let mut pinned = None;
        if placement.topology != "cluster" {
            let worker_address = self
                .external_service_manager
                .worker_data_address(&placement)
                .await
                .map_err(|e| {
                    DataError::ConnectionFailed(format!(
                        "Cannot resolve the node hosting service {}: {}",
                        service_id, e
                    ))
                })?;
            if let Some(address) = worker_address {
                if use_worker_host(&mut service.parameters, &service.service_type, &address) {
                    host_origin = StandaloneHostOrigin::Node;
                }
            }
        }
        // A control plane that itself runs in a container reaches a service on
        // its own Docker daemon over the Temps network, at the address the
        // daemon reports for the service's container: the stored loopback
        // address is this container's own.
        if host_origin == StandaloneHostOrigin::Service {
            let local = self
                .external_service_manager
                .local_container_address(&placement, &service)
                .await
                .map_err(|e| DataError::ConnectionFailed(e.to_string()))?;
            if let Some(local) = local {
                if use_container_address(&mut service.parameters, &service.service_type, local) {
                    host_origin = StandaloneHostOrigin::LocalContainer;
                    pinned = Some(local);
                }
            }
        }
        let host_from_node = host_origin.is_trusted_record();

        // Create connection based on service type
        let connection: Arc<dyn DataSource> = match service.service_type {
            crate::externalsvc::ServiceType::Mariadb => {
                let config: MariaDbInputConfig = serde_json::from_value(service.parameters.clone())
                    .map_err(|e| {
                        DataError::InvalidConfiguration(format!(
                            "Failed to parse MariaDB configuration: {}",
                            e
                        ))
                    })?;

                let port = config
                    .port
                    .unwrap_or_else(|| "3306".to_string())
                    .parse::<u16>()
                    .map_err(|e| {
                        DataError::InvalidConfiguration(format!("Invalid port number: {}", e))
                    })?;
                let password = config.password.unwrap_or_default();
                let dial_host =
                    vet_dial_target(service_id, &config.host, port, host_from_node).await?;

                let source =
                    MariaDbSource::connect(&dial_host, port, &config.username, &password, database)
                        .await
                        .map_err(|e| {
                            error!(
                                "Failed to connect to MariaDB service {} database {}: {}",
                                service_id, database, e
                            );
                            e
                        })?;

                Arc::new(source)
            }
            crate::externalsvc::ServiceType::Postgres => {
                // Deserialize parameters into typed PostgresInputConfig
                let config: PostgresInputConfig =
                    serde_json::from_value(service.parameters.clone()).map_err(|e| {
                        DataError::InvalidConfiguration(format!(
                            "Failed to parse PostgreSQL configuration: {}",
                            e
                        ))
                    })?;

                // For cluster services, route directly via the primary's
                // underlay address + host-mapped port — NOT via the FQDN
                // VIP. Reasoning:
                //   - The control plane is not on the multi-host overlay
                //     (`temps0`), so it can't reach members by their
                //     overlay IP (`172.20.x.x`).
                //   - The control plane doesn't run a per-node Hickory
                //     resolver (the resolver is per-worker), so
                //     `<svc>.temps.local` doesn't resolve here either.
                //   - The underlay address (worker's `private_address`)
                //     plus the container's host-mapped port IS reachable
                //     from the control plane and goes through the same
                //     pg_hba `md5 0.0.0.0/0` rule we open for the app
                //     user during cluster init.
                //
                // Apps deployed *into* the cluster keep using
                // `<svc>.temps.local` because they run on the overlay and
                // resolve via the local Hickory listener — but that's the
                // app's path, not ours.
                let (host, port, connection_policy) = match self
                    .external_service_manager
                    .get_cluster_primary_address(service_id)
                    .await
                {
                    Ok(Some(crate::services::ClusterPrimaryAddress::Member {
                        host: primary_host,
                        port: primary_port,
                    })) => {
                        debug!(
                            "Using cluster primary {}:{} for service {} explorer",
                            primary_host, primary_port, service_id
                        );
                        postgres_connection_target(
                            Some((primary_host, primary_port)),
                            config.host.clone(),
                            5432,
                            host_origin,
                        )
                    }
                    // A local primary, at the address the daemon reports for
                    // its container: trusted like a standalone service's.
                    Ok(Some(crate::services::ClusterPrimaryAddress::LocalContainer(local))) => {
                        debug!(
                            "Using local cluster primary container {}:{} for service {} explorer",
                            local.address, local.port, service_id
                        );
                        (
                            local.address.to_string(),
                            local.port,
                            PostgresConnectionPolicy::LocalContainer,
                        )
                    }
                    Ok(None) => {
                        // Standalone service — use config host/port as before
                        let port = config
                            .port
                            .unwrap_or_else(|| "5432".to_string())
                            .parse::<u16>()
                            .map_err(|e| {
                                DataError::InvalidConfiguration(format!(
                                    "Invalid port number: {}",
                                    e
                                ))
                            })?;
                        // SSRF guard. The name (not the vetted address) is
                        // passed on: the Postgres TLS ladder needs it for
                        // certificate verification and pins the addresses
                        // it resolves itself (`resolve_host_once`).
                        vet_dial_target(service_id, &config.host, port, host_from_node).await?;
                        postgres_connection_target(None, config.host.clone(), port, host_origin)
                    }
                    Err(e) => {
                        return Err(DataError::ConnectionFailed(format!(
                            "Failed to resolve cluster primary for service {}: {}",
                            service_id, e
                        )));
                    }
                };

                let admin_password = config.password.unwrap_or_default();

                // Ensure a read-only explorer user exists, then connect with it.
                // Falls back to admin user if provisioning fails (e.g. managed DB
                // without CREATE ROLE permission).
                let (connect_user, connect_password) = match Self::ensure_readonly_user(
                    &host,
                    port,
                    &config.username,
                    &admin_password,
                    database,
                    connection_policy,
                )
                .await
                {
                    Ok(explorer_password) => (Self::EXPLORER_USER.to_string(), explorer_password),
                    Err(e) => {
                        warn!(
                            "Could not provision read-only user for service {}: {}. Falling back to admin user.",
                            service_id, e
                        );
                        (config.username.clone(), admin_password)
                    }
                };

                // Connect to the specified database with the explorer (or fallback admin) user
                let pg_source = connection_policy
                    .connect(&host, port, &connect_user, &connect_password, database)
                    .await
                    .map_err(|e| {
                        error!(
                            "Failed to connect to PostgreSQL service {} database {}: {}",
                            service_id, database, e
                        );
                        e
                    })?;

                Arc::new(pg_source)
            }
            // S3 now uses RustFS by default - same connection pattern as Blob/Rustfs
            crate::externalsvc::ServiceType::S3 => {
                let config: RustfsConfig = serde_json::from_value(service.parameters.clone())
                    .map_err(|e| {
                        DataError::InvalidConfiguration(format!(
                            "Failed to parse S3 (RustFS) configuration: {}",
                            e
                        ))
                    })?;

                let port = parse_query_port(service_id, &config.port)?;
                let dial_host =
                    vet_dial_target(service_id, &config.host, port, host_from_node).await?;
                let endpoint = format!("http://{}:{}", dial_host, port);

                let s3_source = S3Source::new(
                    &config.region,
                    Some(&endpoint),
                    &config.access_key,
                    &config.secret_key,
                )
                .await
                .map_err(|e| {
                    error!("Failed to connect to S3 service {}: {}", service_id, e);
                    e
                })?;

                Arc::new(s3_source)
            }
            crate::externalsvc::ServiceType::Mongodb => {
                // Deserialize parameters into typed MongodbInputConfig
                let config: MongodbInputConfig = serde_json::from_value(service.parameters.clone())
                    .map_err(|e| {
                        DataError::InvalidConfiguration(format!(
                            "Failed to parse MongoDB configuration: {}",
                            e
                        ))
                    })?;

                // Build connection string with URL-encoded credentials
                let port = parse_query_port(service_id, config.port.as_deref().unwrap_or("27017"))?;
                let dial_host =
                    vet_dial_target(service_id, &config.host, port, host_from_node).await?;
                let password = config.password.unwrap_or_default();

                // URL-encode username and password to handle special characters
                let encoded_username = urlencoding::encode(&config.username);

                let connection_string = if password.is_empty() {
                    format!("mongodb://{}@{}:{}", encoded_username, dial_host, port)
                } else {
                    let encoded_password = urlencoding::encode(&password);
                    format!(
                        "mongodb://{}:{}@{}:{}",
                        encoded_username, encoded_password, dial_host, port
                    )
                };

                // Create MongoDB source, pinned to the service's configured
                // database.
                //
                // SECURITY: the pin must be passed explicitly. The URI built
                // above deliberately carries no `/dbname` segment, so relying on
                // the driver to infer the scope left `MongoDBSource` unpinned
                // and its database guard inert — every non-system database on
                // the server stayed reachable through path segment 0. This
                // matches what the Postgres and MariaDB backends enforce.
                let mongodb_source =
                    MongoDBSource::new_scoped(&connection_string, Some(config.database.as_str()))
                        .await
                        .map_err(|e| {
                            error!("Failed to connect to MongoDB service {}: {}", service_id, e);
                            e
                        })?;

                Arc::new(mongodb_source)
            }
            crate::externalsvc::ServiceType::Redis => {
                // Deserialize parameters into typed RedisInputConfig
                let config: RedisInputConfig = serde_json::from_value(service.parameters.clone())
                    .map_err(|e| {
                    DataError::InvalidConfiguration(format!(
                        "Failed to parse Redis configuration: {}",
                        e
                    ))
                })?;

                // Build connection string with URL-encoded password
                let port = parse_query_port(service_id, config.port.as_deref().unwrap_or("6379"))?;
                let dial_host =
                    vet_dial_target(service_id, &config.host, port, host_from_node).await?;
                let password = config.password.unwrap_or_default();

                let connection_string = if password.is_empty() {
                    format!("redis://{}:{}", dial_host, port)
                } else {
                    // URL-encode password to handle special characters
                    let encoded_password = urlencoding::encode(&password);
                    format!("redis://:{}@{}:{}", encoded_password, dial_host, port)
                };

                // Create Redis source
                let redis_source = RedisSource::new(&connection_string).await.map_err(|e| {
                    error!("Failed to connect to Redis service {}: {}", service_id, e);
                    e
                })?;

                Arc::new(redis_source)
            }
            // Temps KV uses Redis backend - treat the same as Redis for query purposes
            crate::externalsvc::ServiceType::Kv => {
                let config: RedisInputConfig = serde_json::from_value(service.parameters.clone())
                    .map_err(|e| {
                    DataError::InvalidConfiguration(format!(
                        "Failed to parse KV (Redis) configuration: {}",
                        e
                    ))
                })?;

                let port = parse_query_port(service_id, config.port.as_deref().unwrap_or("6379"))?;
                let dial_host =
                    vet_dial_target(service_id, &config.host, port, host_from_node).await?;
                let password = config.password.unwrap_or_default();

                let connection_string = if password.is_empty() {
                    format!("redis://{}:{}", dial_host, port)
                } else {
                    let encoded_password = urlencoding::encode(&password);
                    format!("redis://:{}@{}:{}", encoded_password, dial_host, port)
                };

                let redis_source = RedisSource::new(&connection_string).await.map_err(|e| {
                    error!("Failed to connect to KV service {}: {}", service_id, e);
                    e
                })?;

                Arc::new(redis_source)
            }
            // Temps Blob uses RustfsService (RustFS) for S3-compatible storage
            crate::externalsvc::ServiceType::Blob => {
                // Blob services are backed by RustFS, so use RustfsConfig
                let config: RustfsConfig = serde_json::from_value(service.parameters.clone())
                    .map_err(|e| {
                        DataError::InvalidConfiguration(format!(
                            "Failed to parse Blob (RustFS) configuration: {}",
                            e
                        ))
                    })?;

                let port = parse_query_port(service_id, &config.port)?;
                let dial_host =
                    vet_dial_target(service_id, &config.host, port, host_from_node).await?;
                let endpoint = format!("http://{}:{}", dial_host, port);

                let s3_source = S3Source::new(
                    &config.region,
                    Some(&endpoint),
                    &config.access_key,
                    &config.secret_key,
                )
                .await
                .map_err(|e| {
                    error!("Failed to connect to Blob service {}: {}", service_id, e);
                    e
                })?;

                Arc::new(s3_source)
            }
            // RustFS standalone: S3-compatible storage with same connection pattern as Blob
            crate::externalsvc::ServiceType::Rustfs => {
                let config: RustfsConfig = serde_json::from_value(service.parameters.clone())
                    .map_err(|e| {
                        DataError::InvalidConfiguration(format!(
                            "Failed to parse RustFS (S3) configuration: {}",
                            e
                        ))
                    })?;

                let port = parse_query_port(service_id, &config.port)?;
                let dial_host =
                    vet_dial_target(service_id, &config.host, port, host_from_node).await?;
                let endpoint = format!("http://{}:{}", dial_host, port);

                let s3_source = S3Source::new(
                    &config.region,
                    Some(&endpoint),
                    &config.access_key,
                    &config.secret_key,
                )
                .await
                .map_err(|e| {
                    error!("Failed to connect to RustFS service {}: {}", service_id, e);
                    e
                })?;

                Arc::new(s3_source)
            }
            // MinIO (deprecated) - uses legacy S3InputConfig
            #[allow(deprecated)]
            crate::externalsvc::ServiceType::Minio => {
                let config: S3InputConfig = serde_json::from_value(service.parameters.clone())
                    .map_err(|e| {
                        DataError::InvalidConfiguration(format!(
                            "Failed to parse MinIO configuration: {}",
                            e
                        ))
                    })?;

                let port = parse_query_port(service_id, config.port.as_deref().unwrap_or("9000"))?;
                let dial_host =
                    vet_dial_target(service_id, &config.host, port, host_from_node).await?;
                let endpoint = format!("http://{}:{}", dial_host, port);

                let access_key = config.access_key.ok_or_else(|| {
                    DataError::InvalidConfiguration("MinIO access_key is required".to_string())
                })?;
                let secret_key = config.secret_key.ok_or_else(|| {
                    DataError::InvalidConfiguration("MinIO secret_key is required".to_string())
                })?;

                let s3_source =
                    S3Source::new(&config.region, Some(&endpoint), &access_key, &secret_key)
                        .await
                        .map_err(|e| {
                            error!("Failed to connect to MinIO service {}: {}", service_id, e);
                            e
                        })?;

                Arc::new(s3_source)
            }
        };

        // Cache the connection (remove old one if force_new)
        let mut connections = self.connections.write().await;
        if force_new {
            connections.remove(&cache_key);
        }
        connections.insert(
            cache_key,
            CachedSource {
                source: connection.clone(),
                pinned,
            },
        );

        Ok(connection)
    }

    /// The address the daemon confirms now for the container of standalone
    /// service `service_id` on this control plane, as a cached source pinned
    /// to one is checked against before reuse.
    async fn current_container_address(
        &self,
        service_id: i32,
    ) -> Result<Option<crate::services::LocalContainerAddress>> {
        let service = self
            .external_service_manager
            .get_service_config(service_id)
            .await
            .map_err(|e| DataError::ConnectionFailed(format!("Service not found: {}", e)))?;
        let placement = self
            .external_service_manager
            .get_service(service_id)
            .await
            .map_err(|e| DataError::ConnectionFailed(format!("Service not found: {}", e)))?;
        self.external_service_manager
            .local_container_address(&placement, &service)
            .await
            .map_err(|e| DataError::ConnectionFailed(e.to_string()))
    }

    /// Get or create a connection to a specific database with automatic retry on connection errors
    async fn get_connection_for_database(
        &self,
        service_id: i32,
        database: &str,
    ) -> Result<Arc<dyn DataSource>> {
        self.get_connection_for_database_internal(service_id, database, false)
            .await
    }

    /// Check if an error is a connection-related error that should trigger a retry
    fn is_connection_error(error: &DataError) -> bool {
        match error {
            DataError::ConnectionFailed(msg) => {
                // Check for common connection error patterns
                msg.contains("connection closed")
                    || msg.contains("connection lost")
                    || msg.contains("connection reset")
                    || msg.contains("broken pipe")
                    || msg.contains("EOF")
                    || msg.contains("timeout")
                    || msg.contains("timed out")
                    || msg.contains("Connection refused")
                    || msg.contains("network unreachable")
            }
            DataError::QueryFailed(msg) => {
                // Database-specific connection errors
                msg.contains("connection closed")
                    || msg.contains("connection lost")
                    || msg.contains("no connection")
                    || msg.contains("server closed the connection")
                    || msg.contains("lost connection")
            }
            _ => false,
        }
    }

    /// Execute an operation with automatic connection retry on failure
    async fn with_connection_retry<F, T, Fut>(
        &self,
        service_id: i32,
        database: &str,
        operation: F,
    ) -> Result<T>
    where
        F: Fn(Arc<dyn DataSource>) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        // First attempt with cached connection
        let conn = self
            .get_connection_for_database(service_id, database)
            .await?;

        match operation(conn).await {
            Ok(result) => Ok(result),
            Err(e) if Self::is_connection_error(&e) => {
                // Connection error detected - log and retry with new connection
                tracing::warn!(
                    "Connection error for service {} database {}: {}. Retrying with new connection...",
                    service_id,
                    database,
                    e
                );

                // Remove stale connection from cache and create new one
                let cache_key = (service_id, database.to_string());
                {
                    let mut connections = self.connections.write().await;
                    connections.remove(&cache_key);
                }

                // Create new connection and retry
                let new_conn = self
                    .get_connection_for_database_internal(service_id, database, true)
                    .await?;

                operation(new_conn).await
            }
            Err(e) => Err(e),
        }
    }

    /// List containers at a specific path in the hierarchy
    /// Empty path (root) lists top-level containers (databases, keyspaces, etc.)
    /// Example: path=[] → lists databases
    /// Example: path=["mydb"] → lists schemas in database "mydb"
    pub async fn list_containers(
        &self,
        service_id: i32,
        path: &ContainerPath,
    ) -> Result<Vec<ContainerInfo>> {
        // Get service to determine type
        let service = self
            .external_service_manager
            .get_service_config(service_id)
            .await
            .map_err(|e| DataError::ConnectionFailed(format!("Service not found: {}", e)))?;

        // Determine which database/identifier to connect to based on service type and path depth
        let database = match service.service_type {
            crate::externalsvc::ServiceType::Mariadb => {
                if path.depth() == 0 {
                    let config: MariaDbInputConfig =
                        serde_json::from_value(service.parameters.clone()).map_err(|e| {
                            DataError::InvalidConfiguration(format!(
                                "Failed to parse MariaDB configuration: {}",
                                e
                            ))
                        })?;
                    config.database.clone()
                } else {
                    path.segments[0].clone()
                }
            }
            crate::externalsvc::ServiceType::Postgres => {
                if path.depth() == 0 {
                    // Root level - use configured database for connection
                    let config: PostgresInputConfig =
                        serde_json::from_value(service.parameters.clone()).map_err(|e| {
                            DataError::InvalidConfiguration(format!(
                                "Failed to parse PostgreSQL configuration: {}",
                                e
                            ))
                        })?;
                    config.database.clone()
                } else {
                    // Use first segment as database name
                    path.segments[0].clone()
                }
            }
            crate::externalsvc::ServiceType::S3 => {
                // For S3, use a dummy database identifier
                // The actual bucket listing happens in S3Source::list_containers
                "_s3_root".to_string()
            }
            crate::externalsvc::ServiceType::Mongodb => {
                // For MongoDB, use a dummy identifier
                // The actual database listing happens in MongoDBSource::list_containers
                "_mongodb_root".to_string()
            }
            crate::externalsvc::ServiceType::Redis => {
                // For Redis, use a dummy identifier
                // The actual database listing happens in RedisSource::list_containers
                "_redis_root".to_string()
            }
            // Temps KV uses Redis backend
            crate::externalsvc::ServiceType::Kv => "_kv_root".to_string(),
            // Temps Blob uses S3-compatible storage
            crate::externalsvc::ServiceType::Blob => "_blob_root".to_string(),
            // RustFS standalone S3-compatible storage
            crate::externalsvc::ServiceType::Rustfs => "_rustfs_root".to_string(),
            // MinIO (deprecated) S3-compatible storage
            #[allow(deprecated)]
            crate::externalsvc::ServiceType::Minio => "_minio_root".to_string(),
        };

        // Use retry mechanism for connection errors
        let path_clone = path.clone();
        self.with_connection_retry(service_id, &database, move |conn| {
            let path_clone = path_clone.clone();
            async move { conn.list_containers(&path_clone).await }
        })
        .await
    }

    /// Get information about a specific container
    pub async fn get_container_info(
        &self,
        service_id: i32,
        path: &ContainerPath,
    ) -> Result<ContainerInfo> {
        if path.depth() == 0 {
            return Err(DataError::InvalidQuery(
                "Cannot get info for root path - use list_containers instead".to_string(),
            ));
        }

        let database = path.segments[0].clone();
        let path_clone = path.clone();
        self.with_connection_retry(service_id, &database, move |conn| {
            let path_clone = path_clone.clone();
            async move { conn.get_container_info(&path_clone).await }
        })
        .await
    }

    /// List entities (tables, collections, objects) at a specific container path
    /// The path should point to a container that can hold entities
    /// Example: path=["mydb", "public"] → lists tables in the public schema
    pub async fn list_entities(
        &self,
        service_id: i32,
        container_path: &ContainerPath,
    ) -> Result<Vec<EntityInfo>> {
        if container_path.depth() == 0 {
            return Err(DataError::InvalidQuery(
                "Cannot list entities at root level - specify a container path".to_string(),
            ));
        }

        let database = container_path.segments[0].clone();
        let path_clone = container_path.clone();
        self.with_connection_retry(service_id, &database, move |conn| {
            let path_clone = path_clone.clone();
            async move { conn.list_entities(&path_clone).await }
        })
        .await
    }

    /// List entities with pagination support
    /// Returns (entities, next_continuation_token)
    pub async fn list_entities_paginated(
        &self,
        service_id: i32,
        container_path: &ContainerPath,
        limit: usize,
        continuation_token: Option<String>,
    ) -> Result<(Vec<EntityInfo>, Option<String>)> {
        if container_path.depth() == 0 {
            return Err(DataError::InvalidQuery(
                "Cannot list entities at root level - specify a container path".to_string(),
            ));
        }

        // Get service type to determine which implementation to use
        let service = self
            .external_service_manager
            .get_service_config(service_id)
            .await
            .map_err(|e| DataError::ConnectionFailed(format!("Service not found: {}", e)))?;

        let database = container_path.segments[0].clone();
        let service_type = service.service_type;
        let path_clone = container_path.clone();

        self.with_connection_retry(service_id, &database, move |conn| {
            let path_clone = path_clone.clone();
            let continuation_token = continuation_token.clone();
            async move {
                // Check if this is S3-compatible (S3, Blob, or RustFS) and use pagination
                #[allow(deprecated)]
                if matches!(
                    service_type,
                    crate::externalsvc::ServiceType::S3
                        | crate::externalsvc::ServiceType::Blob
                        | crate::externalsvc::ServiceType::Rustfs
                        | crate::externalsvc::ServiceType::Minio
                ) {
                    if let Some(s3_source) = conn.downcast_ref::<S3Source>() {
                        return s3_source
                            .list_entities_paginated(&path_clone, limit, continuation_token)
                            .await;
                    }
                }

                // Check if this is Redis and use pagination (Redis can have millions of keys)
                if service_type == crate::externalsvc::ServiceType::Redis
                    || service_type == crate::externalsvc::ServiceType::Kv
                {
                    if let Some(redis_source) = conn.downcast_ref::<RedisSource>() {
                        return redis_source
                            .list_entities_paginated(&path_clone, limit, continuation_token)
                            .await;
                    }
                }

                // For other backends (PostgreSQL, MongoDB), just return all entities with no pagination
                // These typically don't have thousands of entities
                let entities = conn.list_entities(&path_clone).await?;
                Ok((entities, None))
            }
        })
        .await
    }

    /// Get detailed information about an entity
    /// The container_path points to the parent container, entity_name is the entity within it
    pub async fn get_entity_info(
        &self,
        service_id: i32,
        container_path: &ContainerPath,
        entity_name: &str,
    ) -> Result<EntityInfo> {
        if container_path.depth() == 0 {
            return Err(DataError::InvalidQuery(
                "Cannot get entity at root level - specify a container path".to_string(),
            ));
        }

        let database = container_path.segments[0].clone();
        let path_clone = container_path.clone();
        let entity_name = entity_name.to_string();

        // SECURITY / AVAILABILITY: bound this like `query_data`.
        //
        // The deadline originally covered the row path only, which left the
        // more expensive one open: `get_entity_info` falls through to a full
        // `COUNT(*)` on several backends (every view, and any table whose stats
        // were never gathered), and it is in the AI read allowlist. "Check the
        // row count of every table" would otherwise pin a connection per call
        // with nothing to stop it.
        let work = self.with_connection_retry(service_id, &database, move |conn| {
            let path_clone = path_clone.clone();
            let entity_name = entity_name.clone();
            async move { conn.get_entity_info(&path_clone, &entity_name).await }
        });

        match tokio::time::timeout(
            std::time::Duration::from_millis(DEFAULT_QUERY_TIMEOUT_MS),
            work,
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(DataError::QueryTimeout(DEFAULT_QUERY_TIMEOUT_MS)),
        }
    }

    /// Query data from an entity
    pub async fn query_data(
        &self,
        service_id: i32,
        container_path: &ContainerPath,
        entity_name: &str,
        filters: Option<serde_json::Value>,
        options: QueryOptions,
    ) -> Result<QueryResult> {
        if container_path.depth() == 0 {
            return Err(DataError::InvalidQuery(
                "Cannot query entity at root level - specify a container path".to_string(),
            ));
        }

        let database = container_path.segments[0].clone();
        let path_clone = container_path.clone();
        let entity_name = entity_name.to_string();

        // SECURITY / AVAILABILITY: bound every data-browser query in wall-clock
        // time, at the one place all four backends funnel through.
        //
        // Backends set their own server-side ceiling where the engine has one
        // (`statement_timeout`, `maxTimeMS`, `max_execution_time`), which is
        // what actually stops work on the operator's database. This outer
        // deadline is the backstop for the engines that have no such knob and
        // for the case where the server ignores it: without it a single request
        // pins a control-plane task and a connection indefinitely, and the query
        // keeps running after the HTTP client has disconnected. On the 3 vCPU /
        // 4 GB reference box a handful of those exhausts the pool.
        let deadline_ms = effective_timeout_ms(options.timeout_ms);
        let options = QueryOptions {
            timeout_ms: Some(deadline_ms),
            ..options
        };

        let query = self.with_connection_retry(service_id, &database, move |conn| {
            let path_clone = path_clone.clone();
            let entity_name = entity_name.clone();
            let filters = filters.clone();
            let options = options.clone();
            async move {
                // Check if source supports querying
                use temps_providers_core::query::Queryable;

                if let Some(queryable) = conn.downcast_ref::<PostgresSource>() {
                    return queryable
                        .query(&path_clone, &entity_name, filters, options)
                        .await;
                }

                if let Some(queryable) = conn.downcast_ref::<MongoDBSource>() {
                    return queryable
                        .query(&path_clone, &entity_name, filters, options)
                        .await;
                }

                if let Some(queryable) = conn.downcast_ref::<RedisSource>() {
                    return queryable
                        .query(&path_clone, &entity_name, filters, options)
                        .await;
                }

                if let Some(queryable) = conn.downcast_ref::<MariaDbSource>() {
                    return queryable
                        .query(&path_clone, &entity_name, filters, options)
                        .await;
                }

                Err(DataError::OperationNotSupported(
                    "Service does not support querying".to_string(),
                ))
            }
        });

        match tokio::time::timeout(std::time::Duration::from_millis(deadline_ms), query).await {
            Ok(result) => result,
            Err(_) => Err(DataError::QueryTimeout(deadline_ms)),
        }
    }

    /// Get filter schema for a service (if it supports QuerySchemaProvider)
    pub async fn get_filter_schema(&self, service_id: i32) -> Result<serde_json::Value> {
        // Get service config to determine database
        let service = self
            .external_service_manager
            .get_service_config(service_id)
            .await
            .map_err(|e| DataError::ConnectionFailed(format!("Service not found: {}", e)))?;

        let database = match service.service_type {
            crate::externalsvc::ServiceType::Mariadb => {
                let config: MariaDbInputConfig = serde_json::from_value(service.parameters.clone())
                    .map_err(|e| {
                        DataError::InvalidConfiguration(format!(
                            "Failed to parse MariaDB configuration: {}",
                            e
                        ))
                    })?;
                config.database.clone()
            }
            crate::externalsvc::ServiceType::Postgres => {
                let config: PostgresInputConfig =
                    serde_json::from_value(service.parameters.clone()).map_err(|e| {
                        DataError::InvalidConfiguration(format!(
                            "Failed to parse PostgreSQL configuration: {}",
                            e
                        ))
                    })?;
                config.database.clone()
            }
            _ => {
                return Err(DataError::OperationNotSupported(
                    "Service does not support query schemas".to_string(),
                ));
            }
        };
        let conn = self
            .get_connection_for_database(service_id, &database)
            .await?;

        // Check if source supports schema provider
        if let Some(provider) = conn.downcast_ref::<PostgresSource>() {
            use temps_providers_core::query::QuerySchemaProvider;
            Ok(provider.get_filter_schema())
        } else if let Some(provider) = conn.downcast_ref::<MariaDbSource>() {
            use temps_providers_core::query::QuerySchemaProvider;
            Ok(provider.get_filter_schema())
        } else {
            Err(DataError::OperationNotSupported(
                "Service does not support query schemas".to_string(),
            ))
        }
    }

    /// Get sort schema for an entity
    pub async fn get_sort_schema(
        &self,
        service_id: i32,
        container_path: &ContainerPath,
        entity_name: &str,
    ) -> Result<serde_json::Value> {
        if container_path.depth() == 0 {
            return Err(DataError::InvalidQuery(
                "Cannot get sort schema at root level".to_string(),
            ));
        }

        let database = &container_path.segments[0];
        let conn = self
            .get_connection_for_database(service_id, database)
            .await?;

        // Check if source supports schema provider
        if let Some(provider) = conn.downcast_ref::<PostgresSource>() {
            use temps_providers_core::query::QuerySchemaProvider;
            provider.get_sort_schema(container_path, entity_name)
        } else if let Some(provider) = conn.downcast_ref::<MariaDbSource>() {
            use temps_providers_core::query::QuerySchemaProvider;
            provider.get_sort_schema(container_path, entity_name)
        } else {
            Err(DataError::OperationNotSupported(
                "Service does not support query schemas".to_string(),
            ))
        }
    }

    /// Close and remove a cached connection
    pub async fn close_connection(&self, service_id: i32, database: &str) -> Result<()> {
        let cache_key = (service_id, database.to_string());
        let mut connections = self.connections.write().await;
        if let Some(conn) = connections.remove(&cache_key) {
            conn.source.close().await?;
        }
        Ok(())
    }

    /// Close all cached connections
    pub async fn close_all_connections(&self) -> Result<()> {
        let mut connections = self.connections.write().await;
        for (_, conn) in connections.drain() {
            let _ = conn.source.close().await;
        }
        Ok(())
    }

    /// Download an entity as a stream (for sources that support Downloadable trait)
    pub async fn download(
        &self,
        service_id: i32,
        container_path: &ContainerPath,
        entity_name: &str,
    ) -> Result<(
        Box<
            dyn futures::Stream<Item = std::result::Result<bytes::Bytes, std::io::Error>>
                + Send
                + Unpin,
        >,
        Option<String>,
    )> {
        if container_path.depth() == 0 {
            return Err(DataError::InvalidQuery(
                "Cannot download from root level - specify a container path".to_string(),
            ));
        }

        let database = container_path.segments[0].clone();
        let path_clone = container_path.clone();
        let entity_name = entity_name.to_string();
        self.with_connection_retry(service_id, &database, move |conn| {
            let path_clone = path_clone.clone();
            let entity_name = entity_name.clone();
            async move {
                // Check if source implements Downloadable trait
                if let Some(downloadable) = conn.downcast_ref::<S3Source>() {
                    use temps_providers_core::query::Downloadable;
                    downloadable.download(&path_clone, &entity_name).await
                } else {
                    Err(DataError::OperationNotSupported(
                        "This data source does not support downloads".to_string(),
                    ))
                }
            }
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    /// A cached source pinned to a container address is reused only while
    /// the daemon confirms the same address: once the container moved (or
    /// another one received its old address), it is rebuilt rather than
    /// left to reconnect there with the service's credentials.
    #[test]
    fn a_pinned_source_is_reused_only_at_its_confirmed_address() {
        use crate::services::LocalContainerAddress;
        let at = |address: &str| LocalContainerAddress {
            address: address.parse().unwrap(),
            port: 6379,
        };
        assert!(super::pinned_address_unchanged(None, None));
        assert!(super::pinned_address_unchanged(
            Some(at("10.213.0.7")),
            Some(at("10.213.0.7"))
        ));
        assert!(!super::pinned_address_unchanged(
            Some(at("10.213.0.7")),
            Some(at("10.213.0.12"))
        ));
        assert!(!super::pinned_address_unchanged(
            Some(at("10.213.0.7")),
            None
        ));
    }

    use super::*;
    use crate::externalsvc::ServiceType;

    /// Pinned: this value is what a provisioned role holds, and a stable hash
    /// is the point of moving off `DefaultHasher`, whose output may change
    /// with the Rust release.
    #[test]
    fn explorer_password_is_a_stable_hmac_of_host_and_admin_password() {
        assert_eq!(
            derive_explorer_password("db.internal", "admin-password").unwrap(),
            "te_4d59c2734e20f0770a21b65a09151b137a8ac423845a9aa5dfc4c9a82899cd0d"
        );
        assert_ne!(
            derive_explorer_password("db.internal", "other-password").unwrap(),
            derive_explorer_password("db.internal", "admin-password").unwrap(),
            "a new administrator password must change it"
        );
        assert_ne!(
            derive_explorer_password("other.internal", "admin-password").unwrap(),
            derive_explorer_password("db.internal", "admin-password").unwrap(),
            "each host gets its own"
        );
    }

    /// A database provisioned by an earlier release holds the previous
    /// `te_<64-bit hash>` password. The next connection moves the role to the
    /// new one, without the operator doing anything, and retires the old one.
    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn existing_explorer_role_moves_to_the_new_password_on_next_connection() {
        use temps_test_containers::TestContainerExt;
        use testcontainers::{
            core::ContainerPort, core::WaitFor, runners::AsyncRunner, GenericImage, ImageExt,
        };

        const ADMIN_PASSWORD: &str = "explorer-rotation-admin";
        const LEGACY_PASSWORD: &str = "te_1f2e3d4c5b6a7988";

        let started = GenericImage::new("postgres", "17-alpine")
            .with_wait_for(WaitFor::message_on_stderr(
                "database system is ready to accept connections",
            ))
            .with_exposed_port(ContainerPort::Tcp(5432))
            .with_env_var("POSTGRES_PASSWORD", ADMIN_PASSWORD)
            .with_test_labels()
            .start()
            .await;
        let container = match started {
            Ok(container) => container,
            Err(error) => {
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) {
                    eprintln!("Skipping Docker-dependent test: {error}");
                    return;
                }
                panic!("Failed to start PostgreSQL: {error}");
            }
        };
        let port = container.get_host_port_ipv4(5432).await.unwrap();
        let policy = PostgresConnectionPolicy::Standard;

        // The image's temporary init server also logs "ready": wait for the
        // final server, which listens on TCP.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let admin = loop {
            match policy
                .connect("127.0.0.1", port, "postgres", ADMIN_PASSWORD, "postgres")
                .await
            {
                Ok(admin) => break admin,
                Err(error) if std::time::Instant::now() > deadline => {
                    panic!("PostgreSQL never accepted the admin login: {error}")
                }
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(250)).await,
            }
        };
        admin
            .execute_raw(&format!(
                "CREATE ROLE {} LOGIN PASSWORD '{LEGACY_PASSWORD}'",
                QueryService::EXPLORER_USER
            ))
            .await
            .unwrap();
        policy
            .connect(
                "127.0.0.1",
                port,
                QueryService::EXPLORER_USER,
                LEGACY_PASSWORD,
                "postgres",
            )
            .await
            .expect("the role starts on the password of the earlier derivation");

        let password = QueryService::ensure_readonly_user(
            "127.0.0.1",
            port,
            "postgres",
            ADMIN_PASSWORD,
            "postgres",
            policy,
        )
        .await
        .unwrap();

        assert_eq!(
            password,
            derive_explorer_password("127.0.0.1", ADMIN_PASSWORD).unwrap()
        );
        policy
            .connect(
                "127.0.0.1",
                port,
                QueryService::EXPLORER_USER,
                &password,
                "postgres",
            )
            .await
            .expect("the explorer logs in with the new password");
        assert!(
            policy
                .connect(
                    "127.0.0.1",
                    port,
                    QueryService::EXPLORER_USER,
                    LEGACY_PASSWORD,
                    "postgres",
                )
                .await
                .is_err(),
            "the old password must stop working"
        );
    }

    /// Regression: a MariaDB service placed on a worker node is stored with
    /// host `localhost`, so the data explorer dialled the control plane and
    /// could not open it.
    #[test]
    fn worker_placed_mariadb_is_browsed_at_its_node_address() {
        let mut parameters = serde_json::json!({ "host": "localhost", "port": "33061" });
        assert!(use_worker_host(
            &mut parameters,
            &ServiceType::Mariadb,
            "10.100.0.7"
        ));
        assert_eq!(parameters["host"], "10.100.0.7");
        assert_eq!(
            parameters["port"], "33061",
            "the published host port is kept"
        );
    }

    #[test]
    fn worker_host_is_bracketed_for_url_engines_but_not_postgres() {
        let mut redis = serde_json::json!({ "host": "127.0.0.1" });
        use_worker_host(&mut redis, &ServiceType::Redis, "fd00::7");
        assert_eq!(redis["host"], "[fd00::7]");

        let mut postgres = serde_json::json!({ "host": "localhost" });
        use_worker_host(&mut postgres, &ServiceType::Postgres, "fd00::7");
        assert_eq!(postgres["host"], "fd00::7");
    }

    #[test]
    fn explicit_service_host_is_kept_on_a_worker() {
        let mut parameters = serde_json::json!({ "host": "db.internal" });
        assert!(
            !use_worker_host(&mut parameters, &ServiceType::Mariadb, "10.100.0.7"),
            "an operator-set host is not from the node, so it is still vetted"
        );
        assert_eq!(parameters["host"], "db.internal");

        let mut missing = serde_json::json!({ "port": "3306" });
        assert!(use_worker_host(
            &mut missing,
            &ServiceType::Mariadb,
            "10.100.0.7"
        ));
        assert_eq!(missing["host"], "10.100.0.7", "a missing host means local");
    }

    /// Regression: the node's data address is normally private, which the
    /// operator-trust check refuses, so a worker-placed service could not be
    /// browsed even with the host rewritten.
    #[tokio::test]
    async fn a_private_node_address_is_dialled_without_operator_trust() {
        for node_address in ["10.100.0.7", "192.168.1.9", "172.16.3.4"] {
            vet_query_target(1, node_address, 3306)
                .await
                .expect_err("an operator-set private host is refused");
            assert_eq!(
                vet_dial_target(1, node_address, 3306, true).await.unwrap(),
                node_address,
                "{node_address} came from the node record"
            );
            vet_dial_target(1, node_address, 3306, false)
                .await
                .expect_err("the same host typed by an operator is still refused");
        }
        assert_eq!(
            vet_dial_target(1, "fd00::7", 3306, true).await.unwrap(),
            "[fd00::7]"
        );
        assert_eq!(
            vet_dial_target(1, "[fd00::7]", 3306, true).await.unwrap(),
            "[fd00::7]"
        );
    }

    /// A node-derived host is never a name: nothing but an address may be
    /// spliced into a connection string on that path.
    #[tokio::test]
    async fn a_node_host_that_is_not_an_address_is_refused() {
        for host in [
            "db.internal",
            "10.0.0.5@evil",
            "10.0.0.5:3306",
            "",
            "evil/x",
        ] {
            let err = vet_dial_target(42, host, 3306, true)
                .await
                .expect_err("only IP literals are accepted from the node record");
            assert!(
                matches!(err, DataError::InvalidConfiguration(ref m) if m.contains("Service 42")),
                "{host:?}: {err}"
            );
        }
    }

    #[tokio::test]
    async fn vet_query_target_allows_explicit_loopback_for_managed_services() {
        assert_eq!(
            vet_query_target(1, "localhost", 6379).await.unwrap(),
            "localhost"
        );
        assert_eq!(
            vet_query_target(1, "127.0.0.1", 6379).await.unwrap(),
            "127.0.0.1"
        );
        assert_eq!(vet_query_target(1, "::1", 6379).await.unwrap(), "[::1]");
        assert_eq!(
            vet_query_target(1, "::ffff:127.0.0.1", 6379).await.unwrap(),
            "127.0.0.1"
        );
    }

    #[tokio::test]
    async fn vet_query_target_rejects_internal_literals() {
        for host in [
            "10.0.0.5",
            "192.168.1.10",
            "172.16.0.1",
            "169.254.169.254",
            "0.0.0.0",
            "::ffff:10.0.0.5",
            "fd00:ec2::254",
        ] {
            let err = vet_query_target(42, host, 6379)
                .await
                .expect_err("internal address must be refused");
            assert!(
                matches!(err, DataError::InvalidConfiguration(ref m) if m.contains("Service 42")),
                "{host}: {err}"
            );
        }
    }

    #[tokio::test]
    async fn vet_query_target_accepts_public_literals() {
        assert_eq!(
            vet_query_target(1, "8.8.8.8", 6379).await.unwrap(),
            "8.8.8.8"
        );
        assert_eq!(
            vet_query_target(1, "2001:4860:4860::8888", 27017)
                .await
                .unwrap(),
            "[2001:4860:4860::8888]"
        );
    }

    /// Refused before any DNS lookup: these would otherwise be spliced into
    /// a connection string as extra hosts, userinfo or options.
    #[tokio::test]
    async fn vet_query_target_rejects_malformed_and_loopback_names() {
        for host in [
            "",
            "user@10.0.0.1",
            "a.example,10.0.0.1",
            "host/path",
            "host?directConnection=false",
            "-bad.example",
            "redis.localhost",
        ] {
            assert!(
                vet_query_target(1, host, 6379).await.is_err(),
                "'{host}' must be refused"
            );
        }
    }

    #[test]
    fn parse_query_port_rejects_injection() {
        assert_eq!(parse_query_port(1, "6379").unwrap(), 6379);
        assert!(parse_query_port(1, "6379/evil?x=y").is_err());
        assert!(parse_query_port(1, "70000").is_err());
    }

    #[test]
    fn test_postgres_connection_target_selects_policy_from_cluster_primary() {
        let cluster = postgres_connection_target(
            Some(("10.0.0.8".to_string(), 6432)),
            "public.example".to_string(),
            5432,
            StandaloneHostOrigin::Service,
        );
        assert_eq!(cluster.0, "10.0.0.8");
        assert_eq!(cluster.1, 6432);
        assert_eq!(cluster.2, PostgresConnectionPolicy::ManagedPrivate);

        let standalone = postgres_connection_target(
            None,
            "public.example".to_string(),
            5433,
            StandaloneHostOrigin::Service,
        );
        assert_eq!(standalone.0, "public.example");
        assert_eq!(standalone.1, 5433);
        assert_eq!(standalone.2, PostgresConnectionPolicy::Standard);

        // A standalone service on a worker is dialled at the node's private
        // address, so it takes the private-network policy a cluster does.
        let on_worker = postgres_connection_target(
            None,
            "10.100.0.7".to_string(),
            5433,
            StandaloneHostOrigin::Node,
        );
        assert_eq!(on_worker.0, "10.100.0.7");
        assert_eq!(on_worker.2, PostgresConnectionPolicy::ManagedPrivate);

        // A containerized control plane dials the daemon-reported address of
        // the service's own container, which takes its own policy.
        let in_container = postgres_connection_target(
            None,
            "198.20.255.7".to_string(),
            5432,
            StandaloneHostOrigin::LocalContainer,
        );
        assert_eq!(in_container.0, "198.20.255.7");
        assert_eq!(in_container.2, PostgresConnectionPolicy::LocalContainer);

        // A cluster primary is never dialled through the container policy.
        let cluster_in_container = postgres_connection_target(
            Some(("10.0.0.8".to_string(), 6432)),
            "198.20.255.7".to_string(),
            5432,
            StandaloneHostOrigin::LocalContainer,
        );
        assert_eq!(
            cluster_in_container.2,
            PostgresConnectionPolicy::ManagedPrivate
        );
    }

    #[test]
    fn container_address_replaces_host_and_port_in_each_engine_form() {
        let container = crate::services::LocalContainerAddress {
            address: "fd00::7".parse().unwrap(),
            port: 5432,
        };
        let mut postgres = serde_json::json!({"host": "localhost", "port": "6097"});
        assert!(use_container_address(
            &mut postgres,
            &crate::externalsvc::ServiceType::Postgres,
            container
        ));
        assert_eq!(postgres["host"], "fd00::7");
        assert_eq!(postgres["port"], "5432");

        let mut redis = serde_json::json!({"host": "localhost", "port": "7043"});
        assert!(use_container_address(
            &mut redis,
            &crate::externalsvc::ServiceType::Redis,
            crate::services::LocalContainerAddress {
                port: 6379,
                ..container
            }
        ));
        assert_eq!(redis["host"], "[fd00::7]");
        assert_eq!(redis["port"], "6379");

        assert!(!use_container_address(
            &mut serde_json::json!("not an object"),
            &crate::externalsvc::ServiceType::Redis,
            container
        ));
    }

    #[test]
    fn only_the_service_parameters_are_vetted_as_operator_input() {
        assert!(!StandaloneHostOrigin::Service.is_trusted_record());
        assert!(StandaloneHostOrigin::Node.is_trusted_record());
        assert!(StandaloneHostOrigin::LocalContainer.is_trusted_record());
    }

    #[tokio::test]
    async fn test_postgres_connection_policy_managed_private_rejects_public_credentials() {
        for (username, password) in [
            ("cluster_admin", "admin-secret"),
            (QueryService::EXPLORER_USER, "explorer-secret"),
        ] {
            let result = PostgresConnectionPolicy::ManagedPrivate
                .connect("203.0.113.10", 5432, username, password, "postgres")
                .await;
            let error = match result {
                Ok(_) => panic!("managed cluster credentials must reject a public endpoint"),
                Err(error) => error,
            };

            assert!(
                error
                    .to_string()
                    .contains("refusing to send cluster credentials even over verified TLS"),
                "unexpected error for {username}: {error}"
            );
        }
    }
}
