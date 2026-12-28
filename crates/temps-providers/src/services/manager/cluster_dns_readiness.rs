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
//! Recreating is only advised when the container's own data directory and
//! mounts show that a new one would see the same data ([`CarryOver`]). Many
//! containers created on a worker keep their data outside the service's
//! volume: for those, and whenever it could not be checked, there is no
//! `action`, and `reason` says to leave the container and move the data.
//! Start on the control plane never loses data either way: it goes through
//! `recreate_guard`, which refuses such a replacement and starts the existing
//! container unchanged.
//!
//! This is read from `docker inspect`, never by running anything in the
//! container, and it changes nothing: the operator decides when to recreate
//! the container.

use crate::externalsvc::postgres::postgres_volume_names;
use crate::remote_service_client::{
    AgentSupport, ContainerDnsConfig, ContainerResolver, ServiceContainerRuntime,
};
use crate::services::*;
use chrono::{DateTime, Utc};
use sea_orm::EntityTrait;
use serde::{Deserialize, Serialize};
use temps_entities::{external_services, nodes, s3_sources, settings};
use temps_service_protocol::ContainerStorage;
use tracing::warn;
use utoipa::ToSchema;

use super::data_carry_over::{
    carry_over, AdvisedContainer, CarryOver, DataLocation, ExpectedStorage,
};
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
// Given only when the data was checked to survive it. "Leave it and move the
// data" has no value here: clients from before it would not know it (the CLI
// spreads `undefined` for one), while all of them print `reason` when there
// is no action.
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
    Reported {
        dns: ContainerDnsConfig,
        /// `None` when the node's agent does not report it.
        storage: Option<ContainerStorage>,
    },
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
    /// Whether a new container would see this one's data. Only used for a
    /// container that lacks the resolver.
    pub data: CarryOver,
}

impl ClusterDnsFacts {
    /// What the data must be on, for messages. The name is the one Temps
    /// gives the service's volume, not one read from the container.
    fn data_volume_phrase(&self) -> String {
        if self.imported {
            "a named volume or a host directory".to_string()
        } else {
            format!(
                "the service's volume '{}'",
                postgres_volume_names(&self.service_name)[0]
            )
        }
    }

    fn check_data_first(&self, why: &str) -> String {
        AdvisedContainer {
            name: self.container_name.as_deref().unwrap_or("CONTAINER"),
            host: &self.host.phrase(),
            on_worker: matches!(self.host, ServiceHost::Worker { .. }),
        }
        .check_first(why, &self.data_volume_phrase())
    }

    fn leave_and_move(&self, location: DataLocation) -> String {
        AdvisedContainer {
            name: self.container_name.as_deref().unwrap_or("CONTAINER"),
            host: &self.host.phrase(),
            on_worker: matches!(self.host, ServiceHost::Worker { .. }),
        }
        .leave_and_move(location)
    }
}

/// The reason and the action for a worker's container without the resolver.
/// Temps does not recreate it there, so the operator would do it by hand.
fn worker_advice(facts: &ClusterDnsFacts) -> (String, Option<ClusterDnsAction>) {
    let problem = format!(
        "Service {} on {} was created before cluster DNS was enabled there, so its container \
         cannot resolve overlay addresses (*.temps.local) and its backups cannot reach an object \
         store on another node.",
        facts.service_name,
        facts.host.phrase()
    );
    match &facts.data {
        CarryOver::Kept => (
            format!(
                "{problem} Recreating the container fixes it; restarting does not, because Docker \
                 keeps a container's resolver until the container is replaced. Temps cannot \
                 recreate this container for you yet: its data is on the service's volume, so a \
                 new container that mounts the service's existing data volume at the same path, \
                 with the same PGDATA, keeps its data, while deleting the service deletes it"
            ),
            Some(ClusterDnsAction::RecreateContainer),
        ),
        CarryOver::NotKept(location) => (
            format!("{problem} {}", facts.leave_and_move(*location)),
            None,
        ),
        CarryOver::Unchecked(why) => (format!("{problem} {}", facts.check_data_first(why)), None),
    }
}

/// The reason and the action for a control-plane container without the
/// resolver. Start replaces it only through the recreate guard, so Stop and
/// Start never loses data; whether it fixes anything depends on the guard.
fn control_plane_advice(facts: &ClusterDnsFacts) -> (String, Option<ClusterDnsAction>) {
    let problem = format!(
        "Service {} on the control plane was created before it was given the cluster resolver \
         (before cluster DNS was enabled, or before Temps gave PostgreSQL containers on the \
         control plane the resolver), so its container cannot resolve overlay addresses \
         (*.temps.local) and its backups cannot reach an object store on another node.",
        facts.service_name
    );
    match &facts.data {
        CarryOver::Kept => (
            format!(
                "{problem} Stop and Start the service to recreate the container (data is kept): \
                 Start recreates a container that lacks the resolver, with the same data volume. \
                 Restarting the container alone does not, because Docker keeps a container's \
                 resolver until the container is replaced"
            ),
            Some(ClusterDnsAction::StopAndStartService),
        ),
        CarryOver::NotKept(location) => (
            format!(
                "{problem} Stopping and starting the service does not fix it: Start leaves this \
                 container in place, because a new one would not see its data. {}",
                facts.leave_and_move(*location)
            ),
            None,
        ),
        CarryOver::Unchecked(why) => (
            format!(
                "{problem} Stopping and starting the service checks again: Start replaces the \
                 container only when the new one would see the same data, and otherwise starts \
                 this one unchanged. {}",
                facts.check_data_first(why)
            ),
            None,
        ),
    }
}

/// The reason and the action for an imported container on the control plane
/// without the resolver: Start only restarts it, so the operator recreates it.
fn imported_advice(facts: &ClusterDnsFacts) -> (String, Option<ClusterDnsAction>) {
    let container = facts
        .container_name
        .as_deref()
        .map_or_else(String::new, |name| format!(" '{name}'"));
    let problem = format!(
        "Service {} on the control plane was imported from a container{container} that has no \
         cluster resolver, so it cannot resolve overlay addresses (*.temps.local) and its backups \
         cannot reach an object store on another node. Temps does not recreate an imported \
         container, and stopping and starting the service only restarts it, which keeps its \
         resolver.",
        facts.service_name
    );
    match &facts.data {
        CarryOver::Kept => (
            format!(
                "{problem} Recreate the container yourself with the control plane's cluster \
                 resolver as its DNS server and temps.local as its search domain, mounting its \
                 existing data volume at the same path, with the same PGDATA, to keep the data"
            ),
            Some(ClusterDnsAction::RecreateContainer),
        ),
        CarryOver::NotKept(location) => (
            format!("{problem} {}", facts.leave_and_move(*location)),
            None,
        ),
        CarryOver::Unchecked(why) => (format!("{problem} {}", facts.check_data_first(why)), None),
    }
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
            ContainerDnsReading::Reported { dns, .. }
                if dns.resolver() == ContainerResolver::Cluster =>
            {
                (ClusterDnsReadiness::Ready, None, None)
            }
            ContainerDnsReading::Reported { dns, .. }
                if dns.resolver() == ContainerResolver::Custom =>
            {
                (
                    ClusterDnsReadiness::Unknown,
                    Some(custom_resolver_reason(
                        &facts.service_name,
                        &facts.host,
                        &dns.servers,
                    )),
                    None,
                )
            }
            ContainerDnsReading::Reported { .. } => {
                let (reason, action) = match facts.host {
                    ServiceHost::ControlPlane if facts.imported => imported_advice(&facts),
                    ServiceHost::ControlPlane => control_plane_advice(&facts),
                    ServiceHost::Worker { .. } => worker_advice(&facts),
                };
                (
                    ClusterDnsReadiness::CreatedBeforeClusterDns,
                    Some(reason),
                    action,
                )
            }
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
                    "The resolver of service {} on {} could not be read: {why}. {}",
                    facts.service_name,
                    facts.host.phrase(),
                    facts.check_data_first("the container could not be read")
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

/// What the recreate guard's check means for the advice. A refusal wins over
/// what the mounts say. Without one the mounts still decide: the check also
/// passes when it had no replacement to compare. Its error is not repeated,
/// because it can name paths read from the container's environment. Pure.
fn after_guard(located: CarryOver, checked: Result<(), ExternalServiceError>) -> CarryOver {
    match (checked, located) {
        (Ok(()), located) => located,
        (Err(ExternalServiceError::DataSafetyRefusal { .. }), CarryOver::NotKept(location)) => {
            CarryOver::NotKept(location)
        }
        (Err(ExternalServiceError::DataSafetyRefusal { .. }), _) => {
            CarryOver::NotKept(DataLocation::OtherPlace)
        }
        (Err(_), _) => {
            CarryOver::Unchecked("checking what a new container would mount failed".to_string())
        }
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
            Ok(runtime) => ContainerDnsReading::Reported {
                dns: runtime.dns.unwrap_or_default(),
                storage: runtime.storage,
            },
            Err(reason) => ContainerDnsReading::Unreadable(reason),
        }
    }

    /// Whether a new container of `service` would see the data of the one
    /// `reading` describes. Asked only for a container that lacks the
    /// resolver, the only one anybody is told to recreate.
    async fn data_carry_over(
        &self,
        service: &external_services::Model,
        host: &ServiceHost,
        imported: bool,
        reading: &ContainerDnsReading,
    ) -> CarryOver {
        let ContainerDnsReading::Reported { dns, storage } = reading else {
            return CarryOver::Unchecked("the container could not be read".to_string());
        };
        if dns.resolver() != ContainerResolver::DockerEmbedded {
            return CarryOver::Unchecked("it was not checked".to_string());
        }
        let [volume] = postgres_volume_names(&service.name);
        let located = carry_over(
            storage.as_ref(),
            if imported {
                ExpectedStorage::OperatorMounts
            } else {
                ExpectedStorage::ServiceVolume(&volume)
            },
            || match host {
                ServiceHost::ControlPlane => "its mounts were not reported".to_string(),
                ServiceHost::Worker { node_id, name } => {
                    agent_too_old(name, *node_id, "a container's data directory and mounts")
                }
            },
        );
        if imported || *host != ServiceHost::ControlPlane {
            return located;
        }
        // Start on the control plane decides with the recreate guard, which
        // checks more than the mounts: ask it the question Start will ask.
        let check = async {
            let parameters = self.get_service_parameters(service.id).await?;
            self.ensure_recreate_keeps_data(service, &parameters, "giving it the cluster resolver")
                .await
        };
        after_guard(located, check.await)
    }

    /// Whether service `service_id`'s container can resolve overlay names
    /// (`*.temps.local`), and if not, why and what fixes it. Reads the
    /// container's resolver, data directory and mounts with one inspect on
    /// its node (on the control plane also the recreate guard's read-only
    /// check, when the resolver is missing); changes nothing.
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
        let data = self
            .data_carry_over(&service, &host, imported, &reading)
            .await;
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
                data,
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
            data: CarryOver::Kept,
        }
    }

    fn reported(dns: ContainerDnsConfig) -> ContainerDnsReading {
        ContainerDnsReading::Reported { dns, storage: None }
    }

    /// A container without the cluster resolver.
    fn stale() -> ContainerDnsReading {
        reported(ContainerDnsConfig::default())
    }

    fn wired() -> ContainerDnsConfig {
        ContainerDnsConfig {
            servers: vec!["10.237.3.1".to_string()],
            search: vec!["temps.local".to_string()],
        }
    }

    #[test]
    fn a_container_with_the_cluster_resolver_is_ready() {
        let status = assess_cluster_dns(facts(worker(), reported(wired())), at());
        assert!(status.cluster_dns_ready);
        assert_eq!(status.state, ClusterDnsReadiness::Ready);
        assert_eq!(status.reason, None);
        assert_eq!(status.action, None);
        assert_eq!(status.node_id, Some(3));
        assert_eq!(status.node_name, "worker-b");
    }

    #[test]
    fn a_worker_container_without_the_resolver_was_created_before_cluster_dns() {
        let status = assess_cluster_dns(facts(worker(), stale()), at());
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
            reason.contains(
                "mounts the service's existing data volume at the same path, with the same \
                 PGDATA, keeps its data"
            ),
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
        let status = assess_cluster_dns(facts(ServiceHost::ControlPlane, stale()), at());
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
        let mut imported = facts(ServiceHost::ControlPlane, stale());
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
            reason.contains("Recreate the container yourself")
                && reason.contains("existing data volume at the same path"),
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
        let mut off = facts(worker(), stale());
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
        let mut redis = facts(worker(), stale());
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
        let status = assess_cluster_dns(facts(worker(), stale()), at());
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
        let status = assess_cluster_dns(facts(worker(), reported(wired())), at());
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
            let mut facts = facts(ServiceHost::ControlPlane, reported(custom.clone()));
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

        let on_worker = assess_cluster_dns(facts(worker(), reported(custom)), at());
        assert_eq!(on_worker.state, ClusterDnsReadiness::Unknown);
        assert!(overlay_blocker(&on_worker, "http://archive.temps.local:9000").is_none());
    }

    #[test]
    fn the_status_serializes_with_snake_case_states() {
        let status = assess_cluster_dns(facts(worker(), stale()), at());
        let json = serde_json::to_value(&status).expect("serializes");
        assert_eq!(json["state"], "created_before_cluster_dns");
        assert_eq!(json["action"], "recreate_container");
        assert_eq!(json["cluster_dns_ready"], false);
        assert_eq!(json["cluster_dns_enabled"], true);
        assert_eq!(json["node_name"], "worker-b");
        assert_eq!(json["checked_at"], "2026-12-05T10:00:00Z");
    }

    /// A worker's answer for its container, as JSON on the wire.
    fn agent_answer(storage: serde_json::Value) -> ContainerDnsReading {
        let mut answer = serde_json::json!({
            "found": true,
            "status": "running",
            "dns": {"servers": [], "search": []},
        });
        if !storage.is_null() {
            answer["storage"] = storage;
        }
        let runtime: ServiceContainerRuntime =
            serde_json::from_value(answer).expect("the answer parses");
        ContainerDnsReading::Reported {
            dns: runtime.dns.expect("the agent reports the resolver"),
            storage: runtime.storage,
        }
    }

    fn inspected(env: &[&str], mounts: serde_json::Value) -> ContainerDnsReading {
        let info: bollard::models::ContainerInspectResponse =
            serde_json::from_value(serde_json::json!({
                "Config": {"Env": env, "Cmd": ["postgres", "-c", "archive_mode=off"]},
                "HostConfig": {},
                "Mounts": mounts,
            }))
            .expect("an inspect response");
        let runtime =
            serde_json::to_value(ServiceContainerRuntime::from_inspect(&info)).expect("serializes");
        agent_answer(runtime["storage"].clone())
    }

    fn service(name: &str) -> external_services::Model {
        crate::externalsvc::test_utils::create_mock_external_service(
            name.to_string(),
            "postgres",
            "18",
        )
    }

    fn manager() -> std::sync::Arc<ExternalServiceManager> {
        let db = std::sync::Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        std::sync::Arc::new(ExternalServiceManager::new_with_handle(
            db.clone(),
            std::sync::Arc::new(temps_core::EncryptionService::new_from_password(
                "cluster-dns-readiness-test",
            )),
            std::sync::Arc::new(temps_core::DockerHandle::disabled(
                "control-plane",
                "cluster DNS readiness test",
            )),
            true,
            std::sync::Arc::new(temps_dns::DnsRegistry::new(db)),
        ))
    }

    /// The whole decision for a worker's (or an imported) container, from
    /// what was read to what the operator is told.
    async fn advised(
        host: ServiceHost,
        imported: bool,
        reading: ContainerDnsReading,
    ) -> ServiceClusterDnsStatus {
        let data = manager()
            .data_carry_over(&service("orders-db"), &host, imported, &reading)
            .await;
        assess_cluster_dns(
            ClusterDnsFacts {
                imported,
                data,
                ..facts(host, reading)
            },
            at(),
        )
    }

    /// Nothing in the answer sends the operator to a new container.
    fn assert_never_promises(status: &ServiceClusterDnsStatus) -> String {
        let reason = status.reason.clone().expect("a reason is given");
        for promise in [
            "keeps its data",
            "data is kept",
            "to keep the data",
            "Recreating the container fixes it",
            "Recreate the container yourself",
        ] {
            assert!(!reason.contains(promise), "'{promise}' in: {reason}");
        }
        assert_eq!(status.action, None, "{reason}");
        assert!(
            reason.contains("Do not remove or recreate this container"),
            "{reason}"
        );
        for step in [
            "docker exec postgres-orders-db sh -c 'pg_dumpall --no-role-passwords -U \
             \"${POSTGRES_USER:-postgres}\"' > dump.sql",
            "docker exec -i postgres-NEW_NAME sh -c 'psql -U \"${POSTGRES_USER:-postgres}\" -d \
             postgres' < dump.sql",
            "Only then remove the old service",
        ] {
            assert!(reason.contains(step), "'{step}' not in: {reason}");
        }
        reason
    }

    /// Every worker image whose data is outside the service's volume.
    #[tokio::test]
    async fn a_worker_container_with_its_data_elsewhere_is_never_told_to_be_recreated() {
        let service_volume = serde_json::json!({
            "Type": "volume", "Name": "postgres-orders-db_data", "Destination": "/var/lib/postgresql",
        });
        let anonymous = serde_json::json!({
            "Type": "volume",
            "Name": "b6ce574e279c9e98f9caa8c2579e8137d1e89071426e4a900cf26b360a641b2c",
            "Destination": "/var/lib/postgresql/data",
        });
        let named = serde_json::json!({
            "Type": "volume", "Name": "shop-archive", "Destination": "/var/lib/postgresql/data",
        });
        for (case, pgdata, mounts, expected) in [
            (
                "timescaledb-ha, timescaledb-walg",
                "PGDATA=/home/postgres/pgdata/data",
                serde_json::json!([service_volume]),
                "in the container's own filesystem",
            ),
            (
                "PostgreSQL and pgvector 15 to 17, postgres:17-alpine",
                "PGDATA=/var/lib/postgresql/data",
                serde_json::json!([service_volume, anonymous]),
                "on an anonymous volume",
            ),
            (
                "a named volume over the data directory",
                "PGDATA=/var/lib/postgresql/data",
                serde_json::json!([service_volume, named]),
                "on other storage",
            ),
            (
                "no mounts",
                "PGDATA=/var/lib/postgresql/18/docker",
                serde_json::json!([]),
                "in the container's own filesystem",
            ),
        ] {
            let status = advised(
                worker(),
                false,
                inspected(&[pgdata, "POSTGRES_PASSWORD=hunter2"], mounts),
            )
            .await;
            assert_eq!(
                status.state,
                ClusterDnsReadiness::CreatedBeforeClusterDns,
                "{case}"
            );
            let reason = assert_never_promises(&status);
            assert!(reason.contains(expected), "{case}: {reason}");
            assert!(
                reason.contains("removing or recreating the container loses the data"),
                "{case}: {reason}"
            );
            assert!(
                reason.contains("A restart does not lose the data"),
                "{case}: {reason}"
            );
            assert!(
                reason.contains("Dump it now, on node worker-b"),
                "{case}: {reason}"
            );
            // The reason becomes a stored and logged backup error.
            for read in ["hunter2", "/home/postgres", "b6ce574e", "shop-archive"] {
                assert!(!reason.contains(read), "{case}: '{read}' in {reason}");
            }
            let error = overlay_blocker(&status, "http://archive.temps.local:9000")
                .expect("its overlay backups are still refused")
                .to_string();
            assert!(error.contains("Do not remove or recreate"), "{error}");
        }
    }

    #[tokio::test]
    async fn a_worker_container_with_its_data_on_the_service_volume_keeps_the_advice() {
        for pgdata in [
            "PGDATA=/var/lib/postgresql/18/docker",
            "PGDATA=/var/lib/postgresql/17/docker",
        ] {
            let status = advised(
                worker(),
                false,
                inspected(
                    &[pgdata],
                    serde_json::json!([{
                        "Type": "volume",
                        "Name": "postgres-orders-db_data",
                        "Destination": "/var/lib/postgresql",
                    }]),
                ),
            )
            .await;
            assert_eq!(status.action, Some(ClusterDnsAction::RecreateContainer));
            let reason = status.reason.expect("a reason is given");
            assert!(
                reason.contains("Recreating the container fixes it"),
                "{reason}"
            );
            assert!(reason.contains("keeps its data"), "{reason}");
        }
    }

    /// An agent that reports the resolver but not yet the storage.
    #[tokio::test]
    async fn an_older_agent_is_unchecked_and_says_how_to_check() {
        let status = advised(worker(), false, agent_answer(serde_json::Value::Null)).await;
        let reason = assert_never_promises(&status);
        for part in [
            "could not be checked whether its data is on the service's volume \
             'postgres-orders-db_data'",
            "the agent on node worker-b (id 3) does not report a container's data directory and mounts",
            "docker exec postgres-orders-db printenv PGDATA",
            "docker inspect --format '{{range .Mounts}}{{.Type}} {{.Name}} \
             {{.Destination}}{{println}}{{end}}' postgres-orders-db",
        ] {
            assert!(reason.contains(part), "'{part}' not in: {reason}");
        }
        // A new agent whose container sets no PGDATA is just as unknown.
        let status = advised(worker(), false, inspected(&[], serde_json::json!([]))).await;
        assert!(assert_never_promises(&status).contains("sets no PGDATA"));
    }

    #[tokio::test]
    async fn a_container_that_could_not_be_inspected_warns_too() {
        let status = advised(
            worker(),
            false,
            ContainerDnsReading::Unreadable("the agent on node worker-b is too old".to_string()),
        )
        .await;
        assert_eq!(status.state, ClusterDnsReadiness::Unknown);
        let reason = assert_never_promises(&status);
        assert!(
            reason.starts_with(
                "The resolver of service orders-db on node worker-b could not be read: the agent \
                 on node worker-b is too old. Do not remove or recreate this container yet"
            ),
            "{reason}"
        );
    }

    #[tokio::test]
    async fn an_imported_container_is_only_recreated_when_its_data_is_on_a_mount() {
        let imported = |mounts| {
            advised(
                ServiceHost::ControlPlane,
                true,
                inspected(&["PGDATA=/var/lib/postgresql/data"], mounts),
            )
        };
        let kept = imported(serde_json::json!([
            {"Type": "volume", "Name": "shop_db", "Destination": "/var/lib/postgresql/data"},
        ]))
        .await;
        assert_eq!(kept.action, Some(ClusterDnsAction::RecreateContainer));

        let lost = imported(serde_json::json!([])).await;
        let reason = assert_never_promises(&lost);
        assert!(
            reason.contains("in the container's own filesystem"),
            "{reason}"
        );
        assert!(
            !reason.contains("worker node"),
            "it runs on the control plane: {reason}"
        );
    }

    /// Start on the control plane goes through the recreate guard. When the
    /// guard would refuse, Start leaves the container as it is: no data is
    /// lost, but the service is not fixed either.
    #[test]
    fn a_control_plane_container_the_guard_would_refuse_is_not_sent_to_stop_and_start() {
        let refused = || {
            Err(ExternalServiceError::DataSafetyRefusal {
                service_id: 12,
                name: "orders-db".to_string(),
                reason: "its data directory /secret/path is not on any mount".to_string(),
            })
        };
        let failed = || {
            Err(ExternalServiceError::DockerError {
                id: 12,
                reason: "/secret/path".to_string(),
            })
        };
        let layer = CarryOver::NotKept(DataLocation::ContainerLayer);
        assert_eq!(after_guard(CarryOver::Kept, Ok(())), CarryOver::Kept);
        assert_eq!(
            after_guard(layer.clone(), Ok(())),
            layer,
            "a check with nothing to compare does not overrule the mounts"
        );
        assert_eq!(after_guard(layer.clone(), refused()), layer);
        assert_eq!(
            after_guard(CarryOver::Kept, refused()),
            CarryOver::NotKept(DataLocation::OtherPlace)
        );

        for data in [
            after_guard(layer, refused()),
            after_guard(CarryOver::Kept, refused()),
            after_guard(CarryOver::Kept, failed()),
        ] {
            let unchecked = matches!(data, CarryOver::Unchecked(_));
            let status = assess_cluster_dns(
                ClusterDnsFacts {
                    data,
                    ..facts(ServiceHost::ControlPlane, stale())
                },
                at(),
            );
            let reason = assert_never_promises(&status);
            assert!(!reason.contains("/secret/path"), "{reason}");
            let start = if unchecked {
                "Start replaces the container only when the new one would see the same data"
            } else {
                "Start leaves this container in place"
            };
            assert!(reason.contains(start), "{reason}");
        }
    }
}
