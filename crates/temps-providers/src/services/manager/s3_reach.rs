// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How backups reach a Temps-managed S3 service, from where they run.
//!
//! A backup client such as WAL-G runs inside the database's container. When
//! the S3 source is a Temps-managed object store on a worker, the source's
//! endpoint is one of that worker's addresses at the store's published
//! port. A container cannot connect there: from another host, the mesh
//! lockdown (`temps_mesh`) drops a container's new connection to a node's
//! mesh address, and from the store's own worker, the node has no hairpin
//! from its containers back to its own address. The lockdown is a security
//! boundary and stays. Instead, the container addresses the store by its
//! overlay name (`<service>.temps.local`, ADR-011), which resolves to the
//! store's overlay IP that containers reach directly, wherever they run:
//! the approach HA PostgreSQL cluster members use. Only on the control plane
//! does a container keep the configured endpoint: there it is loopback,
//! which the container's endpoint resolution points at the host.

use crate::externalsvc::exec_util::run_exec;
use crate::externalsvc::tcp_probe::{
    connect_probe_script, endpoint_host_port, probe_env, ConnectProbe, CONNECT_PROBE_TIMEOUT_SECS,
};
use crate::remote_service_client::RemoteExecParams;
use crate::services::*;
use std::collections::HashMap;
use std::time::Duration;
use temps_entities::{external_services, nodes, s3_sources};
use tracing::{info, warn};

/// Service types that can back an S3 source.
const S3_SERVICE_TYPES: [&str; 2] = ["rustfs", "s3"];

/// Where a container on a given host sends its S3 requests for a source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerS3Endpoint {
    /// The source's configured endpoint: it is not backed by a standalone
    /// Temps-managed object store, or that store and the container both run
    /// on the control plane ([`configured_endpoint_reaches_store`]).
    Configured,
    /// The backing store's overlay name, reached container to container.
    Overlay { endpoint: String },
    /// The container needs the backing store's overlay name but it cannot be
    /// used, so the configured endpoint is kept. The container usually
    /// cannot connect to it; `reason` says why and what to do.
    OverlayUnavailable { reason: String },
}

impl ContainerS3Endpoint {
    /// The endpoint a container uses, given the source's `configured` one.
    pub fn endpoint(&self, configured: Option<&str>) -> Option<String> {
        match self {
            Self::Overlay { endpoint } => Some(endpoint.clone()),
            Self::Configured | Self::OverlayUnavailable { .. } => configured.map(str::to_string),
        }
    }

    /// Whether the endpoint was changed from the configured one.
    pub fn is_overlay(&self) -> bool {
        matches!(self, Self::Overlay { .. })
    }
}

/// The overlay endpoint of a store whose overlay name is `fqdn` and whose
/// container listens on `internal_port`, keeping the scheme of the
/// `configured` endpoint (plain HTTP when it has none, as stored sources are
/// read).
pub(crate) fn overlay_s3_endpoint(configured: Option<&str>, fqdn: &str, port: &str) -> String {
    let https = configured
        .map(temps_core::s3_endpoint::endpoint_url)
        .is_some_and(|url| url.starts_with("https://"));
    let scheme = if https { "https" } else { "http" };
    format!("{scheme}://{fqdn}:{port}")
}

/// The host a container on `node` runs on: `None` for the control plane,
/// however it is spelled.
fn host_of(node: Option<i32>) -> Option<i32> {
    node.filter(|id| *id != ExternalServiceManager::CONTROL_PLANE_NODE_ID)
}

/// Whether a container on `client_node` reaches a store on `store_node` at
/// the source's configured endpoint, as it is. Only when both run on the
/// control plane: the endpoint is then loopback, which
/// `S3Credentials::resolve_endpoint_for_container` points at the host. On a
/// worker the endpoint is one of the node's own addresses at the store's
/// published port, which no container can connect to: from another host
/// the mesh lockdown drops it, and from the same worker the node has no
/// hairpin from its containers back to its own address. Pure.
fn configured_endpoint_reaches_store(store_node: Option<i32>, client_node: Option<i32>) -> bool {
    host_of(store_node).is_none() && host_of(client_node).is_none()
}

/// Where a store publishes its listener on its own host: the address
/// [`control_plane_s3_endpoint`] fills in for an S3 source it backs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PublishedListener {
    /// The host port the store's container publishes.
    pub port: String,
    pub host: ListenerHost,
}

/// The addresses that reach a store's published listener.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ListenerHost {
    /// A store on the control plane publishes on loopback only.
    Loopback,
    /// A store on a worker is reached at one of that node's registered
    /// addresses (public, private, mesh).
    Node { addresses: Vec<String> },
}

impl PublishedListener {
    /// Whether `host` (as parsed from an endpoint, IPv6 without brackets)
    /// is one of the addresses this listener is reached at.
    fn reached_at(&self, host: &str) -> bool {
        let host = host.trim_matches(|c| c == '[' || c == ']');
        match &self.host {
            ListenerHost::Loopback => {
                host.eq_ignore_ascii_case("localhost")
                    || host
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback())
            }
            ListenerHost::Node { addresses } => addresses.iter().any(|address| {
                address
                    .trim()
                    .trim_matches(|c| c == '[' || c == ']')
                    .eq_ignore_ascii_case(host)
            }),
        }
    }
}

/// Decide where a container on `client_node` reaches the store `backing`
/// (a standalone managed S3 service on `backing.node_id`), given the store's
/// cross-node `link` and whether cluster DNS is on. Pure.
/// Only an endpoint that names the store's published listener (`listener`:
/// its host *and* port) is replaced: one that points somewhere else, such as
/// a TLS proxy in front of the store, is the operator's choice and is kept,
/// even when that proxy listens on the same port.
pub(crate) fn select_container_s3_endpoint(
    configured: Option<&str>,
    listener: &PublishedListener,
    backing: &external_services::Model,
    client_node: Option<i32>,
    link: &crate::service_dns::ServiceCrossNodeLink,
    cluster_dns_enabled: bool,
) -> ContainerS3Endpoint {
    if configured_endpoint_reaches_store(backing.node_id, client_node)
        || !names_published_listener(configured, listener)
    {
        return ContainerS3Endpoint::Configured;
    }
    match link.rewrite_target(cluster_dns_enabled) {
        Ok(fqdn) => ContainerS3Endpoint::Overlay {
            endpoint: overlay_s3_endpoint(configured, fqdn, &link.internal_port),
        },
        Err(blocker) => {
            let placement = if host_of(backing.node_id) == host_of(client_node) {
                format!(
                    "object store '{}' and the backup both run on {}, whose containers cannot \
                     connect to the node's own address at the store's published port",
                    backing.name,
                    describe_host(client_node)
                )
            } else {
                format!(
                    "object store '{}' runs on {} and the backup runs on {}",
                    backing.name,
                    describe_host(backing.node_id),
                    describe_host(client_node)
                )
            };
            ContainerS3Endpoint::OverlayUnavailable {
                reason: format!(
                    "{placement}, but {} {}",
                    blocker.detail(&backing.name),
                    blocker.remedy()
                ),
            }
        }
    }
}

/// The one managed store among `stores` whose published listener
/// `configured` names, for an S3 source not linked to its store (created by
/// hand with the store's node address, or before sources were linked).
/// `None` when none does, or when several do and the endpoint cannot tell
/// them apart. Pure.
pub(crate) fn store_named_by_endpoint(
    configured: Option<&str>,
    stores: Vec<(external_services::Model, PublishedListener)>,
) -> Option<external_services::Model> {
    let mut named = stores
        .into_iter()
        .filter(|(store, listener)| {
            store.topology != "cluster"
                && S3_SERVICE_TYPES.contains(&store.service_type.as_str())
                && names_published_listener(configured, listener)
        })
        .map(|(store, _)| store);
    let store = named.next()?;
    named.next().is_none().then_some(store)
}

/// Whether `configured` reaches the store at the address and port it
/// publishes on its host.
fn names_published_listener(configured: Option<&str>, listener: &PublishedListener) -> bool {
    configured
        .and_then(endpoint_host_port)
        .is_some_and(|(host, port)| port.to_string() == listener.port && listener.reached_at(&host))
}

/// The addresses `store`'s published listener is reached at, given the node
/// row it runs on (`None` when that row is gone: no address is taken for
/// it). Pure.
fn listener_host_from(
    store: &external_services::Model,
    node: Option<&nodes::Model>,
) -> ListenerHost {
    if host_of(store.node_id).is_none() {
        return ListenerHost::Loopback;
    }
    let addresses = node
        .map(|node| {
            [
                Some(node.address.clone()),
                Some(node.private_address.clone()),
                node.mesh_wg_address.clone(),
            ]
            .into_iter()
            .flatten()
            .filter(|address| !address.trim().is_empty())
            .collect()
        })
        .unwrap_or_default();
    ListenerHost::Node { addresses }
}

fn describe_host(node: Option<i32>) -> String {
    match host_of(node) {
        Some(id) => format!("node {id}"),
        None => "the control plane".to_string(),
    }
}

/// What an S3 source backed by a managed store needs and the request left
/// out: the endpoint the control plane reaches the store at and the store's
/// own keys.
#[derive(Clone)]
pub struct ManagedS3SourceDefaults {
    pub endpoint: String,
    pub access_key_id: String,
    pub secret_key: String,
}

impl std::fmt::Debug for ManagedS3SourceDefaults {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedS3SourceDefaults")
            .field("endpoint", &self.endpoint)
            .field("access_key_id", &"***")
            .field("secret_key", &"***")
            .finish()
    }
}

/// The endpoint the control plane reaches a store's published `host_port`
/// at: loopback for a store on this host, the node's data address for one on
/// a worker.
pub(crate) fn control_plane_s3_endpoint(
    node_address: Option<&str>,
    host_port: &str,
    use_tls: bool,
) -> String {
    let scheme = if use_tls { "https" } else { "http" };
    let host = match node_address {
        Some(address) if address.contains(':') => format!("[{address}]"),
        Some(address) => address.to_string(),
        None => "127.0.0.1".to_string(),
    };
    format!("{scheme}://{host}:{host_port}")
}

/// Where a service's backups upload from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupUploadContainer {
    pub container: String,
    /// `None`: the control plane.
    pub node_id: Option<i32>,
}

impl BackupUploadContainer {
    /// A cluster member's container, on the node its own row places it.
    fn of_member(member: crate::services::ServiceMemberInfo) -> Self {
        Self {
            container: member.container_name,
            node_id: host_of(member.node_id),
        }
    }
}

/// The result of a connection probe run inside a service's container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceContainerProbe {
    pub service_id: i32,
    /// `None`: the control plane.
    pub node_id: Option<i32>,
    pub container: String,
    pub endpoint: String,
    pub probe: ConnectProbe,
    /// One sentence: where it ran and what it found.
    pub summary: String,
}

impl ExternalServiceManager {
    /// Where a container on `client_node` (`None`: the control plane) sends
    /// S3 requests for `source`. See [`ContainerS3Endpoint`]. A source whose
    /// backing service no longer exists keeps its endpoint. A source not
    /// linked to its store is treated as the store's when its endpoint names
    /// that store's published listener ([`store_named_by_endpoint`]): every
    /// backup, scheduled or not, then reaches the store the same way.
    pub async fn container_s3_endpoint(
        &self,
        source: &s3_sources::Model,
        client_node: Option<i32>,
    ) -> Result<ContainerS3Endpoint, ExternalServiceError> {
        let backing = match source.backing_service_id {
            Some(backing_id) => match self.get_service(backing_id).await {
                Ok(backing) => backing,
                Err(ExternalServiceError::ServiceNotFound { .. }) => {
                    return Ok(ContainerS3Endpoint::Configured)
                }
                Err(error) => return Err(error),
            },
            None => match self.store_named_by_source(source).await? {
                Some(backing) => backing,
                None => return Ok(ContainerS3Endpoint::Configured),
            },
        };
        let backing_id = backing.id;
        if backing.topology == "cluster"
            || !S3_SERVICE_TYPES.contains(&backing.service_type.as_str())
            || configured_endpoint_reaches_store(backing.node_id, client_node)
        {
            return Ok(ContainerS3Endpoint::Configured);
        }
        let link = self.get_service_cross_node_link(backing_id).await?;
        let (_container, _internal_port, published_port) =
            self.get_service_effective_address(backing_id).await?;
        let listener = PublishedListener {
            port: published_port,
            host: self.listener_host(&backing).await?,
        };
        let cluster_dns_enabled = self.cluster_dns_enabled().await?;
        let decision = select_container_s3_endpoint(
            source.endpoint.as_deref(),
            &listener,
            &backing,
            client_node,
            &link,
            cluster_dns_enabled,
        );
        match &decision {
            ContainerS3Endpoint::Overlay { endpoint } => info!(
                s3_source_id = source.id,
                backing_service_id = backing_id,
                client_node = ?client_node,
                %endpoint,
                "Containers reach the S3 source's managed store by its overlay name"
            ),
            ContainerS3Endpoint::OverlayUnavailable { reason } => warn!(
                s3_source_id = source.id,
                backing_service_id = backing_id,
                client_node = ?client_node,
                "Keeping the S3 source's configured endpoint, which containers on this node usually cannot reach: {reason}"
            ),
            ContainerS3Endpoint::Configured => {}
        }
        Ok(decision)
    }

    /// The managed store an unlinked `source` names by its endpoint. A store
    /// whose address cannot be read now is skipped, not an error: the source
    /// then keeps its endpoint, as it did before.
    async fn store_named_by_source(
        &self,
        source: &s3_sources::Model,
    ) -> Result<Option<external_services::Model>, ExternalServiceError> {
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        if source
            .endpoint
            .as_deref()
            .and_then(endpoint_host_port)
            .is_none()
        {
            return Ok(None);
        }
        // One query: every store with the node it runs on. The ports come
        // from the rows themselves (`effective_address_of` reads nothing).
        let stores = external_services::Entity::find()
            .filter(external_services::Column::ServiceType.is_in(S3_SERVICE_TYPES))
            .filter(external_services::Column::Topology.ne("cluster"))
            .find_also_related(nodes::Entity)
            .all(self.db.as_ref())
            .await?;
        let mut listeners = Vec::with_capacity(stores.len());
        for (store, node) in stores {
            let host = listener_host_from(&store, node.as_ref());
            let published_port = match self.effective_address_of(store.clone()) {
                Ok((_container, _internal_port, published_port)) => published_port,
                Err(error) => {
                    tracing::debug!(
                        s3_source_id = source.id,
                        store_id = store.id,
                        %error,
                        "Skipping a managed store whose published address cannot be read"
                    );
                    continue;
                }
            };
            listeners.push((
                store,
                PublishedListener {
                    port: published_port,
                    host,
                },
            ));
        }
        let store = store_named_by_endpoint(source.endpoint.as_deref(), listeners);
        if let Some(store) = &store {
            info!(
                s3_source_id = source.id,
                store_id = store.id,
                "The S3 source is not linked to a managed store, but its endpoint is store '{}''s \
                 published listener: treating it as that store's",
                store.name
            );
        }
        Ok(store)
    }

    /// The addresses a store's published listener is reached at: loopback on
    /// the control plane, the node's registered addresses on a worker (none
    /// when the node record is gone, so no endpoint is taken for it).
    async fn listener_host(
        &self,
        store: &external_services::Model,
    ) -> Result<ListenerHost, ExternalServiceError> {
        let Some(node_id) = host_of(store.node_id) else {
            return Ok(ListenerHost::Loopback);
        };
        let node = nodes::Entity::find_by_id(node_id)
            .one(self.db.as_ref())
            .await?;
        Ok(listener_host_from(store, node.as_ref()))
    }

    /// The endpoint and keys of managed object store `service_id`, for an S3
    /// source it backs. The endpoint is where the control plane reaches the
    /// store; containers on other hosts are given its overlay name per job
    /// ([`Self::container_s3_endpoint`]).
    pub async fn managed_s3_source_defaults(
        &self,
        service_id: i32,
        use_tls: bool,
    ) -> Result<ManagedS3SourceDefaults, ExternalServiceError> {
        let service = self.managed_s3_store(service_id).await?;
        let parameters = self.parameters_of(&service)?;
        let key = |name: &str| {
            parameters
                .get(name)
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .ok_or_else(|| ExternalServiceError::ParameterValidationFailed {
                    service_id,
                    reason: format!(
                        "service '{}' has no stored '{name}', so the S3 source needs its keys \
                         given explicitly",
                        service.name
                    ),
                })
        };
        let access_key_id = key("access_key")?;
        let secret_key = key("secret_key")?;
        Ok(ManagedS3SourceDefaults {
            endpoint: self.managed_store_endpoint(&service, use_tls).await?,
            access_key_id,
            secret_key,
        })
    }

    /// Where the control plane reaches managed object store `service_id`,
    /// for an S3 source that brings its own keys: the store's stored keys
    /// are not read, so a store without them can still back the source.
    pub async fn managed_s3_source_endpoint(
        &self,
        service_id: i32,
        use_tls: bool,
    ) -> Result<String, ExternalServiceError> {
        let service = self.managed_s3_store(service_id).await?;
        self.managed_store_endpoint(&service, use_tls).await
    }

    /// Service `service_id`, refused unless it is an object store that can
    /// back an S3 source.
    async fn managed_s3_store(
        &self,
        service_id: i32,
    ) -> Result<external_services::Model, ExternalServiceError> {
        let service = self.get_service(service_id).await?;
        if !S3_SERVICE_TYPES.contains(&service.service_type.as_str()) {
            return Err(ExternalServiceError::ParameterValidationFailed {
                service_id,
                reason: format!(
                    "service '{}' is a '{}' service and cannot back an S3 source",
                    service.name, service.service_type
                ),
            });
        }
        Ok(service)
    }

    async fn managed_store_endpoint(
        &self,
        service: &external_services::Model,
        use_tls: bool,
    ) -> Result<String, ExternalServiceError> {
        let (_container, _internal_port, host_port) =
            self.get_service_effective_address(service.id).await?;
        let node_address = self.worker_data_address(service).await?;
        Ok(control_plane_s3_endpoint(
            node_address.as_deref(),
            &host_port,
            use_tls,
        ))
    }

    /// The container service `service_id`'s backups upload from, and its
    /// node (`None`: the control plane): the service's own container, or,
    /// for a cluster, its current primary member's, which is where the
    /// cluster's WAL-G backup runs.
    pub async fn backup_upload_container(
        &self,
        service_id: i32,
    ) -> Result<BackupUploadContainer, ExternalServiceError> {
        let service = self.get_service(service_id).await?;
        if service.topology == "cluster" {
            let primary = self
                .get_cluster_primary_member(service_id)
                .await?
                .ok_or_else(|| ExternalServiceError::InternalError {
                    reason: format!(
                        "cluster service {service_id} ('{}') has no primary member to back up \
                         from",
                        service.name
                    ),
                })?;
            return Ok(BackupUploadContainer::of_member(primary));
        }
        let (container, _internal_port, _host_port) =
            self.get_service_effective_address(service_id).await?;
        Ok(BackupUploadContainer {
            container,
            node_id: host_of(service.node_id),
        })
    }

    /// Try one TCP connection to `endpoint` from inside the container
    /// service `service_id`'s backups upload from
    /// ([`Self::backup_upload_container`]), on its own node. Bounded by
    /// [`CONNECT_PROBE_TIMEOUT_SECS`].
    pub async fn probe_from_service_container(
        &self,
        service_id: i32,
        endpoint: &str,
    ) -> Result<ServiceContainerProbe, ExternalServiceError> {
        let service = self.get_service(service_id).await?;
        let BackupUploadContainer { container, node_id } =
            self.backup_upload_container(service_id).await?;
        if node_id.is_none() && !self.local_workloads_enabled {
            return Err(ExternalServiceError::ParameterValidationFailed {
                service_id,
                reason: format!(
                    "service '{}' runs on this host, and this Temps runs with local workloads \
                     disabled, so it does not run commands in local containers",
                    service.name
                ),
            });
        }
        // A loopback endpoint names this host, not the container: the backup
        // resolves it to the store's address on the container's network before
        // it runs WAL-G there, so the check must dial the same address.
        let resolved_locally = match node_id {
            None => {
                let docker = self.require_docker()?;
                loopback_probe_credentials(endpoint)
                    .resolve_endpoint_for_container(&docker, &container)
                    .await
            }
            Some(_) => None,
        };
        let endpoint = endpoint_seen_from_container(node_id, endpoint, resolved_locally);
        let (host, port) = endpoint_host_port(&endpoint).ok_or_else(|| {
            ExternalServiceError::ParameterValidationFailed {
                service_id,
                reason: format!("the endpoint '{endpoint}' cannot be parsed"),
            }
        })?;
        let script = connect_probe_script(CONNECT_PROBE_TIMEOUT_SECS);
        let command = vec!["sh".to_string(), "-c".to_string(), script];
        let env = probe_env(&host, port);
        let (exit_code, output) = match node_id {
            Some(node_id) => {
                let environment: HashMap<String, String> = env
                    .iter()
                    .filter_map(|line| line.split_once('='))
                    .map(|(key, value)| (key.to_string(), value.to_string()))
                    .collect();
                let result = self
                    .get_remote_client(node_id)
                    .await?
                    .exec_in_service(RemoteExecParams {
                        container_name: container.clone(),
                        command,
                        environment,
                        user: None,
                        detach: false,
                    })
                    .await?;
                (
                    result.exit_code,
                    format!("{}{}", result.stdout, result.stderr),
                )
            }
            None => {
                let docker = self.require_docker()?;
                let result = run_exec(
                    &docker,
                    &container,
                    command,
                    Some(env),
                    Duration::from_secs(CONNECT_PROBE_TIMEOUT_SECS + 15),
                )
                .await
                .map_err(|error| ExternalServiceError::DockerError {
                    id: service_id,
                    reason: format!(
                        "could not run the connection check in container '{container}': {error}"
                    ),
                })?;
                (result.exit_code, result.output)
            }
        };
        let probe = ConnectProbe::from_exit(exit_code, &output, CONNECT_PROBE_TIMEOUT_SECS);
        let summary = format!(
            "From container '{container}' of service '{}' on {}: {}",
            service.name,
            describe_host(node_id),
            probe.describe(&host, port)
        );
        Ok(ServiceContainerProbe {
            service_id,
            node_id,
            container,
            endpoint,
            probe,
            summary,
        })
    }
}

/// The endpoint a probe from a service's container dials: on this host, what
/// [`crate::S3Credentials::resolve_endpoint_for_container`] made of a loopback
/// endpoint; on a worker, the endpoint as given.
fn endpoint_seen_from_container(
    node_id: Option<i32>,
    endpoint: &str,
    resolved_locally: Option<String>,
) -> String {
    match (node_id, resolved_locally) {
        (None, Some(resolved)) => resolved,
        _ => endpoint.to_string(),
    }
}

/// Just enough of a source to resolve `endpoint` for a container: the
/// resolution reads only the endpoint.
fn loopback_probe_credentials(endpoint: &str) -> crate::S3Credentials {
    crate::S3Credentials {
        access_key_id: String::new(),
        secret_key: String::new(),
        session_token: None,
        region: String::new(),
        endpoint: Some(endpoint.to_string()),
        bucket_name: String::new(),
        bucket_path: String::new(),
        force_path_style: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service_dns::{CrossNodeBlockReason, ServiceCrossNodeLink};

    fn store(node_id: Option<i32>) -> external_services::Model {
        let mut store =
            crate::services::test_support::encrypted_service_model(4, serde_json::json!({}));
        store.name = "archive".to_string();
        store.service_type = "rustfs".to_string();
        store.node_id = node_id;
        store
    }

    fn link(published: bool) -> ServiceCrossNodeLink {
        ServiceCrossNodeLink {
            service_id: 4,
            service_name: "archive".to_string(),
            container_name: "rustfs-archive".to_string(),
            internal_port: "9000".to_string(),
            node_id: Some(2),
            fqdn: Some("archive.temps.local".to_string()),
            dns_record_published: published,
        }
    }

    /// Store `archive` on node 2, published on port 9100 of the node's
    /// addresses.
    fn worker_listener() -> PublishedListener {
        PublishedListener {
            port: "9100".to_string(),
            host: ListenerHost::Node {
                addresses: vec![
                    "203.0.113.20".to_string(),
                    "10.100.0.7".to_string(),
                    "fd00::7".to_string(),
                ],
            },
        }
    }

    fn control_plane_listener(port: &str) -> PublishedListener {
        PublishedListener {
            port: port.to_string(),
            host: ListenerHost::Loopback,
        }
    }

    /// The reported failure: a database on one worker backing up to a
    /// managed store on another, whose configured endpoint is that worker's
    /// mesh address. The container is given the store's overlay name on
    /// its internal port instead.
    #[test]
    fn a_store_on_another_host_is_reached_by_its_overlay_name() {
        let decision = select_container_s3_endpoint(
            Some("http://10.100.0.7:9100"),
            &worker_listener(),
            &store(Some(2)),
            Some(1),
            &link(true),
            true,
        );
        assert_eq!(
            decision,
            ContainerS3Endpoint::Overlay {
                endpoint: "http://archive.temps.local:9000".to_string()
            }
        );
        assert_eq!(
            decision.endpoint(Some("http://10.100.0.7:9100")).as_deref(),
            Some("http://archive.temps.local:9000")
        );
    }

    /// A store on the control plane publishes on loopback only, which no
    /// worker can use; its overlay name works.
    #[test]
    fn a_control_plane_store_is_reached_from_a_worker_by_its_overlay_name() {
        let decision = select_container_s3_endpoint(
            Some("http://127.0.0.1:9101"),
            &control_plane_listener("9101"),
            &store(None),
            Some(1),
            &link(true),
            true,
        );
        assert!(decision.is_overlay(), "{decision:?}");
    }

    /// Reported: scheduled backups of a cluster to a store on a worker were
    /// given the worker's mesh address when the schedule's S3 source was not
    /// linked to the store. A source whose endpoint is the store's published
    /// listener is treated as the store's, whichever node address it uses.
    #[test]
    fn an_unlinked_source_is_matched_to_the_store_its_endpoint_names() {
        for endpoint in [
            "http://10.100.0.7:9100",
            "http://203.0.113.20:9100",
            "http://[fd00::7]:9100",
        ] {
            let named =
                store_named_by_endpoint(Some(endpoint), vec![(store(Some(2)), worker_listener())]);
            assert_eq!(named.map(|s| s.id), Some(4), "{endpoint}");
        }
    }

    /// Another port on the node, another host, a cluster or a store of
    /// another type is not the store's listener: the endpoint is kept.
    #[test]
    fn an_unlinked_source_naming_no_store_listener_keeps_its_endpoint() {
        for endpoint in [
            "http://10.100.0.7:9443",
            "http://198.51.100.9:9100",
            "not an endpoint",
        ] {
            assert!(
                store_named_by_endpoint(Some(endpoint), vec![(store(Some(2)), worker_listener())])
                    .is_none(),
                "{endpoint}"
            );
        }
        assert!(store_named_by_endpoint(None, vec![(store(Some(2)), worker_listener())]).is_none());
        let mut cluster = store(Some(2));
        cluster.topology = "cluster".to_string();
        let mut database = store(Some(2));
        database.service_type = "postgres".to_string();
        assert!(store_named_by_endpoint(
            Some("http://10.100.0.7:9100"),
            vec![(cluster, worker_listener()), (database, worker_listener())],
        )
        .is_none());
    }

    /// Two stores the endpoint could both name: neither is guessed.
    #[test]
    fn an_endpoint_naming_two_stores_is_not_guessed() {
        let mut other = store(Some(2));
        other.id = 5;
        assert!(store_named_by_endpoint(
            Some("http://10.100.0.7:9100"),
            vec![
                (store(Some(2)), worker_listener()),
                (other, worker_listener())
            ],
        )
        .is_none());
    }

    /// Reported: a database on the same worker as its managed store could
    /// not back up. Its source's endpoint is the worker's own address at the
    /// store's published port, which the worker's containers cannot connect
    /// to. It is given the store's overlay name, like a database on another
    /// worker, whichever of the node's addresses the source names.
    #[test]
    fn a_store_on_the_same_worker_is_reached_by_its_overlay_name() {
        for configured in [
            "http://10.100.0.7:9100",
            "http://203.0.113.20:9100",
            "http://[fd00::7]:9100",
        ] {
            let decision = select_container_s3_endpoint(
                Some(configured),
                &worker_listener(),
                &store(Some(2)),
                Some(2),
                &link(true),
                true,
            );
            assert_eq!(
                decision,
                ContainerS3Endpoint::Overlay {
                    endpoint: "http://archive.temps.local:9000".to_string()
                },
                "{configured}"
            );
        }
        // Another worker's database is given the same endpoint, as before.
        assert_eq!(
            select_container_s3_endpoint(
                Some("http://10.100.0.7:9100"),
                &worker_listener(),
                &store(Some(2)),
                Some(3),
                &link(true),
                true,
            ),
            select_container_s3_endpoint(
                Some("http://10.100.0.7:9100"),
                &worker_listener(),
                &store(Some(2)),
                Some(2),
                &link(true),
                true,
            )
        );
    }

    /// On the control plane a store publishes on loopback, which a container
    /// there reaches through its endpoint resolution: the configured endpoint
    /// is kept, however the control plane is spelled.
    #[test]
    fn a_store_and_database_on_the_control_plane_keep_the_configured_endpoint() {
        for client in [None, Some(ExternalServiceManager::CONTROL_PLANE_NODE_ID)] {
            assert_eq!(
                select_container_s3_endpoint(
                    Some("http://127.0.0.1:9101"),
                    &control_plane_listener("9101"),
                    &store(None),
                    client,
                    &link(true),
                    true,
                ),
                ContainerS3Endpoint::Configured
            );
        }
    }

    /// On the same worker without a usable overlay name the configured
    /// endpoint is kept, and the reason says why it will not connect.
    #[test]
    fn a_same_worker_store_without_an_overlay_name_says_why() {
        let decision = select_container_s3_endpoint(
            Some("http://10.100.0.7:9100"),
            &worker_listener(),
            &store(Some(2)),
            Some(2),
            &link(false),
            true,
        );
        let ContainerS3Endpoint::OverlayUnavailable { reason } = &decision else {
            panic!("expected OverlayUnavailable, got {decision:?}");
        };
        assert!(
            reason.contains("both run on node 2")
                && reason.contains("cannot connect to the node's own address"),
            "{reason}"
        );
        assert!(
            reason.contains(&CrossNodeBlockReason::DnsRecordMissing.detail("archive")),
            "{reason}"
        );
    }

    #[test]
    fn without_a_usable_overlay_name_the_configured_endpoint_is_kept_and_why_is_said() {
        let unpublished = select_container_s3_endpoint(
            Some("http://10.100.0.7:9100"),
            &worker_listener(),
            &store(Some(2)),
            Some(1),
            &link(false),
            true,
        );
        let ContainerS3Endpoint::OverlayUnavailable { reason } = &unpublished else {
            panic!("expected OverlayUnavailable, got {unpublished:?}");
        };
        assert!(reason.contains("node 2"), "{reason}");
        assert!(reason.contains("node 1"), "{reason}");
        assert!(
            reason.contains(&CrossNodeBlockReason::DnsRecordMissing.detail("archive")),
            "{reason}"
        );
        assert_eq!(
            unpublished
                .endpoint(Some("http://10.100.0.7:9100"))
                .as_deref(),
            Some("http://10.100.0.7:9100")
        );
        let dns_off = select_container_s3_endpoint(
            Some("http://10.100.0.7:9100"),
            &worker_listener(),
            &store(Some(2)),
            None,
            &link(true),
            false,
        );
        let ContainerS3Endpoint::OverlayUnavailable { reason } = &dns_off else {
            panic!("expected OverlayUnavailable, got {dns_off:?}");
        };
        assert!(reason.contains("the control plane"), "{reason}");
        assert!(reason.contains("Cluster DNS is disabled"), "{reason}");
    }

    #[test]
    fn the_overlay_endpoint_keeps_the_configured_scheme() {
        assert_eq!(
            overlay_s3_endpoint(Some("https://10.0.0.5:9000"), "a.temps.local", "9000"),
            "https://a.temps.local:9000"
        );
        assert_eq!(
            overlay_s3_endpoint(Some("10.0.0.5:9000"), "a.temps.local", "9000"),
            "http://a.temps.local:9000"
        );
        assert_eq!(
            overlay_s3_endpoint(None, "a.temps.local", "9000"),
            "http://a.temps.local:9000"
        );
    }

    #[test]
    fn the_control_plane_reaches_a_store_where_its_port_is_published() {
        assert_eq!(
            control_plane_s3_endpoint(None, "9101", false),
            "http://127.0.0.1:9101"
        );
        assert_eq!(
            control_plane_s3_endpoint(Some("10.100.0.7"), "9100", false),
            "http://10.100.0.7:9100"
        );
        assert_eq!(
            control_plane_s3_endpoint(Some("fd00::3"), "9100", true),
            "https://[fd00::3]:9100"
        );
    }

    /// A cluster's connection test used to be refused ("no single container
    /// to check the connection from"). It runs from the primary member's
    /// container, on the node that member runs on, where the cluster's WAL-G
    /// backup runs.
    #[test]
    fn a_cluster_uploads_from_its_primary_members_container_on_its_node() {
        let member = |node_id| crate::services::ServiceMemberInfo {
            id: 2,
            role: "replica".to_string(),
            node_id,
            container_name: "postgres-orders-ha-2".to_string(),
            hostname: None,
            port: Some(6012),
            status: "running".to_string(),
            ordinal: 2,
            compute_ip: None,
            provisioning_step: None,
            provisioning_error: None,
            monitor_dropped_at: None,
            created_at: chrono::Utc::now(),
            live_state: Some("primary".to_string()),
        };
        assert_eq!(
            BackupUploadContainer::of_member(member(Some(7))),
            BackupUploadContainer {
                container: "postgres-orders-ha-2".to_string(),
                node_id: Some(7),
            }
        );
        assert_eq!(BackupUploadContainer::of_member(member(None)).node_id, None);
        assert_eq!(
            BackupUploadContainer::of_member(member(Some(
                ExternalServiceManager::CONTROL_PLANE_NODE_ID
            )))
            .node_id,
            None
        );
    }

    fn worker_store(parameters: serde_json::Value) -> external_services::Model {
        let mut store = crate::services::test_support::encrypted_service_model(4, parameters);
        store.name = "archive".to_string();
        store.service_type = "rustfs".to_string();
        store.node_id = Some(2);
        store
    }

    fn manager_with(
        store: external_services::Model,
        nodes: Vec<temps_entities::nodes::Model>,
    ) -> ExternalServiceManager {
        // The store is read for its keys, then once for its address.
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![store.clone()], vec![store]])
            .append_query_results([nodes])
            .into_connection();
        crate::services::test_support::control_plane_manager_with_db(std::sync::Arc::new(db))
    }

    /// `backups sources create --backing-service-id` needed the operator to
    /// read the store's keys out of its container. They come from the store,
    /// with the address its port is published on, where the control plane
    /// reaches it.
    #[tokio::test]
    async fn a_worker_store_supplies_its_keys_and_published_address() {
        let manager = manager_with(
            worker_store(serde_json::json!({
                "access_key": "store-access",
                "secret_key": "store-secret",
                "port": "9100",
                "container_name": "rustfs-archive",
            })),
            vec![crate::services::test_support::nodes_test_model(2)],
        );
        let defaults = manager
            .managed_s3_source_defaults(4, false)
            .await
            .expect("a store with keys supplies them");
        assert_eq!(defaults.endpoint, "http://10.0.0.2:9100");
        assert_eq!(defaults.access_key_id, "store-access");
        assert_eq!(defaults.secret_key, "store-secret");
    }

    #[tokio::test]
    async fn a_store_without_stored_keys_says_to_give_them() {
        let manager = manager_with(
            worker_store(serde_json::json!({ "port": "9100" })),
            Vec::new(),
        );
        let error = manager
            .managed_s3_source_defaults(4, false)
            .await
            .expect_err("no keys to supply");
        assert!(
            matches!(
                &error,
                ExternalServiceError::ParameterValidationFailed { service_id: 4, reason }
                    if reason.contains("'access_key'") && reason.contains("'archive'")
            ),
            "{error}"
        );
    }

    /// A source that brings its own keys needs only the store's address, so
    /// a store without stored keys can still back it.
    #[tokio::test]
    async fn a_source_with_its_own_keys_reads_only_the_store_address() {
        let manager = manager_with(
            worker_store(serde_json::json!({ "port": "9100" })),
            vec![crate::services::test_support::nodes_test_model(2)],
        );
        let endpoint = manager
            .managed_s3_source_endpoint(4, false)
            .await
            .expect("the address does not need the store's keys");
        assert_eq!(endpoint, "http://10.0.0.2:9100");
    }

    #[tokio::test]
    async fn only_an_object_store_can_back_a_source() {
        let mut database = worker_store(serde_json::json!({}));
        database.service_type = "postgres".to_string();
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![database]])
            .into_connection();
        let manager =
            crate::services::test_support::control_plane_manager_with_db(std::sync::Arc::new(db));
        let error = manager
            .managed_s3_source_defaults(4, false)
            .await
            .expect_err("a database cannot back an S3 source");
        assert!(error.to_string().contains("'postgres'"), "{error}");
    }

    #[test]
    fn defaults_never_print_their_keys() {
        let defaults = ManagedS3SourceDefaults {
            endpoint: "http://127.0.0.1:9101".to_string(),
            access_key_id: "AKIDVISIBLE".to_string(),
            secret_key: "very-secret".to_string(),
        };
        let printed = format!("{defaults:?}");
        assert!(!printed.contains("AKIDVISIBLE"), "{printed}");
        assert!(!printed.contains("very-secret"), "{printed}");
    }

    /// A store on this host is stored as a loopback address, which inside the
    /// database container is the container itself: the probe dials what the
    /// backup resolves it to, as WAL-G does.
    #[test]
    fn a_local_probe_dials_the_address_the_backup_resolves() {
        assert_eq!(
            endpoint_seen_from_container(
                None,
                "http://127.0.0.1:9101",
                Some("http://rustfs-store:9000".to_string())
            ),
            "http://rustfs-store:9000"
        );
        assert_eq!(
            endpoint_seen_from_container(None, "https://s3.example.com", None),
            "https://s3.example.com"
        );
        assert_eq!(
            endpoint_seen_from_container(
                Some(2),
                "http://store.temps.local:9000",
                Some("ignored".to_string())
            ),
            "http://store.temps.local:9000"
        );
        assert_eq!(
            loopback_probe_credentials("http://127.0.0.1:9101")
                .endpoint
                .as_deref(),
            Some("http://127.0.0.1:9101")
        );
    }

    /// An endpoint that does not name the store's published listener, such
    /// as a TLS proxy in front of it, or AWS S3 itself, is kept: the overlay
    /// name would bypass what the operator put in between.
    #[test]
    fn an_endpoint_pointing_elsewhere_than_the_store_is_kept() {
        for configured in [
            Some("https://archive.example.com"),
            Some("https://10.100.0.7:8443"),
            None,
        ] {
            assert_eq!(
                select_container_s3_endpoint(
                    configured,
                    &worker_listener(),
                    &store(Some(2)),
                    Some(1),
                    &link(true),
                    true
                ),
                ContainerS3Endpoint::Configured,
                "{configured:?}"
            );
        }
    }

    /// A proxy in front of the store that listens on the same port as the
    /// store's published one is still the operator's choice: matching the
    /// port alone would send backups past it, to a listener that may not
    /// speak the proxy's TLS.
    #[test]
    fn a_proxy_on_the_store_port_is_kept() {
        for configured in [
            "https://archive.example.com:9100",
            "http://10.100.0.99:9100",
            "http://localhost:9100",
        ] {
            assert_eq!(
                select_container_s3_endpoint(
                    Some(configured),
                    &worker_listener(),
                    &store(Some(2)),
                    Some(1),
                    &link(true),
                    true
                ),
                ContainerS3Endpoint::Configured,
                "{configured}"
            );
        }
        assert_eq!(
            select_container_s3_endpoint(
                Some("http://10.100.0.7:9101"),
                &control_plane_listener("9101"),
                &store(None),
                Some(1),
                &link(true),
                true
            ),
            ContainerS3Endpoint::Configured,
            "a control-plane store publishes on loopback only"
        );
    }

    /// Every address the store's host is registered under, and every
    /// spelling of loopback for a control-plane store, names its listener.
    #[test]
    fn each_address_of_the_store_host_names_its_listener() {
        for configured in [
            "http://203.0.113.20:9100",
            "10.100.0.7:9100",
            "http://[fd00::7]:9100",
        ] {
            assert!(
                select_container_s3_endpoint(
                    Some(configured),
                    &worker_listener(),
                    &store(Some(2)),
                    Some(1),
                    &link(true),
                    true
                )
                .is_overlay(),
                "{configured}"
            );
        }
        for configured in [
            "http://127.0.0.1:9101",
            "http://LOCALHOST:9101",
            "http://[::1]:9101",
        ] {
            assert!(
                select_container_s3_endpoint(
                    Some(configured),
                    &control_plane_listener("9101"),
                    &store(None),
                    Some(1),
                    &link(true),
                    true
                )
                .is_overlay(),
                "{configured}"
            );
        }
    }
}
