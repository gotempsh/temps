// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether a service's container can resolve overlay names (`*.temps.local`).
//!
//! Temps gives a container the cluster resolver in `HostConfig.Dns` when it
//! creates the container, and only then: Docker fixes a container's resolver
//! settings at creation, and a restart keeps them. A service container
//! created before cluster DNS was enabled on its node therefore keeps
//! Docker's embedded DNS and cannot resolve the overlay name its backups use
//! for an object store on another node ([`super::s3_reach`]).
//!
//! On the control plane, Starting a PostgreSQL service recreates a container
//! that lacks the resolver, keeping its data volume (the config-drift check
//! in `temps_providers_postgres`), so the fix there is Stop then Start. That
//! check skips an imported service, whose container is the operator's, and a
//! worker's agent does not run it: those containers need recreating by hand.
//!
//! This is read from `docker inspect`, never by running anything in the
//! container, and it changes nothing: the operator decides when to recreate
//! the container.

use crate::remote_service_client::{
    AgentSupport, ContainerDnsConfig, ContainerResolver, ServiceContainerRuntime,
};
use crate::services::*;
use chrono::{DateTime, Utc};
use sea_orm::EntityTrait;
use serde::{Deserialize, Serialize};
use temps_entities::{external_services, nodes, s3_sources, settings};
use tracing::warn;
use utoipa::ToSchema;

use super::runtime_limits::{agent_too_old, no_local_docker_reason, MemberContainer};
use super::s3_reach::ContainerS3Endpoint;

/// Service types whose backups run inside the service's container (WAL-G),
/// where the overlay address of an object store on another node is used.
/// Other engines upload from the control plane.
const BACKUP_IN_CONTAINER_TYPES: [&str; 1] = ["postgres"];

/// Whether a service's container resolves overlay names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ClusterDnsReadiness {
    /// Cluster DNS is off: no container resolves overlay names, and backups
    /// use each S3 source's configured endpoint.
    Disabled,
    /// This service's backups upload from the control plane, not from its
    /// container, so the container does not need overlay addresses.
    NotNeeded,
    /// The container has the cluster resolver.
    Ready,
    /// The container was created without the cluster resolver: before
    /// cluster DNS was enabled on its node (or while that node's resolver was
    /// not running), or, on the control plane, before Temps gave its
    /// PostgreSQL containers the resolver. Recreating the container gives it
    /// one; `action` says how.
    CreatedBeforeClusterDns,
    /// Whether the container resolves overlay names is not known: its
    /// resolver could not be read, or it uses nameservers Temps did not set.
    /// Backups are not refused; `reason` says why.
    Unknown,
}

/// What the operator can do about a container that cannot resolve overlay
/// names. Nothing is done on their behalf.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ClusterDnsAction {
    /// Recreate the service's container by hand: one on a worker, or an
    /// imported one, which Temps does not replace. A restart is not enough:
    /// Docker keeps a container's resolver settings across restarts. A
    /// container that mounts the service's existing data volume keeps its
    /// data.
    RecreateContainer,
    /// Stop the service, then Start it: on the control plane, Start
    /// recreates a container Temps created that lacks the cluster resolver,
    /// with the same data volume, so the data is kept.
    StopAndStartService,
}

/// Whether service `service_id`'s container can use cluster DNS, and if not,
/// why and what to do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ServiceClusterDnsStatus {
    pub service_id: i32,
    pub service_name: String,
    /// The worker the service runs on; `None` for the control plane.
    pub node_id: Option<i32>,
    /// The node's name, or "the control plane".
    pub node_name: String,
    /// The container that was inspected; `None` when none was.
    pub container_name: Option<String>,
    /// `AppSettings.cluster_dns.enabled`.
    pub cluster_dns_enabled: bool,
    /// Whether the container resolves `*.temps.local`.
    pub cluster_dns_ready: bool,
    pub state: ClusterDnsReadiness,
    /// Why the container cannot use cluster DNS, naming the service and the
    /// node. `None` when it can.
    pub reason: Option<String>,
    /// What fixes it, when something the operator can do does.
    pub action: Option<ClusterDnsAction>,
    #[schema(value_type = String, format = DateTime)]
    pub checked_at: DateTime<Utc>,
}

/// Where a service's container runs, for messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ServiceHost {
    ControlPlane,
    Worker { node_id: i32, name: String },
}

impl ServiceHost {
    fn node_id(&self) -> Option<i32> {
        match self {
            Self::ControlPlane => None,
            Self::Worker { node_id, .. } => Some(*node_id),
        }
    }

    fn label(&self) -> String {
        match self {
            Self::ControlPlane => "the control plane".to_string(),
            Self::Worker { name, .. } => name.clone(),
        }
    }

    /// "node worker-2" or "the control plane".
    fn phrase(&self) -> String {
        match self {
            Self::ControlPlane => "the control plane".to_string(),
            Self::Worker { name, .. } => format!("node {name}"),
        }
    }
}

/// What reading a container's resolver settings found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ContainerDnsReading {
    Reported(ContainerDnsConfig),
    /// No container has this name on its node.
    Missing,
    /// The settings could not be read; the reason.
    Unreadable(String),
}

/// The facts [`assess_cluster_dns`] decides from.
#[derive(Debug, Clone)]
pub(crate) struct ClusterDnsFacts {
    pub service_id: i32,
    pub service_name: String,
    pub is_cluster: bool,
    /// Imported from a container the operator runs: Temps never recreates it.
    pub imported: bool,
    /// Whether this service's backups run in its container (WAL-G).
    pub backs_up_from_container: bool,
    pub host: ServiceHost,
    pub cluster_dns_enabled: bool,
    pub container_name: Option<String>,
    pub reading: ContainerDnsReading,
}

/// The reason given when a container was created before cluster DNS.
pub(crate) fn created_before_reason(service_name: &str, host: &ServiceHost) -> String {
    format!(
        "Service {service_name} on {} was created before cluster DNS was enabled there, so its \
         container cannot resolve overlay addresses (*.temps.local) and its backups cannot reach \
         an object store on another node. Recreating the container fixes it; restarting does \
         not, because Docker keeps a container's resolver until the container is replaced. \
         Temps cannot recreate this container for you yet: a new container that mounts the \
         service's existing data volume keeps its data, while deleting the service deletes it",
        host.phrase()
    )
}

/// The reason given for a control-plane container without the resolver.
pub(crate) fn control_plane_reason(service_name: &str) -> String {
    format!(
        "Service {service_name} on the control plane was created before it was given the \
         cluster resolver (before cluster DNS was enabled, or before Temps gave PostgreSQL \
         containers on the control plane the resolver), so its container cannot resolve overlay \
         addresses (*.temps.local) and its backups cannot reach an object store on another node. \
         Stop and Start the service to recreate the container (data is kept): Start recreates a \
         container that lacks the resolver, with the same data volume. Restarting the container \
         alone does not, because Docker keeps a container's resolver until the container is \
         replaced"
    )
}

/// The reason given for a container whose nameservers Temps did not set:
/// whether they answer overlay names is not known from its settings, so its
/// backups are not refused for it and the connection check decides.
pub(crate) fn custom_resolver_reason(
    service_name: &str,
    host: &ServiceHost,
    servers: &[String],
) -> String {
    format!(
        "Service {service_name} on {} uses DNS server(s) {} without the temps.local search \
         domain, so Temps did not set them and cannot tell from its settings whether they \
         resolve overlay addresses (*.temps.local). Its backups are not refused for this; the \
         backup's connection check reports whether the object store is reachable from the \
         container",
        host.phrase(),
        servers.join(", ")
    )
}

/// The reason given for an imported container on the control plane without
/// the resolver: Start only restarts it, so the operator recreates it.
pub(crate) fn imported_reason(service_name: &str, container: Option<&str>) -> String {
    let container = container.map_or_else(String::new, |name| format!(" '{name}'"));
    format!(
        "Service {service_name} on the control plane was imported from a container{container} \
         that has no cluster resolver, so it cannot resolve overlay addresses (*.temps.local) and \
         its backups cannot reach an object store on another node. Temps does not recreate an \
         imported container, and stopping and starting the service only restarts it, which keeps \
         its resolver. Recreate the container yourself with the control plane's cluster resolver \
         as its DNS server and temps.local as its search domain, mounting its existing data \
         volume to keep the data"
    )
}

/// Decide whether the container can use cluster DNS. Pure.
pub(crate) fn assess_cluster_dns(
    facts: ClusterDnsFacts,
    checked_at: DateTime<Utc>,
) -> ServiceClusterDnsStatus {
    let (state, reason, action) = if !facts.cluster_dns_enabled {
        (
            ClusterDnsReadiness::Disabled,
            Some(
                "Cluster DNS is off, so no container resolves overlay addresses; backups use \
                 each S3 source's configured endpoint"
                    .to_string(),
            ),
            None,
        )
    } else if !facts.backs_up_from_container {
        (
            ClusterDnsReadiness::NotNeeded,
            Some(format!(
                "Backups of service {} upload from the control plane, not from its container, so \
                 the container does not need overlay addresses",
                facts.service_name
            )),
            None,
        )
    } else if facts.is_cluster {
        (
            ClusterDnsReadiness::Unknown,
            Some(format!(
                "Service {} is a cluster; its members run on several nodes, so there is no \
                 single container to check",
                facts.service_name
            )),
            None,
        )
    } else {
        match &facts.reading {
            ContainerDnsReading::Reported(dns) if dns.resolver() == ContainerResolver::Cluster => {
                (ClusterDnsReadiness::Ready, None, None)
            }
            ContainerDnsReading::Reported(dns) if dns.resolver() == ContainerResolver::Custom => (
                ClusterDnsReadiness::Unknown,
                Some(custom_resolver_reason(
                    &facts.service_name,
                    &facts.host,
                    &dns.servers,
                )),
                None,
            ),
            ContainerDnsReading::Reported(_) => match facts.host {
                ServiceHost::ControlPlane if facts.imported => (
                    ClusterDnsReadiness::CreatedBeforeClusterDns,
                    Some(imported_reason(
                        &facts.service_name,
                        facts.container_name.as_deref(),
                    )),
                    Some(ClusterDnsAction::RecreateContainer),
                ),
                ServiceHost::ControlPlane => (
                    ClusterDnsReadiness::CreatedBeforeClusterDns,
                    Some(control_plane_reason(&facts.service_name)),
                    Some(ClusterDnsAction::StopAndStartService),
                ),
                ServiceHost::Worker { .. } => (
                    ClusterDnsReadiness::CreatedBeforeClusterDns,
                    Some(created_before_reason(&facts.service_name, &facts.host)),
                    Some(ClusterDnsAction::RecreateContainer),
                ),
            },
            ContainerDnsReading::Missing => (
                ClusterDnsReadiness::Unknown,
                Some(format!(
                    "Service {} on {} has no container named '{}', so its resolver could not be \
                     read",
                    facts.service_name,
                    facts.host.phrase(),
                    facts.container_name.as_deref().unwrap_or("")
                )),
                None,
            ),
            ContainerDnsReading::Unreadable(why) => (
                ClusterDnsReadiness::Unknown,
                Some(format!(
                    "The resolver of service {} on {} could not be read: {why}",
                    facts.service_name,
                    facts.host.phrase()
                )),
                None,
            ),
        }
    };
    ServiceClusterDnsStatus {
        service_id: facts.service_id,
        service_name: facts.service_name,
        node_id: facts.host.node_id(),
        node_name: facts.host.label(),
        container_name: facts.container_name,
        cluster_dns_enabled: facts.cluster_dns_enabled,
        cluster_dns_ready: state == ClusterDnsReadiness::Ready,
        state,
        reason,
        action,
        checked_at,
    }
}

/// The error a backup that would use overlay endpoint `endpoint` fails with,
/// when `status` says the container cannot resolve it. `None` when it can, or
/// when that is not known (the backup then runs, and its connection check
/// reports what it finds). Pure.
pub(crate) fn overlay_blocker(
    status: &ServiceClusterDnsStatus,
    endpoint: &str,
) -> Option<ExternalServiceError> {
    match status.state {
        ClusterDnsReadiness::CreatedBeforeClusterDns => {
            Some(ExternalServiceError::ClusterDnsUnavailable {
                service_id: status.service_id,
                name: status.service_name.clone(),
                endpoint: endpoint.to_string(),
                reason: status.reason.clone().unwrap_or_default(),
            })
        }
        ClusterDnsReadiness::Disabled
        | ClusterDnsReadiness::NotNeeded
        | ClusterDnsReadiness::Ready
        | ClusterDnsReadiness::Unknown => None,
    }
}

impl ExternalServiceManager {
    /// `AppSettings.cluster_dns.enabled`; off when no settings row exists.
    pub(super) async fn cluster_dns_enabled(&self) -> Result<bool, ExternalServiceError> {
        Ok(settings::Entity::find_by_id(1)
            .one(self.db.as_ref())
            .await?
            .map(|row| {
                temps_config::AppSettings::from_json(row.data)
                    .cluster_dns
                    .enabled
            })
            .unwrap_or(false))
    }

    /// Where `service` runs, with its node's name.
    async fn service_host(
        &self,
        service: &external_services::Model,
    ) -> Result<ServiceHost, ExternalServiceError> {
        let Some(node_id) = service
            .node_id
            .filter(|id| *id != Self::CONTROL_PLANE_NODE_ID)
        else {
            return Ok(ServiceHost::ControlPlane);
        };
        let name = nodes::Entity::find_by_id(node_id)
            .one(self.db.as_ref())
            .await?
            .map(|node| node.name)
            .unwrap_or_else(|| format!("{node_id}"));
        Ok(ServiceHost::Worker { node_id, name })
    }

    /// The resolver settings of `member`'s container, read with
    /// `docker inspect` on its node.
    async fn read_container_dns(&self, member: &MemberContainer) -> ContainerDnsReading {
        let runtime: Result<ServiceContainerRuntime, String> = match member.worker() {
            None => match self.docker.require() {
                Err(error) => Err(no_local_docker_reason(&error)),
                Ok(docker) => match docker
                    .inspect_container(
                        &member.container_name,
                        None::<bollard::query_parameters::InspectContainerOptions>,
                    )
                    .await
                {
                    Ok(info) => Ok(ServiceContainerRuntime::from_inspect(&info)),
                    Err(bollard::errors::Error::DockerResponseServerError {
                        status_code: 404,
                        ..
                    }) => Ok(ServiceContainerRuntime::default()),
                    Err(error) => Err(format!(
                        "failed to inspect container '{}': {error}",
                        member.container_name
                    )),
                },
            },
            Some(node_id) => match self.get_remote_client(node_id).await {
                Err(error) => Err(format!("cannot reach the agent on node {node_id}: {error}")),
                Ok(client) => match client.service_runtime(&member.container_name).await {
                    Ok(AgentSupport::Supported(runtime)) => {
                        if runtime.found && runtime.dns.is_none() {
                            Err(agent_too_old(
                                client.node_name(),
                                node_id,
                                "a container's DNS settings",
                            ))
                        } else {
                            Ok(runtime)
                        }
                    }
                    Ok(AgentSupport::Unsupported) => Err(agent_too_old(
                        client.node_name(),
                        node_id,
                        "container runtime state",
                    )),
                    Err(error) => Err(error.to_string()),
                },
            },
        };
        match runtime {
            Ok(runtime) if !runtime.found => ContainerDnsReading::Missing,
            Ok(runtime) => ContainerDnsReading::Reported(runtime.dns.unwrap_or_default()),
            Err(reason) => ContainerDnsReading::Unreadable(reason),
        }
    }

    /// Whether service `service_id`'s container can resolve overlay names
    /// (`*.temps.local`), and if not, why and what fixes it. Reads the
    /// container's `HostConfig` with one inspect on its node; changes
    /// nothing.
    pub async fn service_cluster_dns_status(
        &self,
        service_id: i32,
    ) -> Result<ServiceClusterDnsStatus, ExternalServiceError> {
        let service = self.get_service(service_id).await?;
        let host = self.service_host(&service).await?;
        let cluster_dns_enabled = self.cluster_dns_enabled().await?;
        let is_cluster = service.topology == "cluster";
        let backs_up_from_container =
            BACKUP_IN_CONTAINER_TYPES.contains(&service.service_type.as_str());
        let inspects = cluster_dns_enabled && backs_up_from_container && !is_cluster;
        // Only a control-plane service can be imported (`crud` reads it the
        // same way); its container is the operator's. Read only when the
        // answer can change the advice.
        let imported = inspects
            && host == ServiceHost::ControlPlane
            && super::crud::imported_container_name(
                &self.get_service_parameters(service_id).await?,
            )
            .is_some();
        let (container_name, reading) = if inspects {
            match self
                .resolve_member_containers(&service)
                .await?
                .into_iter()
                .next()
            {
                Some(member) => {
                    let reading = self.read_container_dns(&member).await;
                    (Some(member.container_name), reading)
                }
                None => (None, ContainerDnsReading::Missing),
            }
        } else {
            (None, ContainerDnsReading::Missing)
        };
        Ok(assess_cluster_dns(
            ClusterDnsFacts {
                service_id,
                service_name: service.name,
                is_cluster,
                imported,
                backs_up_from_container,
                host,
                cluster_dns_enabled,
                container_name,
                reading,
            },
            Utc::now(),
        ))
    }

    /// Refuse a backup of `service` to `source` whose container would be
    /// given an overlay address it cannot resolve, with what to do. Without
    /// this check the backup fails about ten seconds later with a connection
    /// error that does not say why.
    ///
    /// Only a container known to lack the cluster resolver refuses: when the
    /// endpoint is not an overlay address, or the container's resolver
    /// cannot be read, the backup runs as before.
    pub async fn require_cluster_dns_for_backup(
        &self,
        source: &s3_sources::Model,
        service: &external_services::Model,
    ) -> Result<(), ExternalServiceError> {
        let reach = self.container_s3_endpoint(source, service.node_id).await?;
        let ContainerS3Endpoint::Overlay { endpoint } = &reach else {
            return Ok(());
        };
        let status = match self.service_cluster_dns_status(service.id).await {
            Ok(status) => status,
            Err(error) => {
                warn!(
                    service_id = service.id,
                    s3_source_id = source.id,
                    error = %error,
                    "Could not read whether the service's container resolves overlay addresses; \
                     running the backup without that check"
                );
                return Ok(());
            }
        };
        match overlay_blocker(&status, endpoint) {
            Some(error) => {
                warn!(
                    service_id = service.id,
                    s3_source_id = source.id,
                    node = %status.node_name,
                    state = ?status.state,
                    "Refusing a backup that would use an overlay address the service's container \
                     cannot resolve"
                );
                Err(error)
            }
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-05T10:00:00Z")
            .expect("valid timestamp")
            .with_timezone(&Utc)
    }

    fn worker() -> ServiceHost {
        ServiceHost::Worker {
            node_id: 3,
            name: "worker-b".to_string(),
        }
    }

    fn facts(host: ServiceHost, reading: ContainerDnsReading) -> ClusterDnsFacts {
        ClusterDnsFacts {
            service_id: 12,
            service_name: "orders-db".to_string(),
            is_cluster: false,
            imported: false,
            backs_up_from_container: true,
            host,
            cluster_dns_enabled: true,
            container_name: Some("postgres-orders-db".to_string()),
            reading,
        }
    }

    fn wired() -> ContainerDnsConfig {
        ContainerDnsConfig {
            servers: vec!["10.237.3.1".to_string()],
            search: vec!["temps.local".to_string()],
        }
    }

    #[test]
    fn a_container_with_the_cluster_resolver_is_ready() {
        let status = assess_cluster_dns(
            facts(worker(), ContainerDnsReading::Reported(wired())),
            at(),
        );
        assert!(status.cluster_dns_ready);
        assert_eq!(status.state, ClusterDnsReadiness::Ready);
        assert_eq!(status.reason, None);
        assert_eq!(status.action, None);
        assert_eq!(status.node_id, Some(3));
        assert_eq!(status.node_name, "worker-b");
    }

    #[test]
    fn a_worker_container_without_the_resolver_was_created_before_cluster_dns() {
        let status = assess_cluster_dns(
            facts(
                worker(),
                ContainerDnsReading::Reported(ContainerDnsConfig::default()),
            ),
            at(),
        );
        assert!(!status.cluster_dns_ready);
        assert_eq!(status.state, ClusterDnsReadiness::CreatedBeforeClusterDns);
        assert_eq!(status.action, Some(ClusterDnsAction::RecreateContainer));
        let reason = status.reason.expect("a reason is given");
        assert!(
            reason.starts_with(
                "Service orders-db on node worker-b was created before cluster DNS was enabled"
            ),
            "{reason}"
        );
        assert!(
            reason.contains("Recreating the container fixes it"),
            "{reason}"
        );
        assert!(reason.contains("restarting does not"), "{reason}");
        assert!(
            reason.contains("existing data volume keeps its data"),
            "{reason}"
        );
        assert!(
            reason.contains("deleting the service deletes it"),
            "{reason}"
        );
    }

    /// The control plane gives its PostgreSQL containers the resolver, and
    /// Start recreates one created without it: an old container is stale like
    /// a worker's, and Stop then Start is what fixes it.
    #[test]
    fn a_control_plane_container_without_the_resolver_is_fixed_by_stop_and_start() {
        let status = assess_cluster_dns(
            facts(
                ServiceHost::ControlPlane,
                ContainerDnsReading::Reported(ContainerDnsConfig::default()),
            ),
            at(),
        );
        assert!(!status.cluster_dns_ready);
        assert_eq!(status.state, ClusterDnsReadiness::CreatedBeforeClusterDns);
        assert_eq!(status.action, Some(ClusterDnsAction::StopAndStartService));
        assert_eq!(status.node_id, None);
        assert_eq!(status.node_name, "the control plane");
        let reason = status.reason.clone().expect("a reason is given");
        assert!(
            reason.starts_with("Service orders-db on the control plane was created before"),
            "{reason}"
        );
        assert!(
            reason.contains("Stop and Start the service to recreate the container (data is kept)"),
            "{reason}"
        );
        assert!(!reason.contains("cannot recreate"), "{reason}");

        let error = overlay_blocker(&status, "http://archive.temps.local:9000")
            .expect("a stale control-plane container is refused too");
        let message = error.to_string();
        assert!(message.contains("Service 12 ('orders-db')"), "{message}");
        assert!(message.contains("Stop and Start the service"), "{message}");
        let json = serde_json::to_value(&status).expect("serializes");
        assert_eq!(json["state"], "created_before_cluster_dns");
        assert_eq!(json["action"], "stop_and_start_service");
    }

    /// An imported container is the operator's: Start skips the recreate
    /// that fixes a Temps-created one, so Stop and Start would interrupt the
    /// database without fixing DNS. The operator is told to recreate it.
    #[test]
    fn an_imported_control_plane_container_is_recreated_by_the_operator() {
        let mut imported = facts(
            ServiceHost::ControlPlane,
            ContainerDnsReading::Reported(ContainerDnsConfig::default()),
        );
        imported.imported = true;
        imported.container_name = Some("operator-db".to_string());
        let status = assess_cluster_dns(imported, at());
        assert_eq!(status.state, ClusterDnsReadiness::CreatedBeforeClusterDns);
        assert_eq!(status.action, Some(ClusterDnsAction::RecreateContainer));
        let reason = status.reason.clone().expect("a reason is given");
        assert!(
            reason.starts_with(
                "Service orders-db on the control plane was imported from a container \
                 'operator-db'"
            ),
            "{reason}"
        );
        assert!(
            reason.contains("stopping and starting the service only restarts it"),
            "{reason}"
        );
        assert!(
            reason.contains("Recreate the container yourself"),
            "{reason}"
        );
        assert!(
            !reason.contains("Stop and Start the service to"),
            "{reason}"
        );
        assert!(
            overlay_blocker(&status, "http://archive.temps.local:9000").is_some(),
            "its backups are still refused, with this reason"
        );
    }

    #[test]
    fn cluster_dns_off_is_not_a_warning() {
        let mut off = facts(
            worker(),
            ContainerDnsReading::Reported(ContainerDnsConfig::default()),
        );
        off.cluster_dns_enabled = false;
        let status = assess_cluster_dns(off, at());
        assert_eq!(status.state, ClusterDnsReadiness::Disabled);
        assert!(!status.cluster_dns_ready);
        assert_eq!(status.action, None);
        assert!(overlay_blocker(&status, "http://store.temps.local:9000").is_none());
    }

    #[test]
    fn an_unreadable_or_missing_container_is_unknown_and_never_blocks() {
        for reading in [
            ContainerDnsReading::Missing,
            ContainerDnsReading::Unreadable("the agent on node worker-b is too old".to_string()),
        ] {
            let status = assess_cluster_dns(facts(worker(), reading), at());
            assert_eq!(status.state, ClusterDnsReadiness::Unknown);
            assert!(!status.cluster_dns_ready);
            assert!(status.reason.is_some());
            assert!(overlay_blocker(&status, "http://store.temps.local:9000").is_none());
        }
    }

    #[test]
    fn an_engine_that_backs_up_from_the_control_plane_needs_no_overlay_address() {
        let mut redis = facts(
            worker(),
            ContainerDnsReading::Reported(ContainerDnsConfig::default()),
        );
        redis.backs_up_from_container = false;
        let status = assess_cluster_dns(redis, at());
        assert_eq!(status.state, ClusterDnsReadiness::NotNeeded);
        assert_eq!(status.action, None);
        assert!(overlay_blocker(&status, "http://store.temps.local:9000").is_none());
    }

    #[test]
    fn a_cluster_is_not_checked_as_one_container() {
        let mut cluster = facts(worker(), ContainerDnsReading::Missing);
        cluster.is_cluster = true;
        let status = assess_cluster_dns(cluster, at());
        assert_eq!(status.state, ClusterDnsReadiness::Unknown);
        assert!(status
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("is a cluster")));
    }

    #[test]
    fn a_stale_container_blocks_an_overlay_backup_with_the_actionable_message() {
        let status = assess_cluster_dns(
            facts(
                worker(),
                ContainerDnsReading::Reported(ContainerDnsConfig::default()),
            ),
            at(),
        );
        let error = overlay_blocker(&status, "http://archive.temps.local:9000")
            .expect("a stale container is refused");
        let message = error.to_string();
        assert!(message.contains("Service 12 ('orders-db')"), "{message}");
        assert!(
            message.contains("http://archive.temps.local:9000"),
            "{message}"
        );
        assert!(
            message.contains("on node worker-b was created before cluster DNS was enabled"),
            "{message}"
        );
        assert!(
            message.contains("Recreating the container fixes it"),
            "{message}"
        );
        assert!(matches!(
            error,
            ExternalServiceError::ClusterDnsUnavailable { service_id: 12, .. }
        ));
    }

    #[test]
    fn a_ready_container_does_not_block() {
        let status = assess_cluster_dns(
            facts(worker(), ContainerDnsReading::Reported(wired())),
            at(),
        );
        assert!(overlay_blocker(&status, "http://archive.temps.local:9000").is_none());
    }

    /// An operator's container may name the cluster resolver without the
    /// `temps.local` search domain; a backup uses the full overlay name, so
    /// it can still work. Such nameservers are not proof of a missing
    /// resolver: the backup is not refused, and its connection check decides.
    #[test]
    fn nameservers_temps_did_not_set_do_not_block_the_backup() {
        let custom = ContainerDnsConfig {
            servers: vec!["10.237.0.1".to_string()],
            search: Vec::new(),
        };
        for imported in [true, false] {
            let mut facts = facts(
                ServiceHost::ControlPlane,
                ContainerDnsReading::Reported(custom.clone()),
            );
            facts.imported = imported;
            let status = assess_cluster_dns(facts, at());
            assert!(!status.cluster_dns_ready);
            assert_eq!(status.state, ClusterDnsReadiness::Unknown);
            assert_eq!(status.action, None);
            let reason = status.reason.clone().expect("a reason is given");
            assert!(
                reason.starts_with(
                    "Service orders-db on the control plane uses DNS server(s) 10.237.0.1 \
                     without the temps.local search domain"
                ),
                "{reason}"
            );
            assert!(
                reason.contains("Its backups are not refused for this"),
                "{reason}"
            );
            assert!(overlay_blocker(&status, "http://archive.temps.local:9000").is_none());
        }

        let on_worker =
            assess_cluster_dns(facts(worker(), ContainerDnsReading::Reported(custom)), at());
        assert_eq!(on_worker.state, ClusterDnsReadiness::Unknown);
        assert!(overlay_blocker(&on_worker, "http://archive.temps.local:9000").is_none());
    }

    #[test]
    fn the_status_serializes_with_snake_case_states() {
        let status = assess_cluster_dns(
            facts(
                worker(),
                ContainerDnsReading::Reported(ContainerDnsConfig::default()),
            ),
            at(),
        );
        let json = serde_json::to_value(&status).expect("serializes");
        assert_eq!(json["state"], "created_before_cluster_dns");
        assert_eq!(json["action"], "recreate_container");
        assert_eq!(json["cluster_dns_ready"], false);
        assert_eq!(json["cluster_dns_enabled"], true);
        assert_eq!(json["node_name"], "worker-b");
        assert_eq!(json["checked_at"], "2026-12-05T10:00:00Z");
    }
}
