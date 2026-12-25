// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Node management service — CRUD operations for the `nodes` table.

use sea_orm::{
    sea_query::Expr, ActiveModelTrait, ActiveValue::Set, ColumnTrait, Condition, ConnectionTrait,
    DatabaseConnection, EntityTrait, JoinType, PaginatorTrait, QueryFilter, QueryOrder,
    QuerySelect, RelationTrait, TransactionTrait,
};
use std::collections::HashSet;
use std::sync::Arc;
use temps_core::crypto::constant_time_eq;
use thiserror::Error;

use temps_entities::{
    deployment_containers, deployments, environments, external_services, monitoring_alert_rules,
    nodes, projects, sandboxes, service_members,
};

mod lookups;
mod overlay_join;
mod policy_mode;
mod service_access;

pub use lookups::NodeContainerRecord;

/// `deployment_containers.status` for a container Temps confirmed is gone from
/// Docker. Nothing needs to be cleaned up for it any more.
pub const CONTAINER_STATUS_REMOVED: &str = "removed";
/// `deployment_containers.status` for a container taken out of routing whose
/// removal was not confirmed (its node was offline, or the agent did not
/// answer). The container may still exist on its node, so cleanup still has
/// to remove it there.
pub const CONTAINER_STATUS_RETIRED: &str = "retired";
/// `deployment_containers.status` for a container left on a node that was
/// removed from the cluster before Temps could confirm the container was
/// gone. Temps no longer manages that host, so cleanup skips it;
/// `error_message` records which node it was on.
pub const CONTAINER_STATUS_ORPHANED: &str = "orphaned";
/// `deployment_containers.status` for a replica a failover took out of
/// routing while the environment kept serving from replicas on other nodes.
/// Like [`CONTAINER_STATUS_RETIRED`] it may still exist on its node; in
/// addition, the replica count it left short is restored once that node
/// sends heartbeats again, after which the row becomes `retired`.
pub const CONTAINER_STATUS_FAILED_OVER: &str = "failed_over";
/// `deployment_containers.status` for a failed-over replica whose restoring
/// redeploy was queued. It stays pending until its deployment is no longer
/// the one its environment serves (the redeploy replaced it); if that has
/// not happened when the retry interval passes (the redeploy failed), the
/// redeploy is queued again.
pub const CONTAINER_STATUS_FAILED_OVER_RECOVERING: &str = "failed_over_recovering";

/// Why [`NodeService::retire_containers_on_node`] takes containers out of
/// routing. It decides how an unconfirmed container is recorded and what
/// the log says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetireReason {
    /// The operator is draining the node.
    Drain,
    /// Draining the node, and this replica of the environment's serving
    /// deployment has nowhere else to go. Recorded as a failed-over replica even
    /// when its removal was confirmed, so the replica count is restored once the
    /// node is active again, the same way a failover's is.
    DrainShortfall,
    /// The node stayed offline past the failover grace period and the
    /// deployment is not the one its environment serves.
    FailoverHistorical,
    /// The node stayed offline past the failover grace period, and replicas
    /// of the environment's serving deployment remain on other nodes.
    FailoverReplica,
}

impl RetireReason {
    /// Status recorded for a container whose removal was not confirmed.
    fn unconfirmed_status(self) -> &'static str {
        match self {
            Self::Drain | Self::FailoverHistorical => CONTAINER_STATUS_RETIRED,
            Self::FailoverReplica | Self::DrainShortfall => CONTAINER_STATUS_FAILED_OVER,
        }
    }
}

/// Deployment states after which a deployment never runs again, so its
/// containers can no longer become the ones its environment serves.
const FINISHED_DEPLOYMENT_STATES: [&str; 5] =
    ["cancelled", "stopped", "completed", "deployed", "failed"];

/// Finished states of a deployment that was fully live; the one a failed
/// rollout falls back to is chosen among these.
const SUCCESSFUL_DEPLOYMENT_STATES: [&str; 2] = ["completed", "deployed"];

/// What [`NodeService::remove_leftover_containers`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LeftoverRemoval {
    /// Leftover containers removed now, or confirmed already gone.
    pub confirmed_gone: usize,
    /// Containers that may still exist on the node.
    pub unremoved_count: usize,
    /// One line for each of the first [`MAX_DESCRIBED_UNREMOVED`] of them.
    pub unremoved: Vec<String>,
}

impl LeftoverRemoval {
    fn record_unremoved(&mut self, line: String) {
        self.unremoved_count += 1;
        if self.unremoved.len() < MAX_DESCRIBED_UNREMOVED {
            self.unremoved.push(line);
        }
    }

    /// The described containers, followed by a line counting any that were
    /// left out to keep the report bounded.
    pub fn unremoved_report(&self) -> Vec<String> {
        let mut lines = self.unremoved.clone();
        let undescribed = self.unremoved_count.saturating_sub(lines.len());
        if undescribed > 0 {
            lines.push(format!(
                "and {undescribed} more container(s) not listed here"
            ));
        }
        lines
    }
}

/// Leftover containers inspected or removed at once before a node removal.
const LEFTOVER_REMOVAL_CONCURRENCY: usize = 8;

/// Leftover container rows read per query, so node removal uses the same
/// memory however much container history the node has.
const LEFTOVER_PAGE_SIZE: u64 = 100;

/// Unremoved containers described one by one in a node removal's report; the
/// rest are only counted.
pub const MAX_DESCRIBED_UNREMOVED: usize = 50;

/// Why [`remove_owned_container`] left a container in place.
#[derive(Error, Debug)]
pub enum ContainerRemovalError {
    #[error(
        "container {container_id} was left in place: its labels do not show it belongs to \
         project {project_id}"
    )]
    NotOwned {
        container_id: String,
        project_id: i32,
    },

    #[error("could not inspect container {container_id}: {source}")]
    Inspect {
        container_id: String,
        source: temps_deployer::DeployerError,
    },

    #[error("removing container {container_id} failed: {source}")]
    Remove {
        container_id: String,
        source: temps_deployer::DeployerError,
    },

    #[error("removing container {container_id} timed out after {timeout_secs} seconds")]
    Timeout {
        container_id: String,
        timeout_secs: u64,
    },
}

/// How long one container removal on a node may take.
const CONTAINER_REMOVAL_TIMEOUT_SECS: u64 = 30;

/// Remove one recorded container from a node, but only if Docker still says
/// it belongs to `project_id`. `Ok` means Temps confirmed it is gone (removed
/// now, or already absent); an error says why it was left in place.
pub async fn remove_owned_container(
    deployer: &dyn temps_deployer::ContainerDeployer,
    container_id: &str,
    project_id: i32,
) -> Result<(), ContainerRemovalError> {
    if !owned_container_exists(deployer, container_id, project_id).await? {
        return Ok(());
    }
    remove_checked_container(deployer, container_id).await
}

/// [`remove_owned_container`], stopping the container first with `grace`
/// between SIGTERM and SIGKILL so the requests it is serving can finish. Call
/// it once the container is out of routing. A stop that fails or overruns is
/// logged and the removal still runs: removing kills what is left.
pub async fn stop_and_remove_owned_container(
    deployer: &dyn temps_deployer::ContainerDeployer,
    container_id: &str,
    project_id: i32,
    grace: std::time::Duration,
) -> Result<(), ContainerRemovalError> {
    if !owned_container_exists(deployer, container_id, project_id).await? {
        return Ok(());
    }
    let stop_budget = grace.saturating_add(std::time::Duration::from_secs(
        CONTAINER_REMOVAL_TIMEOUT_SECS,
    ));
    match tokio::time::timeout(
        stop_budget,
        deployer.stop_container_with_grace(container_id, grace),
    )
    .await
    {
        Ok(Ok(())) | Ok(Err(temps_deployer::DeployerError::ContainerNotFound(_))) => {}
        Ok(Err(error)) => tracing::warn!(
            container_id,
            project_id,
            %error,
            "Could not stop the container gracefully; removing it anyway"
        ),
        Err(_) => tracing::warn!(
            container_id,
            project_id,
            stop_budget_secs = stop_budget.as_secs(),
            "Stopping the container gracefully overran its budget; removing it anyway"
        ),
    }
    remove_checked_container(deployer, container_id).await
}

/// Whether `container_id` still exists on the node, refusing one whose labels
/// do not show it belongs to `project_id`.
async fn owned_container_exists(
    deployer: &dyn temps_deployer::ContainerDeployer,
    container_id: &str,
    project_id: i32,
) -> Result<bool, ContainerRemovalError> {
    match deployer.get_container_info(container_id).await {
        Ok(info) => {
            let expected_project = project_id.to_string();
            if info.labels.get("sh.temps.managed").map(String::as_str) != Some("true")
                || info.labels.get("sh.temps.project_id") != Some(&expected_project)
            {
                return Err(ContainerRemovalError::NotOwned {
                    container_id: container_id.to_string(),
                    project_id,
                });
            }
            Ok(true)
        }
        Err(temps_deployer::DeployerError::ContainerNotFound(_)) => Ok(false),
        Err(source) => Err(ContainerRemovalError::Inspect {
            container_id: container_id.to_string(),
            source,
        }),
    }
}

/// Remove a container whose ownership was just checked.
async fn remove_checked_container(
    deployer: &dyn temps_deployer::ContainerDeployer,
    container_id: &str,
) -> Result<(), ContainerRemovalError> {
    match tokio::time::timeout(
        std::time::Duration::from_secs(CONTAINER_REMOVAL_TIMEOUT_SECS),
        deployer.remove_container(container_id),
    )
    .await
    {
        Ok(Ok(())) | Ok(Err(temps_deployer::DeployerError::ContainerNotFound(_))) => Ok(()),
        Ok(Err(source)) => Err(ContainerRemovalError::Remove {
            container_id: container_id.to_string(),
            source,
        }),
        Err(_) => Err(ContainerRemovalError::Timeout {
            container_id: container_id.to_string(),
            timeout_secs: CONTAINER_REMOVAL_TIMEOUT_SECS,
        }),
    }
}

/// Why [`remove_retired_container`] left a container in place.
#[derive(Debug, thiserror::Error)]
pub enum RetiredContainerRemovalError {
    #[error(transparent)]
    Container(#[from] ContainerRemovalError),

    #[error("container {container_id} is gone but recording it as removed failed: {source}")]
    Record {
        container_id: String,
        source: sea_orm::DbErr,
    },
}

/// Remove a container a drain or failover took out of routing without
/// confirming it was removed (`retired`, `failed_over`), once Docker's
/// labels confirm it belongs to `project_id`, and record it as removed.
/// The row is only updated while it still has the status it was read with,
/// so a concurrent cleanup's outcome is never overwritten.
pub async fn remove_retired_container(
    db: &DatabaseConnection,
    deployer: &dyn temps_deployer::ContainerDeployer,
    container: &deployment_containers::Model,
    project_id: i32,
) -> Result<(), RetiredContainerRemovalError> {
    remove_owned_container(deployer, &container.container_id, project_id).await?;
    let read_status = match &container.status {
        Some(status) => deployment_containers::Column::Status.eq(status.clone()),
        None => deployment_containers::Column::Status.is_null(),
    };
    deployment_containers::Entity::update_many()
        .col_expr(
            deployment_containers::Column::Status,
            Expr::value(CONTAINER_STATUS_REMOVED),
        )
        .filter(deployment_containers::Column::Id.eq(container.id))
        .filter(read_status)
        .exec(db)
        .await
        .map_err(|source| RetiredContainerRemovalError::Record {
            container_id: container.container_id.clone(),
            source,
        })?;
    Ok(())
}

/// One line per container a node removal could not confirm is gone.
pub fn describe_unremoved_container(
    container: &deployment_containers::Model,
    project_id: i32,
    reason: &str,
) -> String {
    format!(
        "container '{}' ({}) of deployment {} in project {project_id}, status {}: {reason}",
        container.container_name,
        container.container_id,
        container.deployment_id,
        container.status.as_deref().unwrap_or("unknown"),
    )
}

/// The `error_message` recorded on a container orphaned by removing its node,
/// so the placement survives the `node_id` being cleared.
fn orphaned_container_note(node_name: &str, node_id: i32) -> String {
    format!(
        "Left on node '{node_name}' (id {node_id}) when the node was removed from the cluster \
         before Temps confirmed this container was gone. Temps no longer manages that host; if \
         it still exists, remove the container there with `docker rm -f`."
    )
}

/// A worker's effective build limits ([`NodeService::get_build_limits`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeBuildLimits {
    pub limits: temps_deployer::build_protocol::BuildLimits,
    /// True when nothing is stored for the node, so the defaults apply.
    pub is_default: bool,
    /// Revision of the stored limits, for an optimistic-concurrency save
    /// ([`NodeService::set_build_limits`]): the `_version` every save
    /// increments, `"0"` before the first.
    pub revision: String,
}

/// The revision of a node's stored build limits (see [`NodeBuildLimits`]).
pub(crate) fn build_limits_revision(stored: Option<&serde_json::Value>) -> String {
    match stored.and_then(|value| value.get("_version")) {
        Some(serde_json::Value::Number(version)) => version.to_string(),
        Some(serde_json::Value::String(version)) => version.clone(),
        _ => "0".to_string(),
    }
}

#[derive(Error, Debug)]
pub enum NodeError {
    /// Cleaning up a node's leftover containers stopped partway; the counts
    /// say what had already happened on the host so it can be audited.
    #[error(
        "Cleaning up leftover containers on node '{node_name}' (id {node_id}) stopped after \
         {confirmed_gone} were removed or confirmed gone and {unremoved_count} could not be: \
         {reason}"
    )]
    LeftoverCleanupInterrupted {
        node_id: i32,
        node_name: String,
        confirmed_gone: usize,
        unremoved_count: usize,
        reason: String,
    },

    #[error("Node '{name}' not found")]
    NotFound { name: String },

    #[error("Node with id {node_id} not found")]
    NotFoundById { node_id: i32 },

    #[error(
        "Node {node_id} is the control plane, which has no per-node build limits: build limits \
         (concurrency, queue wait, build timeout) apply to worker nodes that run remote builds. \
         The control plane builds with its own Docker daemon; use a worker node id instead"
    )]
    ControlPlaneHasNoBuildLimits { node_id: i32 },

    #[error("Node {node_id} has invalid stored build limits: {reason}")]
    InvalidStoredBuildLimits { node_id: i32, reason: String },

    #[error(transparent)]
    StaleRevision(#[from] temps_core::revision::StaleRevision),

    #[error(
        "Node '{node_name}' (id {node_id}) no longer asks for these labels; reload it to see \
         what it asks for now"
    )]
    LabelRequestChanged { node_id: i32, node_name: String },

    #[error("Node '{name}' already exists")]
    AlreadyExists { name: String },

    #[error(
        "Node '{node_name}' (id {node_id}) still hosts {count} sandbox(es); destroy them before removing the node"
    )]
    HasLiveSandboxes {
        node_id: i32,
        node_name: String,
        count: u64,
    },

    /// `external_services.node_id` and `service_members.node_id` are `ON
    /// DELETE SET NULL`, and NULL means "the control plane": removing the
    /// node would silently re-home these databases onto the control plane,
    /// where none of their containers or data exist (ADR-055 defect 10).
    #[error(
        "Node '{node_name}' (id {node_id}) still hosts {} managed service(s): {}. Removing it \
         would silently re-home them onto the control plane, where their containers and data \
         do not exist. Delete them, or move them to another node, before removing the node",
        services.len(),
        describe_services(services)
    )]
    HostsManagedServices {
        node_id: i32,
        node_name: String,
        /// Services on the node, or with a cluster member on it.
        services: Vec<NodeServiceReference>,
    },

    /// A removal of a node as gone ([`ServingContainers::RecordLost`]) found
    /// it heartbeating again under its row lock.
    #[error(
        "Node '{node_name}' (id {node_id}) is sending heartbeats again, so it was not removed as \
         a gone host. Remove it again: a reachable node is removed the normal way, once it runs \
         nothing"
    )]
    ReachableAgain { node_id: i32, node_name: String },

    #[error(
        "Node '{node_name}' (id {node_id}) still has {count} container(s) of current or \
         in-progress deployments, or of the deployment a rollout in progress would fall back \
         to; drain it with POST /internal/nodes/{node_id}/drain and wait for its redeploys \
         to finish before removing it"
    )]
    StillServing {
        node_id: i32,
        node_name: String,
        count: usize,
    },

    #[error(
        "Node '{node_name}' (id {node_id}) holds {count} Docker Compose stack(s) (environment \
         ids: {environment_ids}): each is either at home on it, with its volumes there, or \
         moving away and still running there until its next deployment. Move each stack off \
         the node from its environment's Node scheduling settings and redeploy it before \
         removing the node"
    )]
    HostsComposeStacks {
        node_id: i32,
        node_name: String,
        count: usize,
        environment_ids: String,
    },

    #[error("Invalid node configuration: {message}")]
    Validation { message: String },

    /// F-node-9: a registration named an existing node but brought another
    /// identity (token, address or WireGuard key) without proof that it is
    /// that node. A node is never taken over by its name, whatever its status.
    #[error(
        "Node '{name}' (id {node_id}, {status}) already exists, and this machine did not prove it \
         is that node: it sent no agent token of that node, or one that does not match. A node \
         is never taken over by its name. Join this machine as a new node under another name{}, \
         or, if node '{name}' is gone for good, remove it first \
         (DELETE /internal/nodes/{node_id}?force=true) and join again",
        suggested_name
            .as_deref()
            .map(|name| format!(" (for example '{name}')"))
            .unwrap_or_default()
    )]
    IdentityConflict {
        name: String,
        node_id: i32,
        status: String,
        /// A name no node holds yet, for joining this machine as a new node.
        suggested_name: Option<String>,
    },

    #[error("Identity '{claimed}' is already held by node '{owner}'; a node cannot register under another node's name or address")]
    IdentityClaimed { claimed: String, owner: String },

    /// ADR 060: a worker presented the WireGuard key node `node_name` holds,
    /// under that name, without proof that it is that node.
    #[error(
        "This worker's WireGuard key belongs to node '{node_name}' (id {node_id}); joining it \
         again updates that node only with proof of its current agent credential, {}",
        rejoin_proof_state(*.proof_given)
    )]
    RejoinNotProven {
        node_id: i32,
        node_name: String,
        /// Whether a credential was sent (and did not match).
        proof_given: bool,
    },

    #[error(
        "No node can run this image: it was built for [{image_platforms}], \
         the control plane runs {local_platform}, and no active worker node \
         reports a matching architecture"
    )]
    NoCompatibleNode {
        /// Platforms the image exists for, comma-separated.
        image_platforms: String,
        /// Platform of the control plane, or "unknown" when not declared.
        local_platform: String,
    },

    #[error(
        "{replicas} replicas requested with anti-affinity, but only {available} node(s) are \
         eligible — {cause} ({excluded}). Set replicas to {available}, add an eligible node, \
         or disable anti-affinity to stack replicas on the nodes you have"
    )]
    InsufficientCompatibleNodes {
        /// Replicas the deployment asked for.
        replicas: u32,
        /// Nodes that are actually eligible.
        available: usize,
        /// What eliminated the rest, as one phrase. Not always the image
        /// architecture: the ADR-045 Docker socket gate drops nodes from the
        /// same pool, and a message that blamed the architecture for a socket
        /// exclusion would send the operator to rebuild an image that is fine.
        cause: String,
        /// What was dropped from the pool and why, already formatted per node.
        excluded: String,
    },

    #[error(
        "Placement constraints selected node(s) that are not eligible ({excluded}); \
         refusing to ignore the requested placement"
    )]
    PlacementConstraintsUnsatisfied {
        /// Constrained nodes that were dropped from the pool and why. Each
        /// entry names its own reason, which is not necessarily the image
        /// architecture — see `InsufficientCompatibleNodes::cause`.
        excluded: String,
    },

    #[error(
        "No eligible node for this deployment: {excluded}. A dedicated node only runs \
         environments that list its ID in target_nodes — pin the environment to it, or join a \
         node without the temps.sh/role=dedicated label to take unpinned deployments"
    )]
    DedicatedNodesNotPinned {
        /// Every node dropped from the pool, formatted as
        /// `node <id> (<name>) <reason>`; at least one is a dedicated node.
        excluded: String,
    },

    #[error(
        "No worker node can take this deployment: {excluded}. Fix that worker, or join another \
         one with `temps join`"
    )]
    WorkersBlocked {
        /// Every node dropped from the pool, formatted as `'<name>' <reason>`;
        /// at least one is online but cannot take workloads.
        excluded: String,
    },

    #[error(
        "This control plane does not run application containers (serve profile \
         'control-plane'), and no eligible worker node is available for the \
         {requested_replicas} requested replica(s). Join a worker node with \
         `temps join` — or run the control plane with `--profile full` if it \
         should host workloads itself"
    )]
    LocalWorkloadsDisabled {
        /// Replicas the deployment asked for, so the message reflects the
        /// request rather than implying a single container.
        requested_replicas: u32,
    },

    #[error(
        "Project '{project_slug}' is declared as requiring host Docker access on this control \
         plane (ADR 045), but {reason}. Deploying it on a host that does not grant it would \
         start the container without the Docker socket it exists to use, so placement is \
         refused instead. Declare it on the control plane and grant it on at least one node: \
         set TEMPS_DOCKER_SOCKET_PROJECTS={project_slug} on that host and restart its `temps \
         agent` (or `temps serve` for the control plane)"
    )]
    DockerSocketNotSchedulable {
        /// Project the deployment is for.
        project_slug: String,
        /// Which of the two failure shapes this is, already phrased for the
        /// operator: no host grants it and is schedulable, or the hosts that
        /// grant it are not schedulable right now.
        reason: String,
    },

    #[error(
        "Identity '{claimed}' is the control plane's {role}; a node cannot register under it, \
         or the cluster CA would sign the node a certificate valid for the control plane"
    )]
    ControlPlaneIdentity { claimed: String, role: String },

    #[error(
        "Node '{node_name}' cannot register with '{claimed}': it is {holder}. A node registers \
         with its own underlay or public address and the control plane assigns its mesh \
         address, or the cluster CA would sign the node a certificate for a mesh identity"
    )]
    MeshIdentityReserved {
        node_name: String,
        claimed: String,
        holder: temps_network::mesh::MeshIdentityHolder,
    },

    #[error(
        "Node '{node_name}' presented the enrollment token {token_id} of pairing \
         '{pairing_name}' (id {pairing_id}) from {arrived}; a pairing's token is only accepted \
         over the WireGuard mesh from the address the pairing reserved ({reserved_address}). \
         Run `temps join --pair` with the pairing code on the machine being paired"
    )]
    PairingSourceRefused {
        node_name: String,
        token_id: i32,
        pairing_id: i32,
        pairing_name: String,
        reserved_address: String,
        /// Where the registration came from, phrased for the message.
        arrived: String,
    },

    #[error(
        "Node '{node_name}' could not complete the pairing of enrollment token {token_id}: {source}"
    )]
    Pairing {
        node_name: String,
        token_id: i32,
        #[source]
        source: temps_network::mesh::MeshError,
    },

    #[error(
        "Failed to read the WireGuard mesh settings while registering node '{node_name}': {source}"
    )]
    MeshSettings {
        node_name: String,
        #[source]
        source: temps_network::mesh::MeshError,
    },

    #[error(
        "Cannot remove node {node_id} ('{node_name}'): it is the only target node of {}. \
         Removing it would leave that placement with no node, which would silently let \
         those deployments run on any node. Change their target nodes first",
        describe_placements(placements)
    )]
    OnlyPlacementTarget {
        node_id: i32,
        node_name: String,
        placements: Vec<NodePlacementReference>,
    },

    #[error("Database error: {0}")]
    Database(#[from] sea_orm::DbErr),

    #[error("DNS registry operation failed: {0}")]
    DnsRegistry(#[from] temps_dns::DnsRegistryError),
}

/// The `(container name, address)` pairs of a heartbeat's overlay report
/// that are addresses, at most [`MAX_REPORTED_OVERLAY_ADDRESSES`] of them.
pub fn parse_observed_addresses(observed: &[(String, String)]) -> Vec<(String, std::net::IpAddr)> {
    observed
        .iter()
        .take(MAX_REPORTED_OVERLAY_ADDRESSES)
        .filter_map(|(name, ip)| {
            let ip = ip.trim().parse().ok()?;
            (!name.is_empty()).then(|| (name.clone(), ip))
        })
        .collect()
}

/// The pairs of `observed` whose address is inside `compute_cidr`, the
/// overlay subnet the control plane allocated node `node_id`. A worker's
/// report is its own word: an address outside its subnet (or any, when it
/// has none allocated) is dropped and logged, so a report can never move a
/// service's stored address or DNS record somewhere its containers cannot
/// be.
pub fn addresses_within_compute_cidr(
    node_id: i32,
    compute_cidr: Option<&str>,
    observed: Vec<(String, std::net::IpAddr)>,
) -> Vec<(String, std::net::IpAddr)> {
    partition_by_compute_cidr(node_id, compute_cidr, observed).0
}

/// [`addresses_within_compute_cidr`], with the names of the containers
/// whose address was dropped: they were reported running, so a caller that
/// withdraws the records of absent containers must not take them for
/// stopped ones.
pub fn partition_by_compute_cidr(
    node_id: i32,
    compute_cidr: Option<&str>,
    observed: Vec<(String, std::net::IpAddr)>,
) -> (Vec<(String, std::net::IpAddr)>, Vec<String>) {
    if observed.is_empty() {
        return (observed, Vec::new());
    }
    let (inside, outside): (Vec<_>, Vec<_>) = observed
        .into_iter()
        .partition(|(_, ip)| temps_core::node_address::in_node_overlay_subnet(compute_cidr, *ip));
    if let Some((container, address)) = outside.first() {
        tracing::warn!(
            node_id,
            compute_cidr = ?compute_cidr,
            rejected = outside.len(),
            container = %container,
            address = %address,
            "ignoring reported container overlay addresses outside the node's overlay subnet \
             (or all of them, when it has none allocated); their services' stored addresses and \
             DNS records are left as they are"
        );
    }
    let rejected = outside.into_iter().map(|(name, _)| name).collect();
    (inside, rejected)
}

/// A managed service that blocks a node's removal.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct NodeServiceReference {
    pub service_id: i32,
    pub service_name: String,
    pub service_type: String,
}

/// `postgres 'orders' (id 4), ...` for messages.
fn describe_services(services: &[NodeServiceReference]) -> String {
    services
        .iter()
        .map(|s| {
            format!(
                "{} '{}' (id {})",
                s.service_type, s.service_name, s.service_id
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The row a [`NodePlacementReference`] was read from, to rewrite it.
enum PlacementRow {
    Environment(Box<environments::Model>),
    Project(Box<projects::Model>),
}

/// `targets` without `node_id`, order kept.
fn remaining_targets(targets: &[i32], node_id: i32) -> Vec<i32> {
    targets
        .iter()
        .copied()
        .filter(|id| *id != node_id)
        .collect()
}

/// `environment 'production' (id 4) of project 'shop', ...` for messages.
fn describe_placements(placements: &[NodePlacementReference]) -> String {
    placements
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// A placement (an environment's, or a project's default) whose
/// `target_nodes` names a node.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct NodePlacementReference {
    pub project_id: i32,
    pub project_name: String,
    /// `None` for the project's default placement, which environments
    /// without their own `target_nodes` inherit.
    pub environment_id: Option<i32>,
    pub environment_name: Option<String>,
    /// The placement's `target_nodes`: as stored when reporting a refusal,
    /// and what is left after the removed node was taken out when reporting
    /// an update.
    pub target_nodes: Vec<i32>,
}

impl std::fmt::Display for NodePlacementReference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.environment_name, self.environment_id) {
            (Some(name), Some(id)) => write!(
                f,
                "environment '{}' (id {}) of project '{}'",
                name, id, self.project_name
            ),
            _ => write!(f, "project '{}' (default placement)", self.project_name),
        }
    }
}

/// What removing a node changed besides deleting its row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodeRemoval {
    /// Placements that named the node and still name other nodes; the
    /// node's ID was taken out of each, and `target_nodes` holds the rest.
    pub placements_updated: Vec<NodePlacementReference>,
    /// Environments that were serving from the node when it was removed as
    /// gone ([`ServingContainers::RecordLost`]). Their containers there are
    /// recorded as orphaned; each needs a redeploy to run again.
    pub lost_environments: Vec<String>,
}

/// What removing a node does about containers a deployment still serves
/// from it (ADR 057).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServingContainers {
    /// Refuse the removal: moving them to another node is a drain's job.
    Refuse,
    /// The operator says the host is gone: record them as orphaned and
    /// report their environments. Honoured only while the node is
    /// unreachable ([`node_is_unreachable`]), checked again under the
    /// node's row lock, so a node that is still heartbeating is never
    /// pulled out from under its traffic.
    RecordLost,
}

/// How long a node may go without a heartbeat before the control plane
/// treats it as unreachable. The health check marks an `active` node
/// `offline` after this long. Shared with the proxy and the DNS publisher.
pub use temps_core::node_liveness::NODE_HEARTBEAT_STALE_SECS;

/// Environments listed by name when a removal reports the ones serving from
/// a node; the rest are counted.
const MAX_LISTED_SERVING_ENVIRONMENTS: u64 = 20;

/// Whether the control plane has stopped hearing from `node`: no heartbeat
/// ever, or none for longer than [`NODE_HEARTBEAT_STALE_SECS`]. Decided on
/// the heartbeat alone, never the status: a node that was draining when its
/// agent stopped keeps its status but is just as gone, and the health
/// check's `offline` can land just after a heartbeat brought the node back.
/// `last_heartbeat` is the control plane's own receive time.
pub fn node_is_unreachable(node: &nodes::Model, now: chrono::DateTime<chrono::Utc>) -> bool {
    match node.last_heartbeat {
        Some(heartbeat) => now - heartbeat > chrono::Duration::seconds(NODE_HEARTBEAT_STALE_SECS),
        None => true,
    }
}

/// How [`NodeRemoval::lost_environments`] names a Compose stack whose
/// volumes were on a node removed as lost.
fn compose_stack_lost_note(environment_name: &str, environment_id: i32) -> String {
    format!(
        "Docker Compose stack of environment '{environment_name}' (id {environment_id}): \
         its volumes were on the removed node, so its next deployment starts it without them"
    )
}

/// Request to register a new worker node.
#[derive(Debug, Clone)]
pub struct RegisterNodeRequest {
    pub name: String,
    pub token_hash: String,
    /// Encrypted plaintext token for control plane → agent auth
    pub token_encrypted: Option<String>,
    pub address: String,
    pub private_address: String,
    pub public_endpoint: Option<String>,
    pub wg_public_key: Option<String>,
    pub role: String,
    pub labels: serde_json::Value,
    /// X25519 public key for ECIES certificate encryption (edge nodes only)
    pub edge_public_key: Option<String>,
    /// Container platform of the node's Docker daemon (`linux/amd64`,
    /// `linux/arm64`). `None` from agents older than multi-arch support —
    /// the next heartbeat fills it in.
    pub architecture: Option<String>,
    /// SHA-256 hash of the node's *current* token, supplied to prove possession
    /// when re-registering (changing identity) a node that already exists.
    /// `None` for first-time registration or when no proof is offered.
    /// (ADR-020 WS-1.2 / enroll-1.)
    pub prior_token_hash: Option<String>,
    /// The enrollment token is bound to this name: an identity conflict
    /// suggests no other name, which that token could not register.
    pub name_bound: bool,
}

/// A node's container platform changed (or was reported for the first time).
#[derive(Debug, Clone)]
pub struct ArchitectureChange {
    pub node_id: i32,
    pub node_name: String,
    /// `None` when the node had never reported a platform.
    pub from: Option<String>,
    pub to: String,
}

/// A worker's host policy differs from the one last recorded for it in the
/// audit log (ADR-135 §9): its
/// operator edited the file and restarted the agent, or something else now
/// speaks as the node. Reported for the audit log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeHostPolicyChange {
    pub node_id: i32,
    pub node_name: String,
    /// What the node advertises now.
    pub current: temps_host_policy::HostPolicyAdvertisement,
    pub changes: temps_host_policy::HostPolicyDiff,
    /// The node is back at the recorded policy, after another whose audit
    /// row may have been written without being marked as recorded. The
    /// changes are measured from that one.
    pub back_at_recorded: bool,
}

/// The change from the host policy last recorded in the audit log (kept in
/// the `stored` capacity) to the one in the `current` capacity, or `None`
/// when they are the same or the node does not report one. With nothing
/// recorded yet, the node's policy is compared with "denies nothing".
///
/// The recorded policy is only marked after its audit row is stored, so the
/// audit log may end with a later one: the policy stored as being recorded
/// (`mark_host_policy_recording`). A node back at the recorded policy while
/// that one is there has changed from it.
pub fn host_policy_change(
    node_id: i32,
    node_name: &str,
    stored: &serde_json::Value,
    current: &serde_json::Value,
) -> Option<NodeHostPolicyChange> {
    use temps_host_policy::HostPolicyAdvertisement;
    let now = HostPolicyAdvertisement::from_capacity(current)?;
    let recorded = HostPolicyAdvertisement::recorded_in_capacity(stored).unwrap_or_default();
    let mut changes = now.changes_since(&recorded);
    let back_at_recorded = changes.is_empty();
    if back_at_recorded {
        changes = now.changes_since(&HostPolicyAdvertisement::recording_in_capacity(stored)?);
    }
    (!changes.is_empty()).then(|| NodeHostPolicyChange {
        node_id,
        node_name: node_name.to_string(),
        current: now,
        changes,
        back_at_recorded,
    })
}

/// What a heartbeat changed, or asks to change, that decides where work is placed. Reported by the
/// node itself, so the caller audits it.
#[derive(Debug, Clone, Default)]
pub struct HeartbeatChanges {
    pub architecture: Option<ArchitectureChange>,
    /// The node's host policy differs from the one it last advertised
    /// (ADR-135 §9). `None` when it is unchanged, or the node reports none.
    pub host_policy: Option<NodeHostPolicyChange>,
    /// The change of labels the node newly asks for (ADR-124). `None` when it
    /// asks for none, or for the one already waiting.
    pub label_request: Option<super::node_label_changes::NodeLabelChanges>,
    /// The labels the node reports are not the ones it has: an operator has to
    /// approve them first.
    pub labels_pending: bool,
    /// Why the labels the node reports are not kept for approval.
    pub labels_refused: Option<String>,
    /// The overlay subnet the control plane allocated the node, as this
    /// heartbeat read it: the only addresses its containers can hold, so
    /// the only ones a report of them may move a record to
    /// ([`addresses_within_compute_cidr`]).
    pub compute_cidr: Option<String>,
}

/// A node whose label request was approved, and what that changed.
#[derive(Debug, Clone)]
pub struct ApprovedLabels {
    pub node: nodes::Model,
    pub changes: super::node_label_changes::NodeLabelChanges,
}

/// Most container overlay addresses one heartbeat may carry; matches the
/// agent's own bound.
pub const MAX_REPORTED_OVERLAY_ADDRESSES: usize = 4096;

/// Request to update a node's heartbeat.
#[derive(Debug, Clone)]
pub struct HeartbeatRequest {
    pub capacity: serde_json::Value,
    /// The labels the agent reports. Others than the node's own are only a
    /// request (ADR-124).
    pub labels: Option<serde_json::Value>,
    /// Container platform reported by the agent (`linux/amd64`, `linux/arm64`).
    /// `None` from a pre-multi-arch agent; in that case the stored value is
    /// left untouched rather than cleared, so an operator-set value survives.
    pub architecture: Option<String>,
    /// DNS resolver health reported by the agent (ADR-024). `None` from an
    /// agent binary older than this feature, or a tick that raced before the
    /// agent's network-sync loop first ran — in both cases the stored
    /// columns are left untouched rather than cleared, same treatment as
    /// `architecture` above.
    pub dns_resolver: Option<DnsResolverHeartbeatUpdate>,
    /// Project slugs this node grants host Docker access to (ADR 045), as
    /// reported by the agent from its own `TEMPS_DOCKER_SOCKET_PROJECTS`.
    ///
    /// `Some(vec![])` is meaningful and must be honoured: it is how an
    /// operator who *removed* a grant and restarted the agent tells the
    /// scheduler to stop placing that project here. `None` means "not
    /// reported" — a pre-ADR-045 agent — and leaves the stored value
    /// untouched, same rule as `architecture` above.
    pub docker_socket_projects: Option<Vec<String>>,
    pub public_ingress: Option<PublicIngressHeartbeatUpdate>,
    /// Cross-node overlay state (ADR 056). `None` from an older agent, or
    /// before its network-sync loop first ran: stored columns untouched.
    pub overlay: Option<OverlayHeartbeatUpdate>,
    /// The node's occupied IPv4 ranges (ADR 056), sent when they change.
    /// `None` leaves the stored ranges untouched; already validated.
    pub occupied_ranges: Option<Vec<temps_network::occupied::OccupiedRange>>,
    /// Deployment ids running on the node without its cluster resolver,
    /// already bounded. `None` from an older agent leaves the stored value
    /// untouched; an empty list clears it.
    pub deployments_without_resolver: Option<Vec<i64>>,
    /// The VXLAN network ID the agent follows (ADR 062), already validated.
    /// `None` from an agent older than per-cluster network IDs.
    pub overlay_vxlan_vni: Option<u32>,
}

/// What the agent last saw of its cross-node overlay (ADR 056).
#[derive(Debug, Clone)]
pub struct OverlayHeartbeatUpdate {
    pub ready: bool,
    /// The allocation the overlay runs on; recorded as applied when `ready`.
    pub compute_cidr: Option<ipnet::Ipv4Net>,
    /// Why the overlay is unavailable (cause and fix), when it is not ready.
    pub last_error: Option<String>,
}

/// `nodes.overlay_status` values.
pub const OVERLAY_READY: &str = "ready";
pub const OVERLAY_UNAVAILABLE: &str = "unavailable";

/// Longest stored overlay error. The agent's messages name the colliding
/// range, its owner and both fixes, which takes more than a DNS error.
const OVERLAY_ERROR_MAX_CHARS: usize = 2000;

/// Why an agent that reports an overlay but no network ID cannot be on this
/// cluster's overlay (ADR 062): it predates per-cluster network IDs and runs
/// the overlay on 42 whatever the cluster uses. `None` when it can.
pub(crate) fn overlay_predates_network_id(
    reported_vni: Option<u32>,
    cluster_vni: u32,
) -> Option<String> {
    if reported_vni.is_some() || cluster_vni == temps_network::DEFAULT_VXLAN_VNI {
        return None;
    }
    Some(format!(
        "this node's agent predates per-cluster network IDs: it runs the overlay on network \
         ID {}, this cluster uses {cluster_vni}. Upgrade Temps on it (`sudo temps upgrade`) \
         and restart its agent.",
        temps_network::DEFAULT_VXLAN_VNI
    ))
}

#[derive(Debug, Clone)]
pub struct PublicIngressHeartbeatUpdate {
    pub running: bool,
    pub last_error: Option<String>,
    pub certificate_count: i32,
    pub route_count: i32,
    pub unsupported_route_count: i32,
    pub unsupported_reasons: Vec<String>,
}

impl PublicIngressHeartbeatUpdate {
    pub const MAX_UNSUPPORTED_REASONS: usize = 100;
    pub const MAX_UNSUPPORTED_REASON_CHARS: usize = 512;

    pub fn validated(
        running: bool,
        last_error: Option<String>,
        certificate_count: i64,
        route_count: i64,
        unsupported_route_count: i64,
        unsupported_reasons: Vec<String>,
    ) -> Result<Self, NodeError> {
        let certificate_count = validate_ingress_count("certificate_count", certificate_count)?;
        let route_count = validate_ingress_count("route_count", route_count)?;
        let unsupported_route_count =
            validate_ingress_count("unsupported_route_count", unsupported_route_count)?;
        let heartbeat = Self {
            running,
            last_error,
            certificate_count,
            route_count,
            unsupported_route_count,
            unsupported_reasons,
        };
        heartbeat.validate()?;
        Ok(heartbeat)
    }

    fn validate(&self) -> Result<(), NodeError> {
        for (field, value) in [
            ("certificate_count", self.certificate_count),
            ("route_count", self.route_count),
            ("unsupported_route_count", self.unsupported_route_count),
        ] {
            if value < 0 {
                return Err(NodeError::Validation {
                    message: format!(
                        "public ingress {field} must not be negative (received {value})"
                    ),
                });
            }
        }
        if self.unsupported_reasons.len() > Self::MAX_UNSUPPORTED_REASONS {
            return Err(NodeError::Validation {
                message: format!(
                    "public ingress unsupported_reasons has {} entries; maximum is {}",
                    self.unsupported_reasons.len(),
                    Self::MAX_UNSUPPORTED_REASONS
                ),
            });
        }
        if let Some((index, reason)) = self
            .unsupported_reasons
            .iter()
            .enumerate()
            .find(|(_, reason)| reason.chars().count() > Self::MAX_UNSUPPORTED_REASON_CHARS)
        {
            return Err(NodeError::Validation {
                message: format!(
                    "public ingress unsupported_reasons[{index}] has {} characters; maximum is {}",
                    reason.chars().count(),
                    Self::MAX_UNSUPPORTED_REASON_CHARS
                ),
            });
        }
        Ok(())
    }
}

fn validate_ingress_count(field: &str, value: i64) -> Result<i32, NodeError> {
    if value < 0 {
        return Err(NodeError::Validation {
            message: format!("public ingress {field} must not be negative (received {value})"),
        });
    }
    i32::try_from(value).map_err(|_| NodeError::Validation {
        message: format!(
            "public ingress {field} exceeds the supported maximum {} (received {value})",
            i32::MAX
        ),
    })
}

/// Service-layer view of the agent-reported DNS resolver health, decoupled
/// from the wire DTO (`handlers::nodes::DnsResolverHeartbeat`) per the
/// three-layer architecture — handlers convert one to the other.
#[derive(Debug, Clone)]
pub struct DnsResolverHeartbeatUpdate {
    pub running: bool,
    pub tasks_alive: bool,
    pub last_sync_success_at: Option<chrono::DateTime<chrono::Utc>>,
    pub consecutive_sync_failures: i32,
    pub last_sync_error: Option<String>,
    pub record_count: i32,
}

/// Merge the ADR-045 advertised Docker socket grant into the capacity JSON a
/// heartbeat will persist.
///
/// Pure so the two rules that matter can be asserted without a database:
/// an explicitly reported list always wins — including an **empty** one, which
/// is how an operator who removed a grant and restarted the agent stops the
/// scheduler placing that project there — and an absent list carries the
/// previous value forward rather than clearing it, so a pre-ADR-045 agent
/// binary cannot silently drop a grant the node is in fact honouring.
fn resolve_heartbeat_capacity(
    mut capacity: serde_json::Value,
    reported: Option<Vec<String>>,
    previous_capacity: &serde_json::Value,
) -> serde_json::Value {
    match reported {
        Some(slugs) => {
            temps_core::docker_socket_grant::set_capacity_grants(&mut capacity, &slugs);
        }
        None => {
            let previous = temps_core::docker_socket_grant::capacity_grants(previous_capacity);
            if !previous.is_empty() {
                temps_core::docker_socket_grant::set_capacity_grants(&mut capacity, &previous);
            }
        }
    }
    capacity
}

/// Slugs a node advertises that this control plane never declared (ADR 045).
///
/// Such an advertisement does nothing — the placement gate exists only for
/// projects named in the *control plane's* `TEMPS_DOCKER_SOCKET_PROJECTS`, so
/// a node cannot conjure one — but it is never benign: either the operator set
/// the variable on the worker and forgot the control plane (the common case,
/// and otherwise invisible: the project simply deploys without the socket), or
/// the node is reporting slugs nobody configured. Both deserve a line naming
/// the node.
///
/// Pure, so the rule is testable without a database.
fn undeclared_advertisements(
    declared: &temps_core::docker_socket_grant::DockerSocketGrant,
    advertised: &[String],
) -> Vec<String> {
    advertised
        .iter()
        .filter(|slug| !declared.declares(slug))
        .cloned()
        .collect()
}

fn rejoin_proof_state(proof_given: bool) -> &'static str {
    if proof_given {
        "and the proof sent does not match it"
    } else {
        "which was not sent"
    }
}

/// What a worker joining outbound claims to prove it is a known node with
/// (ADR 060).
#[derive(Clone, Copy)]
pub struct RejoinClaim<'a> {
    /// [`temps_core::node_pki::rejoin_proof`] as the worker computed it.
    pub proof: &'a str,
    /// The join token of this enrollment, which the proof is bound to.
    pub join_token: &'a str,
}

/// The node a mesh enrollment joins again (ADR 060): the node holding
/// `public_key` as its mesh key, under the same `name`, when the caller
/// proved it holds that node's current agent token: `claim` carries
/// [`temps_core::node_pki::rejoin_proof`] keyed by the stored token hash and
/// bound to this enrollment's join token, compared in constant time.
///
/// A WireGuard public key is not a secret, so the key and name alone prove
/// nothing: without a valid proof the enrollment is refused with
/// [`NodeError::RejoinNotProven`], which changes nothing. `Ok(None)` when no
/// node holds the key, or a node of another name does: the enrollment then
/// goes on as a new one, which refuses a key in use.
pub async fn proven_rejoin<C: ConnectionTrait>(
    db: &C,
    name: &str,
    public_key: &str,
    claim: Option<RejoinClaim<'_>>,
) -> Result<Option<nodes::Model>, NodeError> {
    let Some(node) = nodes::Entity::find()
        .filter(nodes::Column::MeshWgPublicKey.eq(public_key))
        .one(db)
        .await?
    else {
        return Ok(None);
    };
    if node.name != name.trim() {
        return Ok(None);
    }
    let proven = claim.is_some_and(|claim| {
        temps_core::node_pki::rejoin_proof(&node.token_hash, name, public_key, claim.join_token)
            .is_some_and(|expected| {
                constant_time_eq(
                    expected.as_bytes(),
                    claim.proof.trim().to_ascii_lowercase().as_bytes(),
                )
            })
    });
    if !proven {
        tracing::warn!(
            node_id = node.id,
            node_name = %node.name,
            proof_given = claim.is_some(),
            "Refused a mesh enrollment with a node's WireGuard key and name but without proof it is that node"
        );
        return Err(NodeError::RejoinNotProven {
            node_id: node.id,
            node_name: node.name,
            proof_given: claim.is_some(),
        });
    }
    Ok(Some(node))
}

/// How many numbered names [`NodeService::free_node_name`] tries.
const MAX_SUGGESTED_NAME_SUFFIX: u32 = 99;

/// `base-N` for the smallest `N >= 2` not in `taken` (lowercased names), if
/// it is a valid node name. Pure, so the choice is testable.
fn first_free_name(base: &str, taken: &HashSet<String>) -> Option<String> {
    (2..=MAX_SUGGESTED_NAME_SUFFIX)
        .map(|n| format!("{base}-{n}"))
        .find(|name| !taken.contains(&name.to_lowercase()))
        .filter(|name| is_valid_node_name(name))
}

/// `value` with the SQL `LIKE` wildcards and the escape character escaped.
fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Which of the identities a registration claims collides with `owner`'s.
/// Pure so the cross-field matching rule (a *name* may collide with another
/// node's *address*, and vice versa) is testable without a database.
fn identity_conflict_value(
    claimed: &[String],
    owner_name: &str,
    owner_address: &str,
    owner_private_address: &str,
) -> Option<String> {
    // Case-insensitive, matching the DB-side comparison. DNS name verification
    // in rustls is case-insensitive, so `Worker-1` and `worker-1` are the same
    // identity for mTLS server-name checking even though Postgres `=` on text
    // says otherwise.
    let matches = |value: &String, other: &str| value.eq_ignore_ascii_case(other);
    claimed
        .iter()
        .find(|value| {
            matches(value, owner_name)
                || matches(value, owner_address)
                || matches(value, owner_private_address)
        })
        .cloned()
}

/// Cap for `nodes.dns_resolver_last_error`, mirrored from
/// `temps_node_dns::sync_client::SYNC_ERROR_REASON_MAX_BYTES` — the
/// agent should already send a short reason, but the control plane must not
/// trust that unconditionally.
const DNS_ERROR_MAX_BYTES: usize = 512;

/// Truncate to a char boundary at or before `DNS_ERROR_MAX_BYTES`.
fn truncate_dns_error(reason: &str) -> String {
    if reason.len() <= DNS_ERROR_MAX_BYTES {
        return reason.to_string();
    }
    let mut end = DNS_ERROR_MAX_BYTES;
    while end > 0 && !reason.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}... (truncated)", &reason[..end])
}

/// Sorted, deduplicated and capped like the agent's own report, so an older
/// or misbehaving agent cannot write an unbounded list into the column.
fn bounded_deployment_ids(mut ids: Vec<i64>) -> Vec<i64> {
    ids.sort_unstable();
    ids.dedup();
    ids.truncate(temps_deployer::resolver_coverage::MAX_REPORTED_DEPLOYMENTS);
    ids
}

/// Extract the host from a validated node agent URL or private address for use
/// as a server-authoritative certificate SAN, or from the control plane's
/// external URL.
pub fn node_address_host(address: &str) -> String {
    let address = address.trim();
    let authority = address
        .strip_prefix("https://")
        .or_else(|| address.strip_prefix("http://"))
        .unwrap_or(address)
        .split('/')
        .next()
        .unwrap_or(address);
    if let Some(bracketed) = authority.strip_prefix('[') {
        if let Some(end) = bracketed.find(']') {
            return bracketed[..end].to_string();
        }
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            host.to_string()
        }
        _ => authority.to_string(),
    }
}

/// Field checks every registration passes before any database work.
/// A name a node may register under: at most 63 letters, digits, '-', '.'
/// or '_'. Restricted to a DNS-label-style charset because the name is
/// surfaced in logs and injected into every container's `TEMPS_NODE_NAME`
/// env var, so shell metacharacters, newlines and control characters are
/// refused defensively.
pub fn is_valid_node_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= temps_core::node_pki::MAX_NODE_NAME_LEN
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.' || b == b'_')
}

fn validate_registration(request: &RegisterNodeRequest) -> Result<(), NodeError> {
    if request.name.is_empty() {
        return Err(NodeError::Validation {
            message: "Node name cannot be empty".into(),
        });
    }
    if !is_valid_node_name(&request.name) {
        return Err(NodeError::Validation {
            message: "Node name must be <=63 chars of letters, digits, '-', '.', or '_'".into(),
        });
    }

    if request.address.is_empty() {
        return Err(NodeError::Validation {
            message: "Node address cannot be empty".into(),
        });
    }

    // The control plane's node API is verified by this name (ADR 048 D3); a
    // node holding a leaf for it could impersonate the control plane. It is
    // longer than any node name, so the length rule above already refuses it
    // as a name; the address fields are checked here too, for callers that
    // reach the service without the handler's IP validation.
    for value in [
        request.name.as_str(),
        request.address.as_str(),
        request.private_address.as_str(),
    ] {
        let host = node_address_host(value);
        if temps_core::node_pki::is_reserved_control_plane_name(&host) {
            return Err(NodeError::ControlPlaneIdentity {
                claimed: host,
                role: "reserved TLS server name".to_string(),
            });
        }
    }
    Ok(())
}

/// What a registration needs from its caller beyond the node's own claims.
#[derive(Debug, Clone, Default)]
pub struct RegistrationContext {
    /// The enrollment token the node registered with, when it was minted for
    /// a node pairing (ADR 048 D2b): the node is linked to that pairing.
    pub pairing_token_id: Option<i32>,
    /// Hosts the control plane is reached at (its external URL's host). A
    /// node may not register under them, or the cluster CA would sign it a
    /// certificate valid for the control plane.
    pub control_plane_hosts: Vec<String>,
    /// The TCP peer address, when the registration arrived on the control
    /// plane's mesh node API (ADR 048 D3); `None` on every other listener.
    /// Set from the connection, never from anything the client sends. A
    /// pairing's enrollment token is only accepted with this set to the
    /// address the pairing reserved.
    pub node_api_peer: Option<std::net::IpAddr>,
}

/// The pairing a registration redeemed the enrollment token of, when the
/// registration came from that pairing's reserved mesh address over the
/// node API (ADR 048 D2b).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairingSource {
    pub pairing_id: i32,
    pub mesh_address: std::net::Ipv4Addr,
}

impl PairingSource {
    /// The registration's own mesh address, when it registers under it
    /// (`private_address` is the pairing's address): a worker that joined
    /// outbound only (ADR 055). That one mesh-pool address is exempt from
    /// the mesh identity checks; nothing else is.
    pub fn own_mesh_address(
        &self,
        private_address: &str,
    ) -> Option<temps_network::mesh::OwnMeshAddress> {
        (temps_network::mesh::identity_ipv4(private_address) == Some(self.mesh_address)).then_some(
            temps_network::mesh::OwnMeshAddress {
                owner: temps_network::mesh::MeshAddressOwner::Pairing(self.pairing_id),
                address: self.mesh_address,
            },
        )
    }
}

/// The first of `claimed` that is one of `reserved`, compared
/// case-insensitively, with the reason it is reserved.
fn reserved_identity_claimed<'a>(
    claimed: &[String],
    reserved: &'a [(String, &'static str)],
) -> Option<(String, &'a str)> {
    claimed.iter().find_map(|value| {
        reserved
            .iter()
            .find(|(identity, _)| identity.eq_ignore_ascii_case(value))
            .map(|(_, role)| (value.clone(), *role))
    })
}

pub struct NodeService {
    db: Arc<DatabaseConnection>,
    /// Replicas placed in this process whose container rows may not exist
    /// yet (see [`RecentPlacements`]).
    recent_placements: RecentPlacements,
}

/// How long a placement counts as a replica on its node before its container
/// row is expected to exist: a deploy writes the row once the container is
/// created, after pulling the image. While both exist the replica counts
/// twice, which only makes the next placement lean further away from it.
pub const PLACEMENT_RESERVATION_TTL: std::time::Duration = std::time::Duration::from_secs(120);

/// Placements kept at most; older ones are dropped first. A bound on memory
/// for a burst of deployments, far above what two minutes of placements hold.
const MAX_RECENT_PLACEMENTS: usize = 4096;

/// The nodes replicas were placed on in the last [`PLACEMENT_RESERVATION_TTL`].
///
/// Replica counts are read from `deployment_containers`, and a placement's
/// container row is written only once its container starts. Two placements
/// that overlap would otherwise read the same counts and pick the same node;
/// counting recent placements too spreads them.
#[derive(Default)]
pub(crate) struct RecentPlacements {
    placed: std::sync::Mutex<std::collections::VecDeque<(std::time::Instant, i32)>>,
}

impl RecentPlacements {
    pub(crate) fn record(&self, node_ids: impl IntoIterator<Item = i32>, now: std::time::Instant) {
        let mut placed = self
            .placed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::expire(&mut placed, now);
        for node_id in node_ids {
            if placed.len() == MAX_RECENT_PLACEMENTS {
                placed.pop_front();
            }
            placed.push_back((now, node_id));
        }
    }

    /// Placements per node that have not expired at `now`.
    pub(crate) fn counts(&self, now: std::time::Instant) -> std::collections::HashMap<i32, u32> {
        let mut placed = self
            .placed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::expire(&mut placed, now);
        let mut counts = std::collections::HashMap::new();
        for (_, node_id) in placed.iter() {
            *counts.entry(*node_id).or_insert(0u32) += 1;
        }
        counts
    }

    fn expire(
        placed: &mut std::collections::VecDeque<(std::time::Instant, i32)>,
        now: std::time::Instant,
    ) {
        while placed
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= PLACEMENT_RESERVATION_TTL)
        {
            placed.pop_front();
        }
    }
}

impl NodeService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self {
            db,
            recent_placements: RecentPlacements::default(),
        }
    }

    /// Record that replicas were just placed on these nodes (the control
    /// plane as [`temps_core::CONTROL_PLANE_NODE_ID`]), so placements that
    /// follow before their containers are registered count them.
    pub fn record_placements(&self, node_ids: impl IntoIterator<Item = i32>) {
        self.recent_placements
            .record(node_ids, std::time::Instant::now());
    }

    /// [`Self::running_replica_counts`] plus the replicas placed in this
    /// process in the last [`PLACEMENT_RESERVATION_TTL`].
    pub async fn committed_replica_counts(
        &self,
    ) -> Result<std::collections::HashMap<i32, u32>, NodeError> {
        let mut counts = self.running_replica_counts().await?;
        for (node_id, placed) in self.recent_placements.counts(std::time::Instant::now()) {
            let count = counts.entry(node_id).or_insert(0);
            *count = count.saturating_add(placed);
        }
        Ok(counts)
    }

    /// Reject a registration that claims an identity another node already
    /// holds — its name, its reachable address, or its mesh address.
    ///
    /// The cluster CA derives every SAN from these three fields, and
    /// `san_from_str` emits an *IP* SAN when the value parses as an address,
    /// so a name is as much an identity as an address is. Cross-checking all
    /// three against all three is what makes "register under a fresh name,
    /// claim the victim's IP" impossible rather than merely awkward.
    ///
    /// `self_node_id` is the row this registration legitimately owns (the
    /// same-name reconnection resolved by the caller), excluded so a node
    /// re-registering with its own unchanged identity is not blocked by
    /// itself.
    async fn assert_identity_unclaimed(
        &self,
        request: &RegisterNodeRequest,
        self_node_id: Option<i32>,
    ) -> Result<(), NodeError> {
        let claimed: Vec<String> = [
            request.name.trim(),
            request.address.trim(),
            request.private_address.trim(),
        ]
        .into_iter()
        .filter(|value| !value.is_empty())
        .map(|value| value.to_string())
        .collect();

        if claimed.is_empty() {
            return Ok(());
        }

        // Compare case-insensitively. `is_in` is Postgres `=` on text, which is
        // case-sensitive — so registering as `Worker-1` while `worker-1` exists
        // walked straight past this guard and still got a CA-signed certificate
        // whose DNS SAN matches the victim's name, which is the SAN-squatting
        // the guard exists to stop.
        let claimed_lower: Vec<String> = claimed.iter().map(|v| v.to_lowercase()).collect();
        let mut query = nodes::Entity::find().filter(
            sea_orm::Condition::any()
                .add(
                    sea_orm::sea_query::Expr::expr(sea_orm::sea_query::Func::lower(
                        sea_orm::sea_query::Expr::col(nodes::Column::Name),
                    ))
                    .is_in(claimed_lower.clone()),
                )
                .add(
                    sea_orm::sea_query::Expr::expr(sea_orm::sea_query::Func::lower(
                        sea_orm::sea_query::Expr::col(nodes::Column::Address),
                    ))
                    .is_in(claimed_lower.clone()),
                )
                .add(
                    sea_orm::sea_query::Expr::expr(sea_orm::sea_query::Func::lower(
                        sea_orm::sea_query::Expr::col(nodes::Column::PrivateAddress),
                    ))
                    .is_in(claimed_lower.clone()),
                ),
        );
        if let Some(self_node_id) = self_node_id {
            query = query.filter(nodes::Column::Id.ne(self_node_id));
        }

        let owner = query.one(self.db.as_ref()).await?;
        if let Some(owner) = owner {
            let conflict = identity_conflict_value(
                &claimed,
                &owner.name,
                &owner.address,
                &owner.private_address,
            )
            .unwrap_or_else(|| request.name.clone());

            tracing::warn!(
                owner_node_id = owner.id,
                owner_node_name = %owner.name,
                claimed = %conflict,
                requested_name = %request.name,
                "Rejected node registration: identity already held by another node (possible CA SAN squatting)"
            );
            return Err(NodeError::IdentityClaimed {
                claimed: conflict,
                owner: owner.name,
            });
        }

        Ok(())
    }

    /// Refuse a node that claims one of the control plane's own identities:
    /// a host it is reached at, or its mesh address. Every name and address a
    /// node registers becomes a SAN on the leaf the cluster CA signs it, and
    /// nodes paired over the mesh verify the control plane against that CA.
    ///
    /// `own` is the registration's own mesh address (ADR 055), accepted in
    /// `address` and `private_address` but never as the name.
    async fn assert_not_control_plane_identity(
        &self,
        request: &RegisterNodeRequest,
        control_plane_hosts: &[String],
        own: Option<temps_network::mesh::OwnMeshAddress>,
    ) -> Result<(), NodeError> {
        let claimed: Vec<String> = [
            request.name.trim().to_string(),
            node_address_host(&request.address),
            node_address_host(&request.private_address),
        ]
        .into_iter()
        .filter(|value| !value.is_empty())
        .collect();
        let hosts: Vec<(String, &'static str)> = control_plane_hosts
            .iter()
            .map(|host| host.trim().to_string())
            .filter(|host| !host.is_empty())
            .map(|host| (host, "host"))
            .collect();
        if let Some((claimed, role)) = reserved_identity_claimed(&claimed, &hosts) {
            tracing::warn!(
                node_name = %request.name,
                claimed = %claimed,
                role = %role,
                "Rejected node registration: it claims the control plane's own identity"
            );
            return Err(NodeError::ControlPlaneIdentity {
                claimed,
                role: role.to_string(),
            });
        }

        // Mesh identities are reserved whether or not the mesh is on: a leaf
        // is never revoked, so one signed now for the control plane's future
        // mesh address, or a future member's, would outlive any later check.
        let mesh_settings = |source| NodeError::MeshSettings {
            node_name: request.name.clone(),
            source,
        };
        let name = [request.name.trim().to_string()];
        let addresses: Vec<String> = [
            node_address_host(&request.address),
            node_address_host(&request.private_address),
        ]
        .into_iter()
        .filter(|value| !value.is_empty())
        .collect();
        let mesh_claim =
            match temps_network::mesh::mesh_identity_claimed(self.db.as_ref(), &name, None)
                .await
                .map_err(mesh_settings)?
            {
                Some(claim) => Some(claim),
                None => {
                    temps_network::mesh::mesh_identity_claimed(self.db.as_ref(), &addresses, own)
                        .await
                        .map_err(mesh_settings)?
                }
            };
        let Some(mesh_claim) = mesh_claim else {
            return Ok(());
        };
        tracing::warn!(
            node_name = %request.name,
            claimed = %mesh_claim.claimed,
            holder = %mesh_claim.holder,
            "Rejected node registration: it claims a WireGuard mesh identity"
        );
        Err(match mesh_claim.holder {
            // Same error as a claim on the control plane's host: the leaf
            // would let the node impersonate the control plane.
            temps_network::mesh::MeshIdentityHolder::ControlPlane { .. } => {
                NodeError::ControlPlaneIdentity {
                    claimed: mesh_claim.claimed,
                    role: "mesh address".to_string(),
                }
            }
            holder => NodeError::MeshIdentityReserved {
                node_name: request.name.clone(),
                claimed: mesh_claim.claimed,
                holder,
            },
        })
    }

    /// Refuse a registration that redeems a pairing's enrollment token
    /// anywhere but over the mesh node API from the pairing's reserved mesh
    /// address (ADR 048: a leaked pairing code only pairs from that address).
    /// `Ok(None)` when the token was not minted for a pairing.
    pub async fn assert_pairing_source(
        &self,
        node_name: &str,
        token_id: i32,
        node_api_peer: Option<std::net::IpAddr>,
    ) -> Result<Option<PairingSource>, NodeError> {
        let pairing = temps_network::pairing::for_enrollment_token(self.db.as_ref(), token_id)
            .await
            .map_err(|source| NodeError::Pairing {
                node_name: node_name.to_string(),
                token_id,
                source,
            })?;
        let Some(pairing) = pairing else {
            return Ok(None);
        };
        if temps_network::pairing::registration_source_matches(&pairing, node_api_peer) {
            // The source matched the reserved address, so it parses.
            if let Ok(mesh_address) = pairing.mesh_address.parse() {
                return Ok(Some(PairingSource {
                    pairing_id: pairing.id,
                    mesh_address,
                }));
            }
        }
        let arrived = match node_api_peer {
            Some(peer) => format!("mesh address {peer}"),
            None => "outside the mesh node API".to_string(),
        };
        tracing::warn!(
            node_name,
            token_id,
            pairing = pairing.id,
            reserved_address = %pairing.mesh_address,
            arrived = %arrived,
            "Rejected node registration: a pairing's enrollment token was redeemed away from the paired address"
        );
        Err(NodeError::PairingSourceRefused {
            node_name: node_name.to_string(),
            token_id,
            pairing_id: pairing.id,
            pairing_name: pairing.name,
            reserved_address: pairing.mesh_address,
            arrived,
        })
    }

    /// The one mesh-pool address this registration may name as its own, if
    /// any: the address its pairing reserved (ADR 055), or the address the
    /// node of this name already holds when it registers again from that
    /// address over the mesh node API (ADR 060). The node API only sees a
    /// peer address WireGuard routed from the key that holds it, so arriving
    /// from the node's own mesh address proves the caller holds that node's
    /// mesh key; `private_address` must name that same address.
    pub async fn own_mesh_address(
        &self,
        pairing_source: Option<PairingSource>,
        node_name: &str,
        private_address: &str,
        node_api_peer: Option<std::net::IpAddr>,
    ) -> Result<Option<temps_network::mesh::OwnMeshAddress>, NodeError> {
        if let Some(own) =
            pairing_source.and_then(|source| source.own_mesh_address(private_address))
        {
            return Ok(Some(own));
        }
        let Some(std::net::IpAddr::V4(peer)) = node_api_peer.map(|peer| peer.to_canonical()) else {
            return Ok(None);
        };
        if temps_network::mesh::identity_ipv4(private_address) != Some(peer) {
            return Ok(None);
        }
        let node = nodes::Entity::find()
            .filter(nodes::Column::Name.eq(node_name.trim()))
            .filter(nodes::Column::MeshWgAddress.eq(peer.to_string()))
            .one(self.db.as_ref())
            .await?;
        Ok(node.map(|node| temps_network::mesh::OwnMeshAddress {
            owner: temps_network::mesh::MeshAddressOwner::Node(node.id),
            address: peer,
        }))
    }

    /// Whether the managed WireGuard mesh is on, so a node that registers as
    /// `node_name` gets a private address on it.
    pub async fn mesh_enabled(&self, node_name: &str) -> Result<bool, NodeError> {
        temps_network::mesh::load_settings(self.db.as_ref())
            .await
            .map(|settings| settings.is_some())
            .map_err(|source| NodeError::MeshSettings {
                node_name: node_name.to_string(),
                source,
            })
    }

    /// Reserve signed IP identities independently of the node lifecycle.
    /// `own` is the registration's own mesh address (ADR 055), the one pool
    /// address a leaf may name.
    pub async fn reserve_certificate_addresses(
        &self,
        ca_cert_pem: &str,
        identities: &[String],
        node_name: &str,
        own: Option<temps_network::mesh::OwnMeshAddress>,
    ) -> Result<(), NodeError> {
        temps_network::mesh::reserve_certificate_addresses(
            self.db.as_ref(),
            ca_cert_pem,
            identities,
            own,
        )
        .await
        .map_err(|source| NodeError::MeshSettings {
            node_name: node_name.to_string(),
            source,
        })
    }

    /// Register a node with the checks that need the caller's context: it
    /// must not claim the control plane's identity, and a node enrolling
    /// through a pairing (ADR 048 D2b) is linked to it. Linking is one
    /// transaction; when it fails, a registration that created the node is
    /// undone so the node can run `temps join --pair` again with the same
    /// code. On [`NodeError::Pairing`] the caller gives the enrollment token
    /// its use back.
    pub async fn register_with_context(
        &self,
        request: RegisterNodeRequest,
        context: &RegistrationContext,
    ) -> Result<nodes::Model, NodeError> {
        validate_registration(&request)?;
        let Some(token_id) = context.pairing_token_id else {
            self.assert_not_control_plane_identity(&request, &context.control_plane_hosts, None)
                .await?;
            return self.register(request).await;
        };

        // Refuse before creating the node, so a pairing that cannot complete
        // never leaves a half-registered node behind.
        let node_name = request.name.clone();
        let source = self
            .assert_pairing_source(&node_name, token_id, context.node_api_peer)
            .await?;
        // A worker that joined outbound only registers under the address its
        // pairing reserved (ADR 055), and re-registers under the address it
        // holds (ADR 060); nothing else in the pool is exempt.
        let own = self
            .own_mesh_address(
                source,
                &node_name,
                &request.private_address,
                context.node_api_peer,
            )
            .await?;
        self.assert_not_control_plane_identity(&request, &context.control_plane_hosts, own)
            .await?;
        temps_network::pairing::check_linkable(self.db.as_ref(), token_id)
            .await
            .map_err(|source| NodeError::Pairing {
                node_name: node_name.clone(),
                token_id,
                source,
            })?;
        let existed = nodes::Entity::find()
            .filter(nodes::Column::Name.eq(node_name.as_str()))
            .one(self.db.as_ref())
            .await?
            .is_some();

        let node = self.register(request).await?;
        match temps_network::pairing::link_node(&self.db, token_id, node.id).await {
            Ok(Some(pairing)) => {
                tracing::info!(
                    node_id = node.id,
                    pairing = pairing.id,
                    "node registered through a pairing"
                );
                Ok(node)
            }
            Ok(None) => Ok(node),
            Err(source) => {
                tracing::error!(
                    node_id = node.id,
                    token_id,
                    error = %source,
                    "could not link the node to its pairing; undoing its registration"
                );
                if !existed {
                    if let Err(remove_error) = self.remove(node.id).await {
                        tracing::error!(
                            node_id = node.id,
                            error = %remove_error,
                            "could not undo the node registration"
                        );
                    }
                }
                Err(NodeError::Pairing {
                    node_name,
                    token_id,
                    source,
                })
            }
        }
    }

    /// Register a new node in the cluster.
    pub async fn register(&self, request: RegisterNodeRequest) -> Result<nodes::Model, NodeError> {
        validate_registration(&request)?;

        // Check for existing node with the same name
        let existing = nodes::Entity::find()
            .filter(nodes::Column::Name.eq(&request.name))
            .one(self.db.as_ref())
            .await?;

        // Nothing about the enrollment proves the caller *owns* the identity
        // it asks for, and the cluster CA signs SANs derived from exactly
        // these three fields — including the name, which `san_from_str` turns
        // into an IP SAN when it parses as an address. So a holder of a valid
        // join token could register under a fresh name while claiming a
        // victim node's address and walk away with a CA-signed certificate for
        // the victim's identity, good enough to satisfy mTLS server-name
        // verification. Identities are therefore exclusive: no registration
        // may name, or address itself as, an identity another node already
        // holds.
        self.assert_identity_unclaimed(&request, existing.as_ref().map(|node| node.id))
            .await?;

        if let Some(existing_node) = existing {
            // Identity-change guard (ADR-020 WS-1.2 / enroll-1).
            //
            // Registration resolves an existing node purely by name. Without
            // this guard, anyone holding the shared cluster join token could
            // POST a register for an existing node's name with their own token,
            // address, and WireGuard key and silently rebind that node — the
            // control plane would then dial the attacker's address to deploy,
            // exec, and hand out secrets. We refuse to overwrite an existing
            // node's identity UNLESS either (a) the caller proves possession of
            // the node's current token, or (b) the node is not currently live
            // (an operator legitimately re-provisioning a dead node). A
            // genuinely live, healthy node is never simultaneously re-joining.
            let identity_change = existing_node.token_hash != request.token_hash
                || existing_node.address != request.address
                || existing_node.private_address != request.private_address
                || existing_node.wg_public_key != request.wg_public_key;

            if identity_change {
                // F-node-9: only the node's current agent token proves the
                // caller is that node. Its name is the machine's hostname by
                // default, so a new machine with a dead node's hostname would
                // otherwise inherit that node's ID, placements and records.
                // Liveness does not matter: a dead node stays dead until it is
                // removed, and the machine joins as a new node.
                //
                // The current token proves it whether it comes as the prior
                // token or as the token itself: a join whose answer was lost
                // after this control plane stored its new token retries with
                // that same token (`temps join` stages it on disk first),
                // while `agent.json` still holds the one it replaced. Both
                // hashes are of raw tokens the handler received.
                let holds = |hash: &str| {
                    constant_time_eq(hash.as_bytes(), existing_node.token_hash.as_bytes())
                };
                let proven = request.prior_token_hash.as_deref().is_some_and(holds)
                    || holds(&request.token_hash);
                if !proven {
                    // A token bound to this name cannot register another, so
                    // a suggestion would only send the join into a 403.
                    let suggested_name = if request.name_bound {
                        None
                    } else {
                        self.free_node_name(&existing_node.name).await?
                    };
                    tracing::warn!(
                        node_id = existing_node.id,
                        node_name = %existing_node.name,
                        status = %existing_node.status,
                        prior_token_sent = request.prior_token_hash.is_some(),
                        old_address = %existing_node.address,
                        new_address = %request.address,
                        "Refused a registration under an existing node's name without proof of \
                         its current token; the machine must join as a new node"
                    );
                    return Err(NodeError::IdentityConflict {
                        name: request.name,
                        node_id: existing_node.id,
                        status: existing_node.status,
                        suggested_name,
                    });
                }

                tracing::warn!(
                    node_id = existing_node.id,
                    node_name = %existing_node.name,
                    status = %existing_node.status,
                    old_address = %existing_node.address,
                    new_address = %request.address,
                    "Node identity re-bound with proof of its current token \
                     (token/address/WireGuard key changed)"
                );
            }

            // Reconnection: update the existing node and bring it back. Its status
            // comes from `write_rejoin`, so a drain outlives the worker restarting.
            let node_id = existing_node.id;
            let mut active: nodes::ActiveModel = existing_node.into();
            active.token_hash = Set(request.token_hash);
            active.token_encrypted = Set(request.token_encrypted.clone());
            active.address = Set(request.address);
            active.private_address = Set(request.private_address);
            active.public_endpoint = Set(request.public_endpoint);
            active.wg_public_key = Set(request.wg_public_key);
            // Authorized by the token that let it join again.
            active.labels = Set(request.labels);
            active.reported_labels = Set(None);
            active.edge_public_key = Set(request.edge_public_key);
            // Only overwrite a known architecture when the agent actually
            // reported one — a pre-multi-arch agent re-joining must not wipe
            // the platform we already learned.
            if let Some(architecture) = request.architecture {
                active.architecture = Set(Some(architecture));
            }
            active.last_heartbeat = Set(Some(chrono::Utc::now()));

            let node = write_rejoin(self.db.as_ref(), node_id, active).await?;

            tracing::info!(
                node_id = node.id,
                node_name = %node.name,
                address = %node.address,
                "Node reconnected"
            );

            return Ok(node);
        }

        let model = nodes::ActiveModel {
            name: Set(request.name),
            token_hash: Set(request.token_hash),
            token_encrypted: Set(request.token_encrypted),
            address: Set(request.address),
            private_address: Set(request.private_address),
            public_endpoint: Set(request.public_endpoint),
            wg_public_key: Set(request.wg_public_key),
            role: Set(request.role),
            status: Set("active".to_string()),
            labels: Set(request.labels),
            capacity: Set(serde_json::json!({})),
            last_heartbeat: Set(Some(chrono::Utc::now())),
            edge_public_key: Set(request.edge_public_key),
            architecture: Set(request.architecture),
            ..Default::default()
        };

        let node = model.insert(self.db.as_ref()).await?;

        tracing::info!(
            node_id = node.id,
            node_name = %node.name,
            address = %node.address,
            private_address = %node.private_address,
            "Node registered"
        );

        Ok(node)
    }

    /// The first of `base-2`, `base-3`, ... that no node holds as its name,
    /// for a machine that must join as a new node because `base` is taken
    /// (F-node-9). One query; `None` past the [`MAX_SUGGESTED_NAME_SUFFIX`]th,
    /// or when the result would not be a valid node name.
    async fn free_node_name(&self, base: &str) -> Result<Option<String>, NodeError> {
        let prefix = format!("{}-", base.to_lowercase());
        let taken: HashSet<String> = nodes::Entity::find()
            .select_only()
            .column(nodes::Column::Name)
            .filter(
                sea_orm::sea_query::Expr::expr(sea_orm::sea_query::Func::lower(
                    sea_orm::sea_query::Expr::col(nodes::Column::Name),
                ))
                .like(format!("{}%", escape_like(&prefix))),
            )
            .into_tuple::<String>()
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .map(|name| name.to_lowercase())
            .collect();
        Ok(first_free_name(base, &taken))
    }

    /// Update a node's heartbeat timestamp and capacity metrics.
    /// Record a heartbeat.
    ///
    /// Returns what the node changed about itself that decides placement: its
    /// platform (`from` is `None` the first time it reports one), and the labels
    /// it asks for, which only [`Self::approve_labels`] gives it. The node
    /// supplies both, so a change is a security-relevant event, not just a log
    /// line, and the caller audits it.
    pub async fn heartbeat(
        &self,
        node_id: i32,
        request: HeartbeatRequest,
    ) -> Result<HeartbeatChanges, NodeError> {
        if let Some(ingress) = request.public_ingress.as_ref() {
            ingress.validate()?;
        }
        let node = nodes::Entity::find_by_id(node_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(NodeError::NotFoundById { node_id })?;
        let compute_cidr = node.compute_cidr.clone();

        let mut active: nodes::ActiveModel = node.clone().into();
        active.last_heartbeat = Set(Some(chrono::Utc::now()));
        // ADR 045: the advertised Docker socket grant rides in `capacity`
        // rather than a dedicated column. `capacity` is agent-derived, wholly
        // replaced on every beat and never written through the API — exactly
        // the lifecycle this list has — so a migration would buy nothing but
        // a column that can disagree with the beat that set it.
        let mut resolved_capacity = resolve_heartbeat_capacity(
            request.capacity,
            request.docker_socket_projects,
            &node.capacity,
        );
        // The agent's mesh listener survives a heartbeat that does not know
        // it yet (sent right after an agent restart, before the listener
        // binds), so calls keep going over the mesh meanwhile.
        temps_core::node_address::carry_agent_mesh_listener(
            &mut resolved_capacity,
            &node.capacity,
            node.mesh_wg_address.as_deref(),
        );
        // An advertisement narrows where a declared project may run; it never
        // declares one. Say so when a node advertises something this control
        // plane does not declare — rate-limited to the beats where the node's
        // set actually changes, since heartbeats arrive continuously and a
        // per-beat warning would be noise nobody reads.
        let advertised = temps_core::docker_socket_grant::capacity_grants(&resolved_capacity);
        if advertised != temps_core::docker_socket_grant::capacity_grants(&node.capacity) {
            let undeclared = undeclared_advertisements(
                temps_core::docker_socket_grant::process_grant(),
                &advertised,
            );
            if !undeclared.is_empty() {
                tracing::warn!(
                    node_id,
                    node_name = %node.name,
                    slugs = %undeclared.join(", "),
                    env = temps_core::docker_socket_grant::DOCKER_SOCKET_PROJECTS_ENV,
                    "Node advertises host Docker access for project(s) this control plane does \
                     not declare; the advertisement is ignored for scheduling. Set {} on the \
                     control plane too if this is intended — otherwise the node is \
                     misconfigured, or reporting slugs nobody configured",
                    temps_core::docker_socket_grant::DOCKER_SOCKET_PROJECTS_ENV
                );
            }
        }
        temps_host_policy::HostPolicyAdvertisement::carry_recorded(
            &mut resolved_capacity,
            &node.capacity,
        );
        let host_policy_change =
            host_policy_change(node_id, &node.name, &node.capacity, &resolved_capacity);
        active.capacity = Set(resolved_capacity);
        // Only a node that was "offline" (reconnecting) changes status here, and
        // `write_heartbeat` decides to what. Managed states like "draining" and
        // "drained" are preserved.
        let recovering = node.status == "offline";
        // The outage is over: re-arm failover for the next one.
        if node.failover_at.is_some() {
            active.failover_at = Set(None);
        }
        // Same rule as registration: absent means "not reported", not "unset".
        let mut architecture_change = None;
        if let Some(architecture) = request.architecture {
            if node.architecture.as_deref() != Some(architecture.as_str()) {
                tracing::info!(
                    node_id,
                    node_name = %node.name,
                    previous = ?node.architecture,
                    architecture = %architecture,
                    "Node container platform recorded"
                );
                architecture_change = Some(ArchitectureChange {
                    node_id,
                    node_name: node.name.clone(),
                    from: node.architecture.clone(),
                    to: architecture.clone(),
                });
            }
            active.architecture = Set(Some(architecture));
        }
        // Same rule as architecture: absent means "not reported this beat",
        // not "resolver is down" — an older agent binary, or a heartbeat
        // that raced ahead of the agent's own network-sync loop, must not
        // wipe out the last known resolver state.
        if let Some(dns) = request.dns_resolver {
            active.dns_resolver_running = Set(Some(dns.running));
            active.dns_resolver_tasks_alive = Set(Some(dns.tasks_alive));
            // A resolver that just self-healed after a crash is `running`
            // but hasn't completed its first sync yet, so this heartbeat's
            // `last_sync_success_at` is `None` even though the DB already
            // holds a good prior timestamp. Only overwrite when there's a
            // real newer timestamp, or when the resolver isn't running at
            // all (in which case the old timestamp is genuinely stale) —
            // never regress a known-good sync time to NULL just because
            // the resolver is mid-recovery, which downstream consumers
            // (the CLI's health classifier) would misread as "healthy".
            if dns.last_sync_success_at.is_some() || !dns.running {
                active.dns_resolver_last_sync_at = Set(dns.last_sync_success_at);
            }
            active.dns_resolver_consecutive_failures = Set(dns.consecutive_sync_failures);
            // Defensive clamp on top of the agent's own truncation
            // (`temps_node_dns::sync_client::truncate_reason`) — an
            // older or buggy agent binary shouldn't be able to write an
            // unbounded string into this column just because it skipped
            // that step.
            active.dns_resolver_last_error =
                Set(dns.last_sync_error.map(|e| truncate_dns_error(&e)));
            active.dns_resolver_record_count = Set(Some(dns.record_count));
        }
        if let Some(deployments) = request.deployments_without_resolver {
            active.deployments_without_resolver =
                Set(Some(serde_json::json!(bounded_deployment_ids(deployments))));
        }
        if let Some(ingress) = request.public_ingress {
            active.public_ingress_running = Set(Some(ingress.running));
            active.public_ingress_last_error = Set(ingress
                .last_error
                .map(|error| error.chars().take(1000).collect()));
            active.public_ingress_certificate_count = Set(Some(ingress.certificate_count));
            active.public_ingress_route_count = Set(Some(ingress.route_count));
            active.public_ingress_unsupported_route_count =
                Set(Some(ingress.unsupported_route_count));
            active.public_ingress_unsupported_reasons =
                Set(serde_json::json!(ingress.unsupported_reasons));
        }
        if let Some(vni) = request.overlay_vxlan_vni {
            // Validated by the handler: 1..=2^24-1 fits an i32.
            active.overlay_vxlan_vni = Set(i32::try_from(vni).ok());
        }
        // ADR 062: an old agent's overlay is on 42, whatever it says.
        let predates_network_id = match (&request.overlay, request.overlay_vxlan_vni) {
            (Some(_), None) => {
                let cluster_vni = temps_entities::network_config::Entity::find_by_id(1)
                    .one(self.db.as_ref())
                    .await?
                    .and_then(|cfg| u32::try_from(cfg.vxlan_vni).ok())
                    .unwrap_or(temps_network::DEFAULT_VXLAN_VNI);
                overlay_predates_network_id(None, cluster_vni)
            }
            _ => None,
        };
        // ADR 056: same "absent means not reported" rule.
        let mut ready_cidr = None;
        if let Some(reason) = predates_network_id {
            if node.overlay_last_error.as_deref() != Some(reason.as_str()) {
                tracing::warn!(
                    node_id,
                    node_name = %node.name,
                    "node's agent runs the overlay on network ID 42, not this cluster's; \
                     it needs an upgrade"
                );
            }
            // Its bridge still runs on the allocation: that stays recorded
            // as in use, so a pool change does not move it.
            if let Some(overlay) = &request.overlay {
                if overlay.ready {
                    ready_cidr = overlay.compute_cidr.map(|cidr| cidr.to_string());
                }
            }
            active.overlay_status = Set(Some(OVERLAY_UNAVAILABLE.to_string()));
            active.overlay_last_error = Set(Some(reason));
        } else if let Some(overlay) = request.overlay {
            if overlay.ready {
                active.overlay_status = Set(Some(OVERLAY_READY.to_string()));
                active.overlay_last_error = Set(None);
                ready_cidr = overlay.compute_cidr.map(|cidr| cidr.to_string());
            } else {
                active.overlay_status = Set(Some(OVERLAY_UNAVAILABLE.to_string()));
                active.overlay_last_error = Set(overlay
                    .last_error
                    .map(|error| error.chars().take(OVERLAY_ERROR_MAX_CHARS).collect()));
            }
        }
        let mut occupied_changed = false;
        if let Some(ranges) = request.occupied_ranges {
            let value = serde_json::to_value(temps_network::occupied::normalize(ranges)).map_err(
                |error| NodeError::Validation {
                    message: format!("occupied_ranges: {error}"),
                },
            )?;
            occupied_changed = node.occupied_ranges.as_ref() != Some(&value);
            active.occupied_ranges = Set(Some(value));
        }
        let mut label_request = None;
        let mut labels_pending = false;
        let mut labels_refused = None;
        if request.labels.is_none() && ready_cidr.is_none() {
            write_heartbeat(self.db.as_ref(), node_id, active, recovering).await?;
        } else {
            // One transaction: a request the caller audits is never stored by
            // a heartbeat that then fails.
            let txn = self.db.begin().await?;
            if let Some(labels) = request.labels {
                use super::node_label_changes::{label_report, LabelReport};
                // Compared under the row's lock, so an approval or an
                // overlapping heartbeat is never undone by an older read.
                let stored = nodes::Entity::find_by_id(node_id)
                    .lock_exclusive()
                    .one(&txn)
                    .await?
                    .ok_or(NodeError::NotFoundById { node_id })?;
                let waiting =
                    match label_report(&stored.labels, stored.reported_labels.as_ref(), &labels) {
                        LabelReport::Current => None,
                        LabelReport::Waiting => Some(labels),
                        LabelReport::Requested(changes) => {
                            label_request = Some(changes);
                            Some(labels)
                        }
                        LabelReport::Refused(reason) => {
                            tracing::warn!(
                                node_id,
                                node_name = %stored.name,
                                %reason,
                                "ignoring the labels a node reports"
                            );
                            labels_refused = Some(reason);
                            None
                        }
                    };
                labels_pending = waiting.is_some();
                if stored.reported_labels != waiting {
                    active.reported_labels = Set(waiting);
                }
            }
            write_heartbeat(&txn, node_id, active, recovering).await?;
            if let Some(cidr) = ready_cidr {
                // The ready status and the subnet it was reported on commit
                // together: a pool change that saw "ready" without the applied
                // subnet would treat a running overlay as never applied and move
                // it.
                //
                // Only while it is still this node's allocation: a pool change or
                // a remediation may have re-assigned it after this agent applied
                // it. Recording the old subnet as ready then would let the next
                // pool change treat the new one as free. The update above holds
                // this row locked until commit, and the pool change locks it too,
                // so the two cannot interleave.
                nodes::Entity::update_many()
                    .col_expr(
                        nodes::Column::OverlayReadyCidr,
                        sea_orm::sea_query::Expr::value(Some(cidr.clone())),
                    )
                    .filter(nodes::Column::Id.eq(node_id))
                    .filter(nodes::Column::ComputeCidr.eq(cidr))
                    .exec(&txn)
                    .await?;
            }
            txn.commit().await?;
        }
        if occupied_changed {
            self.remediate_overlay_allocation(node_id).await;
        }
        Ok(HeartbeatChanges {
            architecture: architecture_change,
            host_policy: host_policy_change,
            label_request,
            labels_pending,
            labels_refused,
            compute_cidr,
        })
    }

    /// Remember that the audit log is about to hold `advertisement` for this
    /// node. Called before the event is written: if the event is stored and
    /// [`Self::mark_host_policy_recorded`] then fails, this is what tells a
    /// later heartbeat that the audit log ends with `advertisement`, so a
    /// node that went back to the recorded policy is still a change.
    pub async fn mark_host_policy_recording(
        &self,
        node_id: i32,
        advertisement: &temps_host_policy::HostPolicyAdvertisement,
    ) -> Result<(), NodeError> {
        // Only this key: a heartbeat may have replaced the rest meanwhile.
        nodes::Entity::update_many()
            .col_expr(
                nodes::Column::Capacity,
                Expr::cust_with_values(
                    "capacity || jsonb_build_object($1::text, $2::jsonb)",
                    [
                        sea_orm::Value::from(temps_host_policy::NODE_RECORDING_CAPACITY_KEY),
                        sea_orm::Value::from(serde_json::json!(advertisement)),
                    ],
                ),
            )
            .filter(nodes::Column::Id.eq(node_id))
            .exec(self.db.as_ref())
            .await?;
        Ok(())
    }

    /// Remember that the audit log now holds `advertisement` for this node,
    /// so later heartbeats are compared with it. Called only once the event
    /// is stored: until then every heartbeat reports the change again, and a
    /// failed or interrupted write is retried rather than lost.
    pub async fn mark_host_policy_recorded(
        &self,
        node_id: i32,
        advertisement: &temps_host_policy::HostPolicyAdvertisement,
    ) -> Result<(), NodeError> {
        // Only these keys: a heartbeat may have replaced the rest meanwhile.
        // The recorded one is the last again, so the one being recorded
        // goes. No `ARRAY[..]` here: sea-query reads brackets as a quoted
        // name and leaves a placeholder inside them unbound.
        nodes::Entity::update_many()
            .col_expr(
                nodes::Column::Capacity,
                Expr::cust_with_values(
                    "(capacity - $3::text) || jsonb_build_object($1::text, $2::jsonb)",
                    [
                        sea_orm::Value::from(temps_host_policy::NODE_RECORDED_CAPACITY_KEY),
                        sea_orm::Value::from(serde_json::json!(advertisement)),
                        sea_orm::Value::from(temps_host_policy::NODE_RECORDING_CAPACITY_KEY),
                    ],
                ),
            )
            .filter(nodes::Column::Id.eq(node_id))
            .exec(self.db.as_ref())
            .await?;
        Ok(())
    }

    /// Give a node the labels it asks for. `labels` is what the operator
    /// approved: a node that asks for anything else by now is refused, so what
    /// is approved is what was shown.
    pub async fn approve_labels(
        &self,
        node_id: i32,
        labels: &serde_json::Value,
    ) -> Result<ApprovedLabels, NodeError> {
        let txn = self.db.begin().await?;
        let node = nodes::Entity::find_by_id(node_id)
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or(NodeError::NotFoundById { node_id })?;
        if node.reported_labels.as_ref() != Some(labels) {
            return Err(NodeError::LabelRequestChanged {
                node_id,
                node_name: node.name,
            });
        }
        let changes = super::node_label_changes::node_label_changes(&node.labels, labels);
        let mut active: nodes::ActiveModel = node.into();
        active.labels = Set(labels.clone());
        active.reported_labels = Set(None);
        let node = active.update(&txn).await?;
        txn.commit().await?;
        tracing::info!(
            node_id,
            node_name = %node.name,
            changes = changes.changes.len() + changes.omitted,
            "Node labels approved"
        );
        Ok(ApprovedLabels { node, changes })
    }

    /// Store a node's occupied ranges reported at registration (ADR 056).
    pub async fn record_occupied_ranges(
        &self,
        node_id: i32,
        ranges: Vec<temps_network::occupied::OccupiedRange>,
    ) -> Result<(), NodeError> {
        let value =
            serde_json::to_value(temps_network::occupied::normalize(ranges)).map_err(|error| {
                NodeError::Validation {
                    message: format!("occupied_ranges: {error}"),
                }
            })?;
        nodes::Entity::update_many()
            .col_expr(
                nodes::Column::OccupiedRanges,
                sea_orm::sea_query::Expr::value(Some(value)),
            )
            .filter(nodes::Column::Id.eq(node_id))
            .exec(self.db.as_ref())
            .await?;
        Ok(())
    }

    /// Auto-remediation (ADR 056): move a node's never-applied allocation off
    /// its own occupied ranges. Best effort; a failure is logged, and the
    /// node keeps reporting the collision with its fixes.
    pub async fn remediate_overlay_allocation(&self, node_id: i32) {
        let allocator = temps_network::allocator::PostgresAllocator::new(self.db.clone());
        match allocator.remediate_unapplied_collision(node_id).await {
            Ok(Some(moved)) => tracing::info!(
                node_id,
                node_name = %moved.node_name,
                from = %moved.from,
                to = %moved.to,
                "moved the node's overlay allocation off a network it already uses; it applies \
                 the new one on its next network poll"
            ),
            Ok(None) => {}
            Err(error) => tracing::warn!(
                node_id,
                %error,
                "could not check the node's overlay allocation against its occupied ranges; \
                 will retry when it reports them again"
            ),
        }
    }

    /// Get a node by its ID.
    pub async fn get_by_id(&self, node_id: i32) -> Result<nodes::Model, NodeError> {
        nodes::Entity::find_by_id(node_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(NodeError::NotFoundById { node_id })
    }

    /// A worker's effective build limits, and whether they are the defaults
    /// (nothing stored for the node). The control plane has none.
    pub async fn get_build_limits(&self, node_id: i32) -> Result<NodeBuildLimits, NodeError> {
        if node_id == temps_core::CONTROL_PLANE_NODE_ID {
            return Err(NodeError::ControlPlaneHasNoBuildLimits { node_id });
        }
        let node = self.get_by_id(node_id).await?;
        if node.role != "worker" {
            return Err(NodeError::Validation {
                message: format!(
                    "Node {node_id} is not a worker (role '{}'); build limits apply to workers",
                    node.role
                ),
            });
        }
        let revision = build_limits_revision(node.build_limits.as_ref());
        match node.build_limits {
            None => Ok(NodeBuildLimits {
                limits: temps_deployer::build_protocol::BuildLimits::default(),
                is_default: true,
                revision,
            }),
            Some(value) => {
                // The stored object also carries `_version`, which the
                // limits ignore.
                let limits: temps_deployer::build_protocol::BuildLimits =
                    serde_json::from_value(value).map_err(|error| {
                        NodeError::InvalidStoredBuildLimits {
                            node_id,
                            reason: error.to_string(),
                        }
                    })?;
                Ok(NodeBuildLimits {
                    limits,
                    is_default: false,
                    revision,
                })
            }
        }
    }

    /// Save a worker's build limits and return their new revision.
    ///
    /// With `expected_revision`, the save happens only while the stored
    /// limits still have that revision (what the caller read), checked in the
    /// same statement that writes; otherwise it is refused with
    /// [`NodeError::StaleRevision`] and nothing changes. Without one the save
    /// is unconditional, as it was before revisions existed.
    pub async fn set_build_limits(
        &self,
        node_id: i32,
        limits: temps_deployer::build_protocol::BuildLimits,
        expected_revision: Option<&str>,
    ) -> Result<String, NodeError> {
        if node_id == temps_core::CONTROL_PLANE_NODE_ID {
            return Err(NodeError::ControlPlaneHasNoBuildLimits { node_id });
        }
        limits
            .validate()
            .map_err(|message| NodeError::Validation { message })?;
        let node = self.get_by_id(node_id).await?;
        if node.role != "worker" {
            return Err(NodeError::Validation {
                message: format!("Node {node_id} is not a worker"),
            });
        }
        let value = serde_json::to_value(limits).map_err(|error| NodeError::Validation {
            message: error.to_string(),
        })?;
        // Increment under the same row lock as the settings write: concurrent
        // saves must never publish the same revision for different limits.
        // The precondition is in the same statement, so no save can land
        // between the check and the write.
        let saved = self
            .db
            .query_one(sea_orm::Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "UPDATE nodes SET build_limits = jsonb_set($2::jsonb, '{_version}', to_jsonb(COALESCE((build_limits->>'_version')::bigint, 0) + 1)) \
                 WHERE id = $1 AND role = 'worker' \
                   AND ($3::text IS NULL OR COALESCE(build_limits->>'_version', '0') = $3::text) \
                 RETURNING build_limits->>'_version' AS revision",
                vec![
                    node_id.into(),
                    value.into(),
                    expected_revision.map(str::to_string).into(),
                ],
            ))
            .await?;
        if let Some(row) = saved {
            return Ok(row.try_get::<String>("", "revision")?);
        }
        // Nothing was written: the node is gone, or the precondition failed.
        let node = nodes::Entity::find_by_id(node_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(NodeError::NotFoundById { node_id })?;
        let current = build_limits_revision(node.build_limits.as_ref());
        temps_core::revision::check_expected_revision(
            || format!("Build limits of node {node_id}"),
            expected_revision,
            &current,
        )?;
        Err(NodeError::NotFoundById { node_id })
    }

    pub async fn set_public_ingress_enabled(
        &self,
        node_id: i32,
        enabled: bool,
    ) -> Result<nodes::Model, NodeError> {
        Self::set_public_ingress_enabled_in(self.db.as_ref(), node_id, enabled).await
    }

    /// [`Self::set_public_ingress_enabled`] on `db`, which may be a
    /// transaction. The node row is locked, so concurrent changes to one
    /// node's ingress apply one after the other.
    pub(crate) async fn set_public_ingress_enabled_in<C: ConnectionTrait>(
        db: &C,
        node_id: i32,
        enabled: bool,
    ) -> Result<nodes::Model, NodeError> {
        let node = nodes::Entity::find_by_id(node_id)
            .lock_exclusive()
            .one(db)
            .await?
            .ok_or(NodeError::NotFoundById { node_id })?;
        if node.role != "worker" {
            return Err(NodeError::Validation {
                message: format!(
                    "Node {} has role '{}'; public ingress is supported only on worker nodes",
                    node_id, node.role
                ),
            });
        }
        let mut active: nodes::ActiveModel = node.into();
        active.public_ingress_enabled = Set(enabled);
        if !enabled {
            active.public_ingress_running = Set(Some(false));
            active.public_ingress_last_error = Set(None);
            active.public_ingress_certificate_count = Set(Some(0));
            active.public_ingress_route_count = Set(Some(0));
            active.public_ingress_unsupported_route_count = Set(Some(0));
            active.public_ingress_unsupported_reasons = Set(serde_json::json!([]));
        }
        let updated = active.update(db).await?;
        // Inside a transaction Postgres delivers this at commit, after the
        // rest of the change is visible.
        db.execute_unprepared("SELECT pg_notify('route_table_changes', '')")
            .await?;
        Ok(updated)
    }

    /// Get a node by its name.
    pub async fn get_by_name(&self, name: &str) -> Result<nodes::Model, NodeError> {
        nodes::Entity::find()
            .filter(nodes::Column::Name.eq(name))
            .one(self.db.as_ref())
            .await?
            .ok_or(NodeError::NotFound {
                name: name.to_string(),
            })
    }

    /// List all nodes, ordered by name.
    pub async fn list_all(&self) -> Result<Vec<nodes::Model>, NodeError> {
        let nodes = nodes::Entity::find()
            .order_by_asc(nodes::Column::Name)
            .all(self.db.as_ref())
            .await?;
        Ok(nodes)
    }

    /// `(id, name)` of every node that advertises `project_slug` under
    /// `docker_socket_projects` in its heartbeat capacity (ADR 045).
    ///
    /// Selects only `id`, `name` and `capacity` — never the full `nodes` row
    /// (labels, token, address and timestamp columns), which this call
    /// discards entirely to answer "which of these grant this one slug".
    /// This runs on every placement of a project this control plane
    /// declares, so trimming what's fetched matters at fleet size even
    /// though the exact-match test itself still runs in Rust
    /// (`capacity_grants`), the same test `docker_socket_gate` used before
    /// this method existed. A `capacity->'docker_socket_projects' @>
    /// '["<slug>"]'` predicate evaluated by Postgres (as
    /// `ProjectService::docker_socket_capability` does for the read-only
    /// capability response) would remove the Rust-side filter entirely, but
    /// `Expr::cust_with_values` raw predicates are not mockable with
    /// `sea_orm::MockDatabase`, which this module's placement tests rely on
    /// throughout — left as a follow-up that also converts those tests to a
    /// real database.
    ///
    /// Decodes via a named `#[derive(FromQueryResult)]` struct rather than
    /// `.into_tuple()`. `MockDatabase` builds its rows from the *full*
    /// `nodes::Model` (all columns, in struct-declaration order) regardless
    /// of which columns `select_only()` asked for, and `.into_tuple()`
    /// decodes positionally — so against a mocked row it silently read
    /// whatever the model's 3rd declared field is (`token_hash`, a String)
    /// instead of `capacity`, rather than the 3 columns actually selected.
    /// A named struct resolves each field by column name instead, which
    /// gives the intended column against both `MockDatabase` and a real
    /// connection.
    pub async fn granting_node_ids_and_names(
        &self,
        project_slug: &str,
    ) -> Result<Vec<(i32, String)>, NodeError> {
        #[derive(sea_orm::FromQueryResult)]
        struct GrantingNode {
            id: i32,
            name: String,
            capacity: serde_json::Value,
        }

        let rows: Vec<GrantingNode> = nodes::Entity::find()
            .select_only()
            .column(nodes::Column::Id)
            .column(nodes::Column::Name)
            .column(nodes::Column::Capacity)
            .order_by_asc(nodes::Column::Name)
            .into_model::<GrantingNode>()
            .all(self.db.as_ref())
            .await?;
        Ok(rows
            .into_iter()
            .filter(|row| {
                temps_core::docker_socket_grant::capacity_grants(&row.capacity)
                    .iter()
                    .any(|slug| slug == project_slug)
            })
            .map(|row| (row.id, row.name))
            .collect())
    }

    /// Total DNS records currently registered in the cluster zone (ADR-024).
    /// Thin delegation to `temps_dns::DnsRegistry` — kept here so the
    /// `cluster_dns_status` handler goes through this service like it
    /// already does for `list_all`, rather than constructing the
    /// data-access-layer `DnsRegistry` type directly.
    pub async fn total_dns_record_count(&self) -> Result<i64, NodeError> {
        let dns_registry = temps_dns::DnsRegistry::new(self.db.clone());
        let count = dns_registry.total_record_count().await?;
        Ok(count)
    }

    /// Keep the DNS records of the cluster members on `node_id` true to the
    /// overlay addresses its containers hold now: move the members whose
    /// address changed, withdraw the records of members not running, and
    /// republish them once they run again (see
    /// `temps_dns::DnsRegistry::follow_member_addresses`). `observed` comes
    /// from the node's heartbeat; entries that are not addresses are dropped.
    ///
    /// Only addresses inside `compute_cidr`, the node's allocated overlay
    /// subnet, are followed ([`partition_by_compute_cidr`]), as for
    /// standalone services. A container reported with an address outside
    /// it is still running: its member keeps its record, neither moved nor
    /// withdrawn. A report with no address inside the subnet changes
    /// nothing.
    pub async fn follow_member_addresses(
        &self,
        node_id: i32,
        compute_cidr: Option<&str>,
        observed: Vec<(String, String)>,
    ) -> Result<temps_dns::MemberFollow, NodeError> {
        let (observed, unverified) =
            partition_by_compute_cidr(node_id, compute_cidr, parse_observed_addresses(&observed));
        let dns_registry = temps_dns::DnsRegistry::new(self.db.clone());
        Ok(dns_registry
            .follow_member_addresses_with_unverified(Some(node_id), &observed, &unverified)
            .await?)
    }

    /// Internal DNS names refused because another owner holds them
    /// (ADR-055 §10), oldest first.
    pub async fn dns_name_conflicts(
        &self,
    ) -> Result<Vec<temps_entities::dns_name_conflicts::Model>, NodeError> {
        let dns_registry = temps_dns::DnsRegistry::new(self.db.clone());
        Ok(dns_registry.list_name_conflicts().await?)
    }

    /// List only active nodes (heartbeat within the threshold).
    pub async fn list_active(
        &self,
        heartbeat_threshold_secs: i64,
    ) -> Result<Vec<nodes::Model>, NodeError> {
        let cutoff = chrono::Utc::now() - chrono::Duration::seconds(heartbeat_threshold_secs);

        let nodes = nodes::Entity::find()
            .filter(nodes::Column::Status.eq("active"))
            .filter(nodes::Column::LastHeartbeat.gte(cutoff))
            .order_by_asc(nodes::Column::Name)
            .all(self.db.as_ref())
            .await?;

        Ok(nodes)
    }

    /// How many deployment replicas each node runs (or is starting), keyed by
    /// node id with the control plane as [`temps_core::CONTROL_PLANE_NODE_ID`]
    /// (its containers have no node). The same containers the workload
    /// plane counts as committed to a node: not deleted, and not exited,
    /// stopped, failed or cancelled. One grouped query.
    pub async fn running_replica_counts(
        &self,
    ) -> Result<std::collections::HashMap<i32, u32>, NodeError> {
        use sea_orm::FromQueryResult;

        #[derive(FromQueryResult)]
        struct NodeReplicas {
            node_id: i32,
            replicas: i64,
        }

        let rows = NodeReplicas::find_by_statement(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT COALESCE(node_id, 0) AS node_id, COUNT(*) AS replicas \
               FROM deployment_containers \
              WHERE deleted_at IS NULL \
                AND (status IS NULL OR status NOT IN ('exited', 'stopped', 'failed', 'cancelled')) \
              GROUP BY 1",
        ))
        .all(self.db.as_ref())
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| (row.node_id, u32::try_from(row.replicas).unwrap_or(u32::MAX)))
            .collect())
    }

    /// Mark a node as offline.
    pub async fn mark_offline(&self, node_id: i32) -> Result<(), NodeError> {
        let node = nodes::Entity::find_by_id(node_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(NodeError::NotFoundById { node_id })?;

        let mut active: nodes::ActiveModel = node.into();
        active.status = Set("offline".to_string());
        // A new outage starts unfailed-over, whatever an earlier one left
        // behind. `failover_at` must never outlive the outage it was stamped for,
        // or it would exclude this one from `list_due_for_failover`.
        active.failover_at = Set(None);
        active.update(self.db.as_ref()).await?;

        tracing::warn!(node_id = node_id, "Node marked as offline");

        Ok(())
    }

    /// Record that an offline node's failover is durably queued, so the health
    /// loop stops retrying it for this outage. Cleared by the next heartbeat.
    /// Call only after every affected workload was handled.
    ///
    /// `observed` is the node row the failover pass was started from. The stamp
    /// is a single conditional UPDATE tied to that outage: it only lands if the
    /// node is still offline, still unstamped, and its `last_heartbeat` is the
    /// one the pass saw. A heartbeat that arrived while the pass was running
    /// (node recovered) changes all of that, so the UPDATE matches no row
    /// instead of stamping a node that is active again — which would otherwise
    /// suppress failover for its next outage.
    ///
    /// Returns `false` when the node was not stamped because it no longer
    /// matches the outage the pass ran for.
    pub async fn mark_failed_over(&self, observed: &nodes::Model) -> Result<bool, NodeError> {
        let same_heartbeat = match observed.last_heartbeat {
            Some(last_heartbeat) => nodes::Column::LastHeartbeat.eq(last_heartbeat),
            None => nodes::Column::LastHeartbeat.is_null(),
        };

        let result = nodes::Entity::update_many()
            .col_expr(
                nodes::Column::FailoverAt,
                sea_orm::sea_query::Expr::value(Some(chrono::Utc::now())),
            )
            .col_expr(
                nodes::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(chrono::Utc::now()),
            )
            .filter(nodes::Column::Id.eq(observed.id))
            .filter(nodes::Column::Status.eq("offline"))
            .filter(nodes::Column::FailoverAt.is_null())
            .filter(same_heartbeat)
            .exec(self.db.as_ref())
            .await?;

        Ok(result.rows_affected == 1)
    }

    /// Offline nodes whose last heartbeat is older than `failover_after_secs`
    /// and whose workloads have not been failed over yet for this outage.
    ///
    /// Silence is only counted from `watching_since`, when the control plane
    /// started (or resumed) watching heartbeats: while it was down it could
    /// not record any, so a node is never due before the grace period has
    /// passed since then, however old its last recorded heartbeat is.
    pub async fn list_due_for_failover(
        &self,
        failover_after_secs: i64,
        watching_since: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<nodes::Model>, NodeError> {
        let cutoff = chrono::Utc::now() - chrono::Duration::seconds(failover_after_secs);
        if watching_since >= cutoff {
            return Ok(Vec::new());
        }

        let nodes = nodes::Entity::find()
            .filter(nodes::Column::Status.eq("offline"))
            .filter(nodes::Column::FailoverAt.is_null())
            .filter(
                nodes::Column::LastHeartbeat
                    .lt(cutoff)
                    .or(nodes::Column::LastHeartbeat.is_null()),
            )
            .all(self.db.as_ref())
            .await?;

        Ok(nodes)
    }

    /// Mark a node as draining (no new deployments, existing continue).
    pub async fn mark_draining(&self, node_id: i32) -> Result<(), NodeError> {
        let node = nodes::Entity::find_by_id(node_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(NodeError::NotFoundById { node_id })?;

        let mut active: nodes::ActiveModel = node.into();
        active.status = Set("draining".to_string());
        active.drain_requested_at = Set(Some(chrono::Utc::now()));
        active.update(self.db.as_ref()).await?;

        tracing::info!(node_id = node_id, "Node marked as draining");

        Ok(())
    }

    /// Stop placing work on an active node that is about to be removed in
    /// one step (an empty node needs no drain first). Only an `active` node
    /// changes, in one conditional update, so a node an operator is
    /// draining, or one that went offline meanwhile, is left as it is.
    /// Returns whether this call moved it to `draining`; only then should
    /// [`Self::restore_after_failed_removal`] put it back.
    pub async fn cordon_for_removal(&self, node_id: i32) -> Result<bool, NodeError> {
        let result = nodes::Entity::update_many()
            .col_expr(nodes::Column::Status, Expr::value("draining"))
            .col_expr(
                nodes::Column::DrainRequestedAt,
                Expr::value(chrono::Utc::now()),
            )
            .filter(nodes::Column::Id.eq(node_id))
            .filter(nodes::Column::Status.eq("active"))
            .exec(self.db.as_ref())
            .await?;
        let cordoned = result.rows_affected == 1;
        if cordoned {
            tracing::info!(node_id, "Node marked as draining for its removal");
        }
        Ok(cordoned)
    }

    /// Undo [`Self::cordon_for_removal`] after the removal did not happen, the way
    /// undrain does: the node is active again (a drain that finished on its own counts
    /// as ours: nothing was on it). One that went offline meanwhile stays offline, but
    /// loses the marker, or its next heartbeat would recover it into a drain nobody
    /// asked for.
    pub async fn restore_after_failed_removal(&self, node_id: i32) -> Result<(), NodeError> {
        undrain_statement(node_id).exec(self.db.as_ref()).await?;
        tracing::info!(node_id, "Node removal did not happen; cordon lifted");
        Ok(())
    }

    /// Reactivate a drained or draining node so it can accept new deployments again.
    /// Only nodes in "draining" or "drained" status can be undrained, or one that
    /// went offline while draining: that one just stops being drained, and stays
    /// offline until it sends a heartbeat.
    pub async fn mark_active(&self, node_id: i32) -> Result<nodes::Model, NodeError> {
        // One statement, deciding from the row as it is at this write: a heartbeat can
        // bring an offline node back into its drain at any moment, and a decision from
        // an earlier read would then cancel the drain but leave the node "draining".
        let undrained = undrain_statement(node_id)
            .exec_with_returning(self.db.as_ref())
            .await?;

        if let Some(node) = undrained.into_iter().next() {
            tracing::info!(node_id, status = %node.status, "Node undrained");
            return Ok(node);
        }

        let node = nodes::Entity::find_by_id(node_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(NodeError::NotFoundById { node_id })?;
        Err(NodeError::Validation {
            message: format!(
                "Cannot undrain node {}: current status is '{}', expected 'draining' or 'drained'",
                node_id, node.status
            ),
        })
    }

    /// Replicas a drain or failover took off this node with nowhere else to go,
    /// not restored yet: what the deployments there are short of.
    pub async fn replicas_awaiting_restore(&self, node_id: i32) -> Result<u64, NodeError> {
        Ok(deployment_containers::Entity::find()
            .filter(deployment_containers::Column::NodeId.eq(node_id))
            .filter(deployment_containers::Column::Status.is_in([
                CONTAINER_STATUS_FAILED_OVER,
                CONTAINER_STATUS_FAILED_OVER_RECOVERING,
            ]))
            .count(self.db.as_ref())
            .await?)
    }

    /// Check if a draining node has completed its drain (no remaining containers).
    /// If complete, transitions the node status from "draining" to "drained".
    /// Returns `true` if the drain is now complete.
    pub async fn check_drain_complete(&self, node_id: i32) -> Result<bool, NodeError> {
        let node = nodes::Entity::find_by_id(node_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(NodeError::NotFoundById { node_id })?;

        if node.status != "draining" {
            return Ok(node.status == "drained");
        }

        let containers = self.list_containers_for_node(node_id).await?;

        if containers.is_empty() {
            // Only from "draining": undrain or an outage may have moved it on while
            // this was looking, and undoing either would strand the node.
            let moved = nodes::Entity::update_many()
                .col_expr(nodes::Column::Status, Expr::value("drained"))
                .filter(nodes::Column::Id.eq(node_id))
                .filter(nodes::Column::Status.eq("draining"))
                .exec(self.db.as_ref())
                .await?;
            if moved.rows_affected == 0 {
                tracing::debug!(node_id, "Node stopped draining before its drain completed");
                return Ok(false);
            }

            tracing::info!(
                node_id = node_id,
                "Node drain source cleanup complete — no containers remain, status set to drained"
            );
            return Ok(true);
        }

        tracing::debug!(
            node_id = node_id,
            remaining_containers = containers.len(),
            "Node drain in progress"
        );
        Ok(false)
    }

    /// Check all draining nodes for drain completion.
    /// Returns the list of node IDs that transitioned to "drained".
    pub async fn check_all_drains(&self) -> Result<Vec<i32>, NodeError> {
        let draining_nodes = nodes::Entity::find()
            .filter(nodes::Column::Status.eq("draining"))
            .all(self.db.as_ref())
            .await?;

        let mut completed = Vec::new();
        for node in draining_nodes {
            match self.check_drain_complete(node.id).await {
                Ok(true) => completed.push(node.id),
                Ok(false) => {}
                Err(e) => {
                    tracing::error!(node_id = node.id, "Failed to check drain completion: {}", e);
                }
            }
        }

        if !completed.is_empty() {
            tracing::info!(
                count = completed.len(),
                "Drain check: {} node(s) completed drain",
                completed.len()
            );
        }

        Ok(completed)
    }

    /// Remove a node from the cluster.
    ///
    /// Refused while the node hosts live sandboxes (ADR-048): the
    /// `sandboxes.node_id` FK is `ON DELETE SET NULL`, so deleting the row
    /// would silently re-home those sandboxes to the control plane, where no
    /// container exists for them. Refused for the same reason while it hosts
    /// a managed service or a cluster member
    /// ([`NodeError::HostsManagedServices`]).
    ///
    /// The node's internal DNS records are deleted in the same transaction,
    /// so resolvers stop answering with its addresses as soon as it is gone.
    ///
    /// Its ID is taken out of every environment's and project's
    /// `target_nodes` in the same transaction, and the changed placements are
    /// returned: node IDs are never reused (a rejoining machine gets a new
    /// one), so a stale ID would silently stop targeting anything. A
    /// placement that names only this node is refused instead
    /// ([`NodeError::OnlyPlacementTarget`]): emptying it would turn a pinned
    /// environment into one that runs on any node.
    pub async fn remove(&self, node_id: i32) -> Result<NodeRemoval, NodeError> {
        self.remove_with(node_id, ServingContainers::Refuse).await
    }

    /// [`Self::remove`], choosing what happens to containers a deployment
    /// still serves from the node. With [`ServingContainers::RecordLost`] a
    /// node the control plane can no longer reach is removed anyway: those
    /// containers are recorded as orphaned like any other unconfirmed one,
    /// and [`NodeRemoval::lost_environments`] names the environments that
    /// now need a redeploy (ADR 057).
    pub async fn remove_with(
        &self,
        node_id: i32,
        serving_containers: ServingContainers,
    ) -> Result<NodeRemoval, NodeError> {
        let txn = self.db.begin().await?;

        // First, before any row lock: environment settings saves take the
        // same lock to validate and write `target_nodes`, so a save can never
        // commit this node's ID after the placements below were rewritten.
        temps_entities::deployment_config::lock_node_placements(&txn).await?;

        // Drop the node's DNS records first, under the DNS registry's
        // generation lock. A route reload republishes `service_endpoints`
        // rows carrying this `node_id`. If the node row were locked first,
        // the delete's ON DELETE SET NULL cascade and that publish would each
        // hold a lock the other needs, and Postgres would abort this removal
        // with a deadlock. Taking the generation lock first makes them queue.
        let removed_endpoints =
            temps_dns::DnsRegistry::delete_node_endpoints_in(&txn, node_id).await?;

        // Then lock the node row before counting sandboxes: a concurrent
        // sandbox insert takes a KEY SHARE lock on it through the
        // `sandboxes.node_id` foreign key, which conflicts with FOR UPDATE.
        // So either that sandbox is committed and counted below, or it waits
        // and then fails the foreign key once the node is gone — never
        // silently re-homed by ON DELETE SET NULL. This holds because sandbox
        // rows get `node_id` in their INSERT; a flow that set it later would
        // have to take the same lock.
        let locked = nodes::Entity::find_by_id(node_id)
            .lock_exclusive()
            .one(&txn)
            .await?;
        let Some(locked) = locked else {
            return Err(NodeError::NotFoundById { node_id });
        };
        let live_sandboxes = Self::live_sandbox_count_on(&txn, node_id).await?;
        if live_sandboxes > 0 {
            return Err(NodeError::HasLiveSandboxes {
                node_id,
                node_name: locked.name,
                count: live_sandboxes,
            });
        }
        // Same lock argument as sandboxes: a service or member insert takes a
        // KEY SHARE lock on the node row through its `node_id` foreign key,
        // so it is either committed and counted here, or fails afterwards.
        let services = Self::managed_services_on(&txn, node_id).await?;
        if !services.is_empty() {
            return Err(NodeError::HostsManagedServices {
                node_id,
                node_name: locked.name,
                services,
            });
        }
        // Checked again under the lock: a deployment may have placed a
        // container here since the caller looked. A container insert takes a
        // KEY SHARE lock on this row through `deployment_containers.node_id`,
        // so it is either committed and seen here, or waits and then fails
        // the foreign key once the node is gone. Never orphan a container a
        // deployment is using, unless the operator says the node is gone and
        // the row read under this lock agrees: a heartbeat that arrived since
        // the caller looked makes it reachable again.
        let serving = Self::serving_container_count_on(&txn, node_id).await?;
        let lost_environments = if serving == 0 {
            Vec::new()
        } else if serving_containers == ServingContainers::RecordLost
            && node_is_unreachable(&locked, chrono::Utc::now())
        {
            Self::serving_environments_on(&txn, node_id, serving).await?
        } else {
            return Err(NodeError::StillServing {
                node_id,
                node_name: locked.name,
                count: serving,
            });
        };
        let mut lost_environments = lost_environments;
        // A Compose stack's data stays on its home node even when nothing is
        // running there. `compose_placements.node_id` is ON DELETE RESTRICT;
        // this names the stacks instead of failing on the foreign key. A
        // stack moving away still runs here until its next deployment stops
        // it, and `vacate_node_id` has no foreign key, so that is checked too.
        // A deleted environment's stack was stopped when it was deleted, so
        // its placement is released rather than pinning the node forever.
        let compose_stacks =
            crate::services::compose_placement::placements_on_node(&txn, node_id).await?;
        let mut released = compose_stacks.deleted_environment_ids;
        if !compose_stacks.live.is_empty() {
            if serving_containers == ServingContainers::RecordLost
                && node_is_unreachable(&locked, chrono::Utc::now())
            {
                // The operator says the host is gone, and the stacks' volumes
                // with it. Holding the placement would leave a move off the
                // node unable to finish (its teardown can never reach the
                // node) and the node impossible to remove. Placements whose
                // data lived there are released; unfinished moves to this
                // node return to their source, retaining its data.
                for (placement, environment_name) in &compose_stacks.live {
                    // A pending destination never held this stack's data:
                    // release_placements_on_node restores its source home.
                    if placement.node_id != Some(node_id) || !placement.vacate_pending {
                        lost_environments.push(compose_stack_lost_note(
                            environment_name,
                            placement.environment_id,
                        ));
                    }
                    released.push(placement.environment_id);
                }
            } else {
                return Err(NodeError::HostsComposeStacks {
                    node_id,
                    node_name: locked.name,
                    count: compose_stacks.live.len(),
                    environment_ids: compose_stacks
                        .live
                        .iter()
                        .map(|(placement, _)| placement.environment_id.to_string())
                        .collect::<Vec<_>>()
                        .join(", "),
                });
            }
        }
        // A removal as gone stops once the node is back, even with nothing
        // serving from it and no stack data on it (those are refused above):
        // the row read under this lock is the one that counts (F-node-8: a
        // heartbeat may have arrived after its last cluster member was
        // retired).
        if serving_containers == ServingContainers::RecordLost
            && !node_is_unreachable(&locked, chrono::Utc::now())
        {
            return Err(NodeError::ReachableAgain {
                node_id,
                node_name: locked.name,
            });
        }
        crate::services::compose_placement::release_placements_on_node(&txn, node_id, &released)
            .await?;

        // Read and rewritten under the placement lock taken above: a settings
        // save that names this node either committed first and is rewritten
        // here, or waits and then validates against a node that is gone.
        let placements_updated = Self::remove_from_placements(&txn, node_id, &locked.name).await?;

        // `deployment_containers.node_id` is `ON DELETE SET NULL`, and NULL
        // means "the local Docker daemon". Any container not confirmed gone
        // would therefore be re-homed to this process, and a later project
        // deletion would try to remove it from a daemon that never had it.
        // Record it as orphaned on this node instead, so cleanup skips it and
        // anyone reading the row can see where it was left.
        let orphaned = deployment_containers::Entity::update_many()
            .col_expr(
                deployment_containers::Column::Status,
                Expr::value(CONTAINER_STATUS_ORPHANED),
            )
            .col_expr(
                deployment_containers::Column::DeletedAt,
                Expr::cust("COALESCE(deleted_at, now())"),
            )
            .col_expr(
                deployment_containers::Column::ErrorMessage,
                Expr::value(orphaned_container_note(&locked.name, node_id)),
            )
            .filter(deployment_containers::Column::NodeId.eq(node_id))
            .filter(Self::not_confirmed_gone())
            .exec(&txn)
            .await?
            .rows_affected;

        // `monitoring_alert_rules.node_id` has no foreign key (node 0, the
        // control plane, has no row), so nothing cascades. Node IDs are never
        // reused, which makes a leftover rule permanently dead weight: the
        // evaluator would query a series that can never receive another point.
        monitoring_alert_rules::Entity::delete_many()
            .filter(monitoring_alert_rules::Column::NodeId.eq(node_id))
            .exec(&txn)
            .await?;

        Self::remove_service_access_on(&txn, node_id).await?;
        Self::reanchor_clusters_off(&txn, node_id).await?;
        nodes::Entity::delete_by_id(node_id).exec(&txn).await?;
        txn.commit().await?;

        if orphaned > 0 {
            tracing::warn!(
                node_id = node_id,
                node_name = %locked.name,
                orphaned_containers = orphaned,
                "Node removed with containers Temps could not confirm were removed; recorded as orphaned"
            );
        }
        if !lost_environments.is_empty() {
            tracing::warn!(
                node_id = node_id,
                node_name = %locked.name,
                serving_containers = serving,
                environments = ?lost_environments,
                "Unreachable node removed while deployments still served from it; their \
                 containers there are recorded as orphaned and the environments need a redeploy"
            );
        }
        for placement in &placements_updated {
            tracing::info!(
                node_id = node_id,
                project_id = placement.project_id,
                environment_id = ?placement.environment_id,
                remaining_target_nodes = ?placement.target_nodes,
                "Removed node taken out of {placement}'s target nodes"
            );
        }
        tracing::info!(
            node_id = node_id,
            removed_dns_endpoints = removed_endpoints,
            placements_updated = placements_updated.len(),
            "Node removed from cluster"
        );

        Ok(NodeRemoval {
            placements_updated,
            lost_environments,
        })
    }

    /// The environments (of live projects) with containers serving from
    /// `node_id`, each as
    /// "environment 'E' of project 'P'", at most
    /// [`MAX_LISTED_SERVING_ENVIRONMENTS`] of them plus a line counting the
    /// containers not covered. For telling an operator what removing an
    /// unreachable node takes down.
    pub async fn serving_environments(&self, node_id: i32) -> Result<Vec<String>, NodeError> {
        let serving = Self::serving_container_count_on(self.db.as_ref(), node_id).await?;
        if serving == 0 {
            return Ok(Vec::new());
        }
        Self::serving_environments_on(self.db.as_ref(), node_id, serving).await
    }

    async fn serving_environments_on<C: sea_orm::ConnectionTrait>(
        db: &C,
        node_id: i32,
        serving: usize,
    ) -> Result<Vec<String>, NodeError> {
        let rows: Vec<(String, Option<String>, i32)> = Self::node_containers_query(node_id)
            .filter(Self::serving_condition())
            .join(JoinType::InnerJoin, deployments::Relation::Project.def())
            .filter(projects::Column::IsDeleted.eq(false))
            .select_only()
            .column_as(projects::Column::Name, "project_name")
            .column_as(environments::Column::Name, "environment_name")
            .column_as(deployments::Column::EnvironmentId, "environment_id")
            .distinct()
            .order_by_asc(projects::Column::Name)
            .order_by_asc(deployments::Column::EnvironmentId)
            .limit(MAX_LISTED_SERVING_ENVIRONMENTS + 1)
            .into_tuple()
            .all(db)
            .await?;
        let mut lines: Vec<String> = rows
            .iter()
            .take(MAX_LISTED_SERVING_ENVIRONMENTS as usize)
            .map(|(project, environment, environment_id)| match environment {
                Some(environment) => format!("environment '{environment}' of project '{project}'"),
                None => format!("environment {environment_id} of project '{project}'"),
            })
            .collect();
        if rows.len() as u64 > MAX_LISTED_SERVING_ENVIRONMENTS {
            lines.push(format!(
                "and more environments ({serving} serving container(s) in all)"
            ));
        }
        Ok(lines)
    }

    /// Environments (of live projects) and projects whose `target_nodes`
    /// names `node_id`. One query each; the environment query joins its
    /// project for the name.
    async fn placements_targeting<C: sea_orm::ConnectionTrait>(
        conn: &C,
        node_id: i32,
        lock_projects: bool,
    ) -> Result<Vec<(NodePlacementReference, PlacementRow)>, sea_orm::DbErr> {
        let names_node = |table: &str| {
            Expr::cust_with_values(
                format!("{table}.deployment_config -> 'targetNodes' @> jsonb_build_array($1::int)"),
                [node_id],
            )
        };
        let environments = environments::Entity::find()
            .find_also_related(projects::Entity)
            .filter(environments::Column::DeletedAt.is_null())
            .filter(projects::Column::IsDeleted.eq(false))
            .filter(names_node("environments"))
            .order_by_asc(environments::Column::Id)
            .all(conn)
            .await?;
        let mut project_query = projects::Entity::find()
            .filter(projects::Column::IsDeleted.eq(false))
            .filter(names_node("projects"))
            .order_by_asc(projects::Column::Id);
        // A removal rewrites the entire config; serialize with settings writers
        // before reading the JSON that will be merged and saved.
        if lock_projects {
            project_query = project_query.lock_exclusive();
        }
        let projects = project_query.all(conn).await?;

        let mut placements = Vec::with_capacity(environments.len() + projects.len());
        for (environment, project) in environments {
            let Some(project) = project else { continue };
            let target_nodes = environment
                .deployment_config
                .as_ref()
                .and_then(|config| config.target_nodes.clone())
                .unwrap_or_default();
            placements.push((
                NodePlacementReference {
                    project_id: project.id,
                    project_name: project.name,
                    environment_id: Some(environment.id),
                    environment_name: Some(environment.name.clone()),
                    target_nodes,
                },
                PlacementRow::Environment(Box::new(environment)),
            ));
        }
        for project in projects {
            let target_nodes = project
                .deployment_config
                .as_ref()
                .and_then(|config| config.target_nodes.clone())
                .unwrap_or_default();
            placements.push((
                NodePlacementReference {
                    project_id: project.id,
                    project_name: project.name.clone(),
                    environment_id: None,
                    environment_name: None,
                    target_nodes,
                },
                PlacementRow::Project(Box::new(project)),
            ));
        }
        Ok(placements)
    }

    /// Placements that name only `node_id`, which its removal would leave
    /// with no target. Checked before anything is removed from the node, and
    /// again under the lock in [`Self::remove`].
    pub async fn placements_pinned_only_to(
        &self,
        node_id: i32,
    ) -> Result<Vec<NodePlacementReference>, NodeError> {
        Ok(Self::placements_targeting(self.db.as_ref(), node_id, false)
            .await?
            .into_iter()
            .map(|(placement, _)| placement)
            .filter(|placement| remaining_targets(&placement.target_nodes, node_id).is_empty())
            .collect())
    }

    async fn remove_from_placements(
        txn: &sea_orm::DatabaseTransaction,
        node_id: i32,
        node_name: &str,
    ) -> Result<Vec<NodePlacementReference>, NodeError> {
        let placements = Self::placements_targeting(txn, node_id, true).await?;
        let only_target: Vec<NodePlacementReference> = placements
            .iter()
            .filter(|(placement, _)| remaining_targets(&placement.target_nodes, node_id).is_empty())
            .map(|(placement, _)| placement.clone())
            .collect();
        if !only_target.is_empty() {
            return Err(NodeError::OnlyPlacementTarget {
                node_id,
                node_name: node_name.to_string(),
                placements: only_target,
            });
        }

        let mut updated = Vec::with_capacity(placements.len());
        for (mut placement, row) in placements {
            let remaining = remaining_targets(&placement.target_nodes, node_id);
            match row {
                PlacementRow::Environment(environment) => {
                    let mut config = environment.deployment_config.clone().unwrap_or_default();
                    config.target_nodes = Some(remaining.clone());
                    let mut active: environments::ActiveModel = (*environment).into();
                    active.deployment_config = Set(Some(config));
                    active.updated_at = Set(chrono::Utc::now());
                    active.update(txn).await?;
                }
                PlacementRow::Project(project) => {
                    let mut config = project.deployment_config.clone().unwrap_or_default();
                    config.target_nodes = Some(remaining.clone());
                    let mut active: projects::ActiveModel = (*project).into();
                    active.deployment_config = Set(Some(config));
                    active.updated_at = Set(chrono::Utc::now());
                    active.update(txn).await?;
                }
            }
            placement.target_nodes = remaining;
            updated.push(placement);
        }
        Ok(updated)
    }

    /// Rows for containers that may still exist in Docker: anything not
    /// confirmed removed and not already recorded as orphaned.
    fn not_confirmed_gone() -> Condition {
        Condition::any()
            .add(deployment_containers::Column::Status.is_null())
            .add(
                deployment_containers::Column::Status
                    .is_not_in([CONTAINER_STATUS_REMOVED, CONTAINER_STATUS_ORPHANED]),
            )
    }

    /// Containers recorded on `node_id` that may still exist there (not
    /// confirmed removed, not already orphaned), joined to their deployment
    /// and that deployment's environment.
    fn node_containers_query(node_id: i32) -> sea_orm::Select<deployment_containers::Entity> {
        deployment_containers::Entity::find()
            .join(
                JoinType::InnerJoin,
                deployment_containers::Relation::Deployment.def(),
            )
            .join(JoinType::LeftJoin, deployments::Relation::Environment.def())
            .filter(deployment_containers::Column::NodeId.eq(node_id))
            .filter(Self::not_confirmed_gone())
    }

    /// A live row of the deployment its environment serves, of one still in
    /// progress, or of the rollout fallback: while another deployment of the
    /// environment is in progress, its newest successful one is what a failed
    /// readiness check restores the route to (see
    /// `find_last_successful_deployment` in `mark_deployment_complete`), so
    /// its containers are needed until the replacement finishes. Moving these
    /// is a drain's job; a node holding any cannot be removed. Never NULL, so
    /// its negation selects exactly the rest.
    fn serving_condition() -> Condition {
        let current_deployment = (
            environments::Entity,
            environments::Column::CurrentDeploymentId,
        );
        Condition::all()
            .add(deployment_containers::Column::DeletedAt.is_null())
            .add(
                Condition::any()
                    .add(
                        Condition::all()
                            .add(Expr::col(current_deployment).is_not_null())
                            .add(
                                Expr::col(current_deployment)
                                    .equals((deployments::Entity, deployments::Column::Id)),
                            ),
                    )
                    .add(deployments::Column::State.is_not_in(FINISHED_DEPLOYMENT_STATES))
                    .add(Self::rollout_fallback_condition()),
            )
    }

    /// The joined `deployments` row is the newest successful deployment of an
    /// environment that has another deployment in progress. "Newest" follows
    /// the rollback query's `ORDER BY finished_at DESC`, where Postgres sorts
    /// NULL first; rows that tie are all kept.
    fn rollout_fallback_condition() -> Condition {
        let in_progress = FINISHED_DEPLOYMENT_STATES
            .iter()
            .map(|state| format!("'{state}'"))
            .collect::<Vec<_>>()
            .join(", ");
        Condition::all()
            .add(deployments::Column::State.is_in(SUCCESSFUL_DEPLOYMENT_STATES))
            .add(Expr::cust(format!(
                "EXISTS (SELECT 1 FROM deployments AS rollout \
                 WHERE rollout.environment_id = deployments.environment_id \
                 AND rollout.id <> deployments.id \
                 AND rollout.state NOT IN ({in_progress}))"
            )))
            .add(Expr::cust(
                "NOT EXISTS (SELECT 1 FROM deployments AS newer \
                 WHERE newer.environment_id = deployments.environment_id \
                 AND newer.id <> deployments.id \
                 AND newer.state IN ('completed', 'deployed') \
                 AND deployments.finished_at IS NOT NULL \
                 AND (newer.finished_at IS NULL \
                      OR newer.finished_at > deployments.finished_at))",
            ))
    }

    /// How many containers on the node a deployment still uses: what a
    /// drain has to move before the node can be removed.
    pub async fn serving_container_count(&self, node_id: i32) -> Result<usize, NodeError> {
        Self::serving_container_count_on(self.db.as_ref(), node_id).await
    }

    /// [`Self::serving_container_count`] of every node that has any, in one
    /// grouped query (the node list shows it per row).
    pub async fn serving_container_counts(
        &self,
    ) -> Result<std::collections::HashMap<i32, usize>, NodeError> {
        let rows: Vec<(Option<i32>, i64)> = deployment_containers::Entity::find()
            .select_only()
            .column(deployment_containers::Column::NodeId)
            .column_as(
                Expr::col((
                    deployment_containers::Entity,
                    deployment_containers::Column::Id,
                ))
                .count(),
                "count",
            )
            .join(
                JoinType::InnerJoin,
                deployment_containers::Relation::Deployment.def(),
            )
            .join(JoinType::LeftJoin, deployments::Relation::Environment.def())
            .filter(deployment_containers::Column::NodeId.is_not_null())
            .filter(Self::not_confirmed_gone())
            .filter(Self::serving_condition())
            .group_by(deployment_containers::Column::NodeId)
            .into_tuple()
            .all(self.db.as_ref())
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|(node_id, count)| {
                node_id.map(|id| (id, usize::try_from(count).unwrap_or(usize::MAX)))
            })
            .collect())
    }

    /// [`Self::live_sandbox_count`] of every node that has any, in one
    /// grouped query.
    pub async fn live_sandbox_counts(
        &self,
    ) -> Result<std::collections::HashMap<i32, u64>, NodeError> {
        let rows: Vec<(Option<i32>, i64)> = sandboxes::Entity::find()
            .select_only()
            .column(sandboxes::Column::NodeId)
            .column_as(
                Expr::col((sandboxes::Entity, sandboxes::Column::Id)).count(),
                "count",
            )
            .filter(sandboxes::Column::NodeId.is_not_null())
            .filter(sandboxes::Column::Status.ne("destroyed"))
            .group_by(sandboxes::Column::NodeId)
            .into_tuple()
            .all(self.db.as_ref())
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|(node_id, count)| {
                node_id.map(|id| (id, u64::try_from(count).unwrap_or(0)))
            })
            .collect())
    }

    /// How many containers on the node a deployment still uses. One COUNT,
    /// whatever the node's history.
    async fn serving_container_count_on<C: sea_orm::ConnectionTrait>(
        db: &C,
        node_id: i32,
    ) -> Result<usize, NodeError> {
        let count = Self::node_containers_query(node_id)
            .filter(Self::serving_condition())
            .count(db)
            .await?;
        Ok(usize::try_from(count).unwrap_or(usize::MAX))
    }

    /// The next [`LEFTOVER_PAGE_SIZE`] containers on the node that no
    /// deployment needs but that may still exist, after `after_id`, with the
    /// project that owns each.
    async fn leftover_container_page(
        &self,
        node_id: i32,
        after_id: i32,
    ) -> Result<Vec<(deployment_containers::Model, i32)>, NodeError> {
        let rows = Self::node_containers_query(node_id)
            .filter(Self::serving_condition().not())
            .filter(deployment_containers::Column::Id.gt(after_id))
            .order_by_asc(deployment_containers::Column::Id)
            .limit(LEFTOVER_PAGE_SIZE)
            .select_also(deployments::Entity)
            .all(self.db.as_ref())
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|(container, deployment)| {
                deployment.map(|deployment| (container, deployment.project_id))
            })
            .collect())
    }

    /// Before a node is removed, remove the containers Temps left on it that
    /// no deployment needs, so nothing is lost track of once the node row is
    /// gone. Refuses with [`NodeError::StillServing`] while a current or
    /// in-progress deployment still has containers there.
    ///
    /// Each leftover is inspected on its own: Docker's "not found" is the
    /// only proof a container is gone (a listing can omit one it failed to
    /// inspect), and one that is there is removed after its labels confirm
    /// the owning project. Without an agent, every leftover is reported back
    /// unremoved. Rows are read a page at a time and results are handled as
    /// they arrive, so memory does not grow with the node's history.
    pub async fn remove_leftover_containers(
        &self,
        node: &nodes::Model,
        deployer: Option<&dyn temps_deployer::ContainerDeployer>,
    ) -> Result<LeftoverRemoval, NodeError> {
        self.remove_leftover_containers_with(node, deployer, ServingContainers::Refuse)
            .await
    }

    /// [`Self::remove_leftover_containers`]; with
    /// [`ServingContainers::RecordLost`] and an unreachable node, containers
    /// a deployment still serves from it do not refuse the cleanup. They are
    /// not leftovers either: they are left for [`Self::remove_with`] to
    /// record as orphaned.
    pub async fn remove_leftover_containers_with(
        &self,
        node: &nodes::Model,
        deployer: Option<&dyn temps_deployer::ContainerDeployer>,
        serving_containers: ServingContainers,
    ) -> Result<LeftoverRemoval, NodeError> {
        let serving = Self::serving_container_count_on(self.db.as_ref(), node.id).await?;
        let gone = serving_containers == ServingContainers::RecordLost
            && node_is_unreachable(node, chrono::Utc::now());
        if serving > 0 && !gone {
            return Err(NodeError::StillServing {
                node_id: node.id,
                node_name: node.name.clone(),
                count: serving,
            });
        }
        let mut outcome = LeftoverRemoval::default();
        match self
            .remove_leftover_pages(node, deployer, &mut outcome)
            .await
        {
            Ok(()) => {}
            // Containers may already have been removed: keep the counts.
            Err(error) => {
                return Err(NodeError::LeftoverCleanupInterrupted {
                    node_id: node.id,
                    node_name: node.name.clone(),
                    confirmed_gone: outcome.confirmed_gone,
                    unremoved_count: outcome.unremoved_count,
                    reason: error.to_string(),
                })
            }
        }
        if outcome.confirmed_gone > 0 {
            tracing::info!(
                node_id = node.id,
                confirmed_gone = outcome.confirmed_gone,
                "Removed or confirmed gone the leftover containers before removing node"
            );
        }
        Ok(outcome)
    }

    /// The paged part of [`Self::remove_leftover_containers`], recording into
    /// `outcome` as it goes so a failure still reports what was done.
    async fn remove_leftover_pages(
        &self,
        node: &nodes::Model,
        deployer: Option<&dyn temps_deployer::ContainerDeployer>,
        outcome: &mut LeftoverRemoval,
    ) -> Result<(), NodeError> {
        use futures::StreamExt;

        let mut after_id = 0;
        loop {
            let page = self.leftover_container_page(node.id, after_id).await?;
            let Some((last, _)) = page.last() else {
                break;
            };
            after_id = last.id;
            let last_page = (page.len() as u64) < LEFTOVER_PAGE_SIZE;
            let Some(deployer) = deployer else {
                for (container, project_id) in &page {
                    outcome.record_unremoved(describe_unremoved_container(
                        container,
                        *project_id,
                        "the node's agent cannot be reached",
                    ));
                }
                if last_page {
                    break;
                }
                continue;
            };
            let mut checks = futures::stream::iter(page)
                .map(|(container, project_id)| async move {
                    let result =
                        remove_owned_container(deployer, &container.container_id, project_id).await;
                    (container, project_id, result)
                })
                .buffer_unordered(LEFTOVER_REMOVAL_CONCURRENCY);
            while let Some((container, project_id, result)) = checks.next().await {
                match result {
                    Ok(()) => {
                        self.mark_container_removed(container.id).await?;
                        outcome.confirmed_gone += 1;
                    }
                    Err(error) => {
                        tracing::warn!(
                            node_id = node.id,
                            container_id = %container.container_id,
                            deployment_id = container.deployment_id,
                            "Could not remove leftover container before removing node: {}",
                            error
                        );
                        outcome.record_unremoved(describe_unremoved_container(
                            &container,
                            project_id,
                            &error.to_string(),
                        ));
                    }
                }
            }
            if last_page {
                break;
            }
        }
        Ok(())
    }

    pub async fn mark_container_removed(&self, container_row_id: i32) -> Result<(), NodeError> {
        deployment_containers::Entity::update_many()
            .col_expr(
                deployment_containers::Column::Status,
                Expr::value(CONTAINER_STATUS_REMOVED),
            )
            .col_expr(
                deployment_containers::Column::DeletedAt,
                Expr::cust("COALESCE(deleted_at, now())"),
            )
            .filter(deployment_containers::Column::Id.eq(container_row_id))
            .exec(self.db.as_ref())
            .await?;
        Ok(())
    }

    /// Sandboxes (any owner) that are not destroyed on this node (ADR-048).
    /// A node cannot be removed while this is non-zero.
    pub async fn live_sandbox_count(&self, node_id: i32) -> Result<u64, NodeError> {
        Self::live_sandbox_count_on(self.db.as_ref(), node_id).await
    }

    /// Managed services placed on `node_id`, or with a cluster member there,
    /// in id order. One query.
    /// Move the anchor (`external_services.node_id`) of every cluster
    /// service created on `node_id` to the node of one of its members, so
    /// the node's deletion does not set it to NULL, which means the control
    /// plane. The guard above admitted the removal, so no member is on the
    /// node: the cluster lives on its members' nodes, and with every member
    /// on the control plane the anchor is NULL, rightly.
    async fn reanchor_clusters_off<C: sea_orm::ConnectionTrait>(
        db: &C,
        node_id: i32,
    ) -> Result<u64, NodeError> {
        let moved = db
            .execute(sea_orm::Statement::from_sql_and_values(
                sea_orm::DbBackend::Postgres,
                "UPDATE external_services s \
                 SET node_id = (SELECT m.node_id FROM service_members m \
                                WHERE m.service_id = s.id AND m.node_id IS NOT NULL \
                                  AND m.node_id <> $1 \
                                ORDER BY m.id LIMIT 1), \
                     updated_at = NOW() \
                 WHERE s.node_id = $1 AND s.topology = 'cluster'",
                [node_id.into()],
            ))
            .await?
            .rows_affected();
        if moved > 0 {
            tracing::info!(
                node_id,
                services = moved,
                "Re-anchored cluster services created on a removed node onto their members' nodes"
            );
        }
        Ok(moved)
    }

    async fn managed_services_on<C: sea_orm::ConnectionTrait>(
        db: &C,
        node_id: i32,
    ) -> Result<Vec<NodeServiceReference>, NodeError> {
        let members_here = sea_orm::sea_query::Query::select()
            .column(service_members::Column::ServiceId)
            .from(service_members::Entity)
            .and_where(service_members::Column::NodeId.eq(node_id))
            .to_owned();
        // A cluster with members anywhere is held by its members only, not
        // by the node it was created on (see `hosted_services`); the node's
        // removal re-anchors it.
        let any_member = sea_orm::sea_query::Query::select()
            .column(service_members::Column::ServiceId)
            .from(service_members::Entity)
            .to_owned();
        let anchored_here = Condition::all()
            .add(external_services::Column::NodeId.eq(node_id))
            .add(
                Condition::any()
                    .add(external_services::Column::Topology.ne("cluster"))
                    .add(external_services::Column::Id.not_in_subquery(any_member)),
            );
        let services = external_services::Entity::find()
            .filter(
                Condition::any()
                    .add(anchored_here)
                    .add(external_services::Column::Id.in_subquery(members_here)),
            )
            .order_by_asc(external_services::Column::Id)
            .all(db)
            .await?;
        Ok(services
            .into_iter()
            .map(|s| NodeServiceReference {
                service_id: s.id,
                service_name: s.name,
                service_type: s.service_type,
            })
            .collect())
    }

    /// The managed services and cluster members on `node_id` (F-node-2):
    /// draining does not move them, and the node cannot be removed while any
    /// remain.
    pub async fn hosted_services(
        &self,
        node_id: i32,
    ) -> Result<Vec<crate::services::hosted_services::NodeHostedService>, NodeError> {
        Ok(crate::services::hosted_services::hosted_services_on(self.db.as_ref(), node_id).await?)
    }

    /// [`Self::hosted_services`] of every node, by node ID. One query.
    pub async fn hosted_services_by_node(
        &self,
    ) -> Result<
        std::collections::HashMap<i32, Vec<crate::services::hosted_services::NodeHostedService>>,
        NodeError,
    > {
        Ok(crate::services::hosted_services::hosted_services_by_node(self.db.as_ref()).await?)
    }

    async fn live_sandbox_count_on<C: sea_orm::ConnectionTrait>(
        db: &C,
        node_id: i32,
    ) -> Result<u64, NodeError> {
        Ok(sandboxes::Entity::find()
            .filter(sandboxes::Column::NodeId.eq(node_id))
            .filter(sandboxes::Column::Status.ne("destroyed"))
            .count(db)
            .await?)
    }

    /// List active (non-deleted) containers running on a specific node.
    pub async fn list_containers_for_node(
        &self,
        node_id: i32,
    ) -> Result<Vec<deployment_containers::Model>, NodeError> {
        let containers = deployment_containers::Entity::find()
            .filter(deployment_containers::Column::NodeId.eq(node_id))
            .filter(deployment_containers::Column::DeletedAt.is_null())
            .all(self.db.as_ref())
            .await?;
        Ok(containers)
    }

    /// List active containers on a node for a specific deployment.
    pub async fn list_containers_for_node_deployment(
        &self,
        node_id: i32,
        deployment_id: i32,
    ) -> Result<Vec<deployment_containers::Model>, NodeError> {
        let containers = deployment_containers::Entity::find()
            .filter(deployment_containers::Column::NodeId.eq(node_id))
            .filter(deployment_containers::Column::DeploymentId.eq(deployment_id))
            .filter(deployment_containers::Column::DeletedAt.is_null())
            .all(self.db.as_ref())
            .await?;
        Ok(containers)
    }

    /// The node of each running replica of `deployment_id`, one entry per
    /// replica: `None` for a replica on the control plane. Failover reads it
    /// to tell whether a deployment it cannot re-create still serves from
    /// its replicas on other nodes, or whether those nodes are down too. A
    /// replica that is not running (left `stopped` by a pause that did not
    /// finish) serves nothing wherever it is, so it is not listed; a row
    /// with no status recorded (written before statuses were) is.
    pub async fn replica_nodes(&self, deployment_id: i32) -> Result<Vec<Option<i32>>, NodeError> {
        let containers = deployment_containers::Entity::find()
            .filter(deployment_containers::Column::DeploymentId.eq(deployment_id))
            .filter(deployment_containers::Column::DeletedAt.is_null())
            .filter(
                Condition::any()
                    .add(deployment_containers::Column::Status.eq("running"))
                    .add(deployment_containers::Column::Status.is_null()),
            )
            .all(self.db.as_ref())
            .await?;
        Ok(containers
            .into_iter()
            .map(|container| container.node_id)
            .collect())
    }

    /// Get the set of unique (project_id, environment_id) pairs affected by
    /// containers running on the given node. Each pair represents an environment
    /// that has at least one live container on this node and may need redeployment.
    pub async fn affected_environments(&self, node_id: i32) -> Result<Vec<(i32, i32)>, NodeError> {
        let containers = self.list_containers_for_node(node_id).await?;

        // Gather unique deployment IDs
        let deployment_ids: Vec<i32> = containers
            .iter()
            .map(|c| c.deployment_id)
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();

        if deployment_ids.is_empty() {
            return Ok(vec![]);
        }

        let deploys = deployments::Entity::find()
            .filter(deployments::Column::Id.is_in(deployment_ids))
            .all(self.db.as_ref())
            .await?;

        let pairs: Vec<(i32, i32)> = deploys
            .iter()
            .map(|d| (d.project_id, d.environment_id))
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();

        Ok(pairs)
    }

    /// Detailed info about each deployment affected by a node drain.
    /// Returns `(project_id, environment_id, deployment_id, containers_on_node, total_active_containers)`.
    pub async fn affected_deployments(
        &self,
        node_id: i32,
    ) -> Result<Vec<AffectedDeployment>, NodeError> {
        let containers_on_node = self.list_containers_for_node(node_id).await?;

        let deployment_ids: Vec<i32> = containers_on_node
            .iter()
            .map(|c| c.deployment_id)
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();

        if deployment_ids.is_empty() {
            return Ok(vec![]);
        }

        let deploys = deployments::Entity::find()
            .filter(deployments::Column::Id.is_in(deployment_ids.clone()))
            .all(self.db.as_ref())
            .await?;

        if deploys.is_empty() {
            return Ok(vec![]);
        }

        let environment_ids: Vec<i32> = deploys
            .iter()
            .map(|deployment| deployment.environment_id)
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        // A Compose stack is pinned to its home: its volumes are on this node,
        // so redeploying it elsewhere would start it empty. It waits for the
        // node to return, or for the operator to move it.
        let pinned_compose: std::collections::HashSet<i32> =
            temps_entities::compose_placements::Entity::find()
                .filter(temps_entities::compose_placements::Column::NodeId.eq(node_id))
                .filter(
                    temps_entities::compose_placements::Column::EnvironmentId
                        .is_in(environment_ids.clone()),
                )
                .all(self.db.as_ref())
                .await?
                .into_iter()
                .map(|placement| placement.environment_id)
                .collect();
        for environment_id in &pinned_compose {
            tracing::warn!(
                node_id,
                environment_id,
                "Not failing over a Compose stack pinned to this node; it waits for the node \
                 to come back or for an operator to move it"
            );
        }
        let deploys: Vec<_> = deploys
            .into_iter()
            .filter(|deployment| !pinned_compose.contains(&deployment.environment_id))
            .collect();
        let deployment_ids: Vec<i32> = deploys.iter().map(|deployment| deployment.id).collect();

        let affected_environments = environments::Entity::find()
            .filter(environments::Column::Id.is_in(environment_ids))
            .all(self.db.as_ref())
            .await?;

        // For each deployment, count ALL active containers (on any node)
        let all_containers = deployment_containers::Entity::find()
            .filter(deployment_containers::Column::DeploymentId.is_in(deployment_ids))
            .filter(deployment_containers::Column::DeletedAt.is_null())
            .all(self.db.as_ref())
            .await?;

        let mut result = Vec::new();
        for deploy in &deploys {
            let on_node = containers_on_node
                .iter()
                .filter(|c| c.deployment_id == deploy.id)
                .count();
            let total = all_containers
                .iter()
                .filter(|c| c.deployment_id == deploy.id)
                .count();

            result.push(AffectedDeployment {
                project_id: deploy.project_id,
                environment_id: deploy.environment_id,
                deployment_id: deploy.id,
                is_current: affected_environments.iter().any(|environment| {
                    environment.id == deploy.environment_id
                        && environment.current_deployment_id == Some(deploy.id)
                }),
                containers_on_node: on_node,
                total_active_containers: total,
                drain_decision: None,
                image_platforms_unknown: None,
            });
        }

        Ok(result)
    }

    /// Reconcile the control plane's container records against the agent's actual
    /// Docker state. Marks DB records as deleted if the container no longer exists
    /// on the worker node (ghost records from crashes / interrupted deploys).
    ///
    /// `actual_container_ids` is the list of temps-managed Docker container IDs
    /// currently running on the node (reported by the agent).
    ///
    /// Returns the number of stale DB records that were marked as deleted.
    pub async fn reconcile_containers(
        &self,
        node_id: i32,
        actual_container_ids: &[String],
    ) -> Result<usize, NodeError> {
        let db_containers = self.list_containers_for_node(node_id).await?;

        let mut stale_count = 0;
        for container in db_containers {
            if !actual_container_ids.contains(&container.container_id) {
                // Container exists in DB but not on the node — ghost record
                tracing::warn!(
                    node_id,
                    container_id = %container.container_id,
                    container_name = %container.container_name,
                    deployment_id = container.deployment_id,
                    "Reconciliation: container not found on node, marking as deleted"
                );

                let mut active: deployment_containers::ActiveModel = container.into();
                active.deleted_at = Set(Some(chrono::Utc::now()));
                active.status = Set(Some("removed".to_string()));
                active.update(self.db.as_ref()).await?;
                stale_count += 1;
            }
        }

        if stale_count > 0 {
            tracing::info!(
                node_id,
                stale_count,
                "Reconciliation complete: cleaned up {} ghost container record(s)",
                stale_count
            );
        }

        Ok(stale_count)
    }

    /// Soft-delete all active containers on a specific node for a given deployment.
    /// Sets `deleted_at` so the proxy stops routing to them. Containers whose
    /// Docker container ID is in `confirmed_removed` get status `removed`;
    /// the rest get `retired`, because they may still exist on the node and
    /// cleanup must still remove them there.
    /// Returns the number of containers retired.
    pub async fn retire_containers_on_node(
        &self,
        node_id: i32,
        deployment_id: i32,
        confirmed_removed: &HashSet<String>,
        reason: RetireReason,
    ) -> Result<usize, NodeError> {
        let containers = deployment_containers::Entity::find()
            .filter(deployment_containers::Column::NodeId.eq(node_id))
            .filter(deployment_containers::Column::DeploymentId.eq(deployment_id))
            .filter(deployment_containers::Column::DeletedAt.is_null())
            .all(self.db.as_ref())
            .await?;

        let count = containers.len();
        for container in containers {
            let status = if reason != RetireReason::DrainShortfall
                && confirmed_removed.contains(&container.container_id)
            {
                CONTAINER_STATUS_REMOVED
            } else {
                reason.unconfirmed_status()
            };
            let mut active: deployment_containers::ActiveModel = container.into();
            active.deleted_at = Set(Some(chrono::Utc::now()));
            active.status = Set(Some(status.to_string()));
            active.update(self.db.as_ref()).await?;
        }

        if count > 0 {
            match reason {
                RetireReason::Drain => tracing::info!(
                    node_id,
                    deployment_id,
                    count,
                    "Retired containers on draining node"
                ),
                RetireReason::DrainShortfall => tracing::warn!(
                    node_id,
                    deployment_id,
                    count,
                    "Draining left this deployment short of replicas, with no other node to \
                     run them; they are restored when the node is undrained"
                ),
                RetireReason::FailoverHistorical => tracing::info!(
                    node_id,
                    deployment_id,
                    count,
                    "Failover: retired historical deployment containers on offline node"
                ),
                RetireReason::FailoverReplica => tracing::info!(
                    node_id,
                    deployment_id,
                    count,
                    "Failover: took replicas on offline node out of routing; they are \
                     restored when the node sends heartbeats again"
                ),
            }
        }

        Ok(count)
    }

    /// Record as `removed` the containers of `deployment_id` on `node_id` that
    /// [`Self::retire_containers_on_node`] retired and whose removal was then
    /// confirmed. Only `retired` rows change: a drain-shortfall replica stays
    /// `failed_over` so it is restored on undrain, and a row a concurrent
    /// cleanup already settled keeps its outcome. Returns the rows updated.
    pub async fn record_retired_containers_removed(
        &self,
        node_id: i32,
        deployment_id: i32,
        confirmed_removed: &HashSet<String>,
    ) -> Result<u64, NodeError> {
        if confirmed_removed.is_empty() {
            return Ok(0);
        }
        let result = deployment_containers::Entity::update_many()
            .col_expr(
                deployment_containers::Column::Status,
                Expr::value(CONTAINER_STATUS_REMOVED),
            )
            .filter(deployment_containers::Column::NodeId.eq(node_id))
            .filter(deployment_containers::Column::DeploymentId.eq(deployment_id))
            .filter(
                deployment_containers::Column::ContainerId.is_in(confirmed_removed.iter().cloned()),
            )
            .filter(deployment_containers::Column::Status.eq(CONTAINER_STATUS_RETIRED))
            .exec(self.db.as_ref())
            .await?;
        Ok(result.rows_affected)
    }

    /// Replicas a failover took out of routing whose node is active again,
    /// with their deployment's project and environment and whether that
    /// deployment is still the one the environment serves: those never
    /// restored, and those whose restoring redeploy was queued before
    /// `retry_queued_before` without replacing their deployment yet. At most
    /// `limit` rows, least recently handled first, so a pass is bounded
    /// however many accumulated. A node that still has a managed service
    /// marked `unavailable` or a cluster member marked `unreachable` (by the
    /// lost-node handling, whose restore has not run or failed) waits: a
    /// redeploy reads the running cluster members, so queued now it would
    /// leave the returning member out of its connection settings. Its
    /// replicas stay pending and are selected once the restore commits.
    pub async fn failed_over_replicas_on_recovered_nodes(
        &self,
        limit: u64,
        retry_queued_before: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<FailedOverReplica>, NodeError> {
        let rows = deployment_containers::Entity::find()
            .join(
                JoinType::InnerJoin,
                deployment_containers::Relation::Deployment.def(),
            )
            .join(
                JoinType::InnerJoin,
                deployments::Relation::Environment.def(),
            )
            .join(
                JoinType::InnerJoin,
                deployment_containers::Relation::Node.def(),
            )
            .filter(
                Condition::any()
                    .add(deployment_containers::Column::Status.eq(CONTAINER_STATUS_FAILED_OVER))
                    .add(
                        Condition::all()
                            .add(
                                deployment_containers::Column::Status
                                    .eq(CONTAINER_STATUS_FAILED_OVER_RECOVERING),
                            )
                            // `deleted_at` of a row out of routing is
                            // re-stamped each time its restore is queued.
                            .add(deployment_containers::Column::DeletedAt.lt(retry_queued_before)),
                    ),
            )
            .filter(nodes::Column::Status.eq("active"))
            .filter(Expr::cust(
                "NOT EXISTS (SELECT 1 FROM external_services \
                 WHERE external_services.node_id = nodes.id \
                 AND external_services.status = 'unavailable') \
                 AND NOT EXISTS (SELECT 1 FROM service_members \
                 WHERE service_members.node_id = nodes.id \
                 AND service_members.status = 'unreachable')",
            ))
            .order_by_asc(deployment_containers::Column::DeletedAt)
            .order_by_asc(deployment_containers::Column::Id)
            .limit(limit)
            .select_only()
            .column_as(deployment_containers::Column::Id, "container_row_id")
            .column_as(deployment_containers::Column::NodeId, "node_id")
            .column_as(deployment_containers::Column::DeploymentId, "deployment_id")
            .column_as(deployments::Column::ProjectId, "project_id")
            .column_as(deployments::Column::EnvironmentId, "environment_id")
            .column_as(
                environments::Column::CurrentDeploymentId,
                "current_deployment_id",
            )
            .into_model::<FailedOverReplica>()
            .all(self.db.as_ref())
            .await?;
        Ok(rows)
    }

    /// Record that a restoring redeploy was queued for the failed-over
    /// replicas `container_row_ids`. They stay pending
    /// ([`CONTAINER_STATUS_FAILED_OVER_RECOVERING`]) until their deployment
    /// is replaced, and the stamp (their `deleted_at`, the time they were last
    /// handled while out of routing) decides when a retry is due.
    pub async fn mark_failed_over_recovery_queued(
        &self,
        container_row_ids: &[i32],
    ) -> Result<u64, NodeError> {
        if container_row_ids.is_empty() {
            return Ok(0);
        }
        let result = deployment_containers::Entity::update_many()
            .col_expr(
                deployment_containers::Column::Status,
                Expr::value(CONTAINER_STATUS_FAILED_OVER_RECOVERING),
            )
            .col_expr(
                deployment_containers::Column::DeletedAt,
                Expr::value(Some(chrono::Utc::now())),
            )
            .filter(deployment_containers::Column::Id.is_in(container_row_ids.to_vec()))
            .filter(deployment_containers::Column::Status.is_in([
                CONTAINER_STATUS_FAILED_OVER,
                CONTAINER_STATUS_FAILED_OVER_RECOVERING,
            ]))
            .exec(self.db.as_ref())
            .await?;
        Ok(result.rows_affected)
    }

    /// Move the failed-over replicas `container_row_ids` behind the others
    /// in [`Self::failed_over_replicas_on_recovered_nodes`]: their node could
    /// not be asked about them this pass, and they must not keep the rows of
    /// other recovered nodes out of every bounded pass. Their status is
    /// unchanged; their `deleted_at` (when they were last handled while out
    /// of routing) is stamped now.
    pub async fn defer_failed_over_replicas(
        &self,
        container_row_ids: &[i32],
    ) -> Result<u64, NodeError> {
        if container_row_ids.is_empty() {
            return Ok(0);
        }
        let result = deployment_containers::Entity::update_many()
            .col_expr(
                deployment_containers::Column::DeletedAt,
                Expr::value(Some(chrono::Utc::now())),
            )
            .filter(deployment_containers::Column::Id.is_in(container_row_ids.to_vec()))
            .filter(deployment_containers::Column::Status.is_in([
                CONTAINER_STATUS_FAILED_OVER,
                CONTAINER_STATUS_FAILED_OVER_RECOVERING,
            ]))
            .exec(self.db.as_ref())
            .await?;
        Ok(result.rows_affected)
    }

    /// Record that the failed-over replicas `container_row_ids` no longer
    /// need restoring (their deployment is no longer the serving one): they
    /// become ordinary `retired` rows that cleanup still removes from their
    /// node. Only rows still pending change, so a concurrent cleanup that
    /// already confirmed one removed is never overwritten.
    pub async fn settle_failed_over_replicas(
        &self,
        container_row_ids: &[i32],
    ) -> Result<u64, NodeError> {
        if container_row_ids.is_empty() {
            return Ok(0);
        }
        let result = deployment_containers::Entity::update_many()
            .col_expr(
                deployment_containers::Column::Status,
                Expr::value(CONTAINER_STATUS_RETIRED),
            )
            .filter(deployment_containers::Column::Id.is_in(container_row_ids.to_vec()))
            .filter(deployment_containers::Column::Status.is_in([
                CONTAINER_STATUS_FAILED_OVER,
                CONTAINER_STATUS_FAILED_OVER_RECOVERING,
            ]))
            .exec(self.db.as_ref())
            .await?;
        Ok(result.rows_affected)
    }
}

/// A replica a failover took out of routing, on a node that is active again.
/// See [`NodeService::failed_over_replicas_on_recovered_nodes`].
#[derive(Debug, Clone, PartialEq, Eq, sea_orm::FromQueryResult)]
pub struct FailedOverReplica {
    pub container_row_id: i32,
    pub node_id: i32,
    pub deployment_id: i32,
    pub project_id: i32,
    pub environment_id: i32,
    /// The deployment the environment serves now.
    pub current_deployment_id: Option<i32>,
}

impl FailedOverReplica {
    /// Whether the replica belongs to the deployment its environment still
    /// serves, so its missing replica count must be restored.
    pub fn is_current(&self) -> bool {
        self.current_deployment_id == Some(self.deployment_id)
    }
}

/// The status an offline node returns to on its next heartbeat. A drain requested
/// before it went offline still stands: it must not start taking new work.
const STATUS_AFTER_RECOVERY_SQL: &str = "CASE \
    WHEN status <> 'offline' THEN status \
    WHEN drain_requested_at IS NOT NULL THEN 'draining' \
    ELSE 'active' END";

/// The status undrain leaves. An offline node stays offline until it next heartbeats.
const STATUS_AFTER_UNDRAIN_SQL: &str = "CASE WHEN status = 'offline' THEN status ELSE 'active' END";

/// Ends a drain, deciding from the row as it is at this write. Matches a draining or
/// drained node, and an offline one a drain is pending on.
fn undrain_statement(node_id: i32) -> sea_orm::UpdateMany<nodes::Entity> {
    nodes::Entity::update_many()
        .col_expr(nodes::Column::Status, Expr::cust(STATUS_AFTER_UNDRAIN_SQL))
        .col_expr(
            nodes::Column::DrainRequestedAt,
            Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
        )
        .filter(nodes::Column::Id.eq(node_id))
        .filter(
            Condition::any()
                .add(nodes::Column::Status.is_in(["draining", "drained"]))
                .add(
                    Condition::all()
                        .add(nodes::Column::Status.eq("offline"))
                        .add(nodes::Column::DrainRequestedAt.is_not_null()),
                ),
        )
}

/// The status a node re-registering comes back with. Only undrain ends a drain: a
/// worker restarted during its maintenance mustn't take new work because of that.
const STATUS_AFTER_REJOIN_SQL: &str = "CASE \
    WHEN drain_requested_at IS NOT NULL OR status IN ('draining', 'drained') THEN 'draining' \
    ELSE 'active' END";

/// Saves a node re-registering, with its status from the row as it is at this write
/// for the same reason as [`write_heartbeat`]: undrain can land after this was read.
async fn write_rejoin<C: sea_orm::ConnectionTrait>(
    db: &C,
    node_id: i32,
    active: nodes::ActiveModel,
) -> Result<nodes::Model, NodeError> {
    nodes::Entity::update_many()
        .set(active)
        .col_expr(nodes::Column::Status, Expr::cust(STATUS_AFTER_REJOIN_SQL))
        .filter(nodes::Column::Id.eq(node_id))
        .exec_with_returning(db)
        .await?
        .into_iter()
        .next()
        .ok_or(NodeError::NotFoundById { node_id })
}

/// Saves a heartbeat. A node coming back from an outage gets its status from the row
/// as it is at this write, not as this heartbeat read it: undrain can land in between,
/// and a status worked out from the older read would put the drain back after it was
/// cancelled, for good, since later heartbeats preserve "draining".
async fn write_heartbeat<C: sea_orm::ConnectionTrait>(
    db: &C,
    node_id: i32,
    active: nodes::ActiveModel,
    recovering: bool,
) -> Result<(), NodeError> {
    if !recovering {
        active.update(db).await?;
        return Ok(());
    }
    let written = nodes::Entity::update_many()
        .set(active)
        .col_expr(nodes::Column::Status, Expr::cust(STATUS_AFTER_RECOVERY_SQL))
        .filter(nodes::Column::Id.eq(node_id))
        .exec_with_returning(db)
        .await?;
    if written.is_empty() {
        return Err(NodeError::NotFoundById { node_id });
    }
    Ok(())
}

/// Info about a deployment affected by a node going offline or draining.
#[derive(Debug, Clone)]
pub struct AffectedDeployment {
    pub project_id: i32,
    pub environment_id: i32,
    pub deployment_id: i32,
    /// Whether this deployment is the environment's canonical serving
    /// deployment according to `environments.current_deployment_id`.
    pub is_current: bool,
    /// Number of active containers for this deployment on the affected node.
    pub containers_on_node: usize,
    /// Total number of active containers for this deployment across all nodes.
    pub total_active_containers: usize,
    /// Set by `DeploymentService::plan_node_drain` for a current deployment.
    pub drain_decision: Option<DrainDecision>,
    /// Set by `DeploymentService::plan_node_drain` when it decided to redeploy
    /// this deployment without knowing the platforms (os/arch) of its image,
    /// so it could not check that another node runs them: the
    /// `<project>/<environment>` the warning names.
    pub image_platforms_unknown: Option<String>,
}

/// What draining a node does with a deployment the environment still serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrainDecision {
    /// Start a replacement on another node. This node's containers go when it's
    /// live, so nothing is retired on the hope something else is serving.
    Redeploy {
        /// The configured replicas cannot all run on separate eligible nodes,
        /// so the replacement shares a node with another replica (two moving
        /// replicas onto one empty node count too). Anti-affinity is a preference:
        /// the deployment keeps its replica count, and the drain says so.
        shares_node: bool,
    },
    /// Another replica was confirmed running: retire this one.
    Retire {
        /// No other node can take it, so the deployment runs short until undrain.
        restore_after_undrain: bool,
    },
    /// Nothing else is serving and nowhere else can: the drain is refused, whole.
    Refuse { reason: String },
}

impl AffectedDeployment {
    /// Whether a drain moves this deployment by redeploying it. The decision, once
    /// made, replaces the row count `needs_redeploy` goes by.
    pub fn moves_on_drain(&self) -> bool {
        match &self.drain_decision {
            Some(DrainDecision::Redeploy { .. }) => true,
            Some(DrainDecision::Retire { .. } | DrainDecision::Refuse { .. }) => false,
            None => self.needs_redeploy(),
        }
    }

    /// What the operator should know about how this deployment moves: the
    /// drain cannot keep its replicas on separate nodes, or could not check
    /// that the redeploy has a node of its image's platform.
    pub fn drain_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if matches!(
            self.drain_decision,
            Some(DrainDecision::Redeploy { shares_node: true })
        ) {
            warnings.push(format!(
                "deployment {} of project {} (environment {}): its configured replicas cannot \
                 all run on separate eligible nodes, so the replacement shares a node with \
                 another replica (anti-affinity is a preference). Add an eligible node, or \
                 undrain this one, and redeploy to spread them again",
                self.deployment_id, self.project_id, self.environment_id
            ));
        }
        if let (Some(DrainDecision::Redeploy { .. }), Some(name)) =
            (&self.drain_decision, &self.image_platforms_unknown)
        {
            warnings.push(format!(
                "Could not verify image platforms for {name} (deployment {}); the redeploy may \
                 be refused. The drain checked placement without the image's os/arch, which no \
                 build recorded and the control plane could not inspect. If no other node runs \
                 its platform, the redeploy fails before anything moves: its replica on this \
                 node keeps serving and the node stays draining",
                self.deployment_id
            ));
        }
        warnings
    }

    pub fn retire_reason(&self) -> RetireReason {
        match self.drain_decision {
            Some(DrainDecision::Retire {
                restore_after_undrain: true,
            }) => RetireReason::DrainShortfall,
            _ => RetireReason::Drain,
        }
    }

    /// Returns true if removing containers on the affected node leaves zero replicas.
    /// In this case a full redeploy is needed to maintain availability.
    pub fn needs_redeploy(&self) -> bool {
        self.is_current && self.total_active_containers <= self.containers_on_node
    }
}

#[cfg(test)]
mod tests {
    /// A worker can only move its services' records to addresses inside the
    /// overlay subnet allocated to it: anything else it reports is dropped
    /// before it reaches a stored address or a DNS record.
    #[test]
    fn reported_addresses_outside_the_nodes_overlay_subnet_are_dropped() {
        let report = || {
            super::parse_observed_addresses(&[
                ("postgres-appdb".to_string(), "10.0.4.12".to_string()),
                ("postgres-otherdb".to_string(), "10.0.5.7".to_string()),
                ("postgres-public".to_string(), "203.0.113.10".to_string()),
                ("postgres-v6".to_string(), "fd00::4".to_string()),
            ])
        };
        let kept = super::addresses_within_compute_cidr(4, Some("10.0.4.0/24"), report());
        assert_eq!(
            kept,
            vec![(
                "postgres-appdb".to_string(),
                "10.0.4.12".parse::<std::net::IpAddr>().unwrap()
            )]
        );
        // The dropped containers are still named: they were running.
        let (_, rejected) = super::partition_by_compute_cidr(4, Some("10.0.4.0/24"), report());
        assert_eq!(
            rejected,
            ["postgres-otherdb", "postgres-public", "postgres-v6"]
        );
        // No subnet allocated (or an unreadable one): nothing is trusted.
        assert!(super::addresses_within_compute_cidr(4, None, report()).is_empty());
        assert!(super::addresses_within_compute_cidr(4, Some("not a cidr"), report()).is_empty());
    }

    /// A cluster member's report goes through the same subnet check: an
    /// address outside the node's subnet never reaches the member's
    /// stored address or records (nothing is even read).
    #[tokio::test]
    async fn member_addresses_outside_the_nodes_overlay_subnet_are_not_followed() {
        let db =
            std::sync::Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let service = NodeService::new(db.clone());
        let followed = service
            .follow_member_addresses(
                4,
                Some("10.0.4.0/24"),
                vec![("pgcluster-0".to_string(), "10.0.9.5".to_string())],
            )
            .await
            .expect("an empty report changes nothing");
        assert_eq!(followed, temps_dns::MemberFollow::default());
        drop(service);
        let log = std::sync::Arc::try_unwrap(db)
            .unwrap_or_else(|_| panic!("db still has owners"))
            .into_transaction_log();
        assert!(log.is_empty(), "{log:#?}");
    }

    #[tokio::test]
    async fn removing_node_placements_locks_project_configs_before_reading() {
        for lock_projects in [false, true] {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<projects::Model>::new(), Vec::new()])
                .into_connection();
            let txn = db.begin().await.unwrap();
            NodeService::placements_targeting(&txn, 7, lock_projects)
                .await
                .unwrap();
            txn.commit().await.unwrap();
            let log = format!("{:?}", db.into_transaction_log());
            assert_eq!(log.contains("FOR UPDATE"), lock_projects, "{log}");
        }
    }

    #[test]
    fn a_drain_decision_replaces_the_row_count() {
        use super::{AffectedDeployment, DrainDecision, RetireReason};
        // The rows say another replica exists, so the count says no redeploy.
        let mut dep = AffectedDeployment {
            project_id: 1,
            environment_id: 2,
            deployment_id: 3,
            is_current: true,
            containers_on_node: 1,
            total_active_containers: 2,
            drain_decision: None,
            image_platforms_unknown: None,
        };
        assert!(!dep.moves_on_drain());
        assert_eq!(dep.retire_reason(), RetireReason::Drain);

        dep.drain_decision = Some(DrainDecision::Redeploy { shares_node: false });
        assert!(dep.moves_on_drain());
        assert!(dep.drain_warnings().is_empty());

        dep.drain_decision = Some(DrainDecision::Redeploy { shares_node: true });
        assert!(dep.moves_on_drain());
        let [warning] = dep
            .drain_warnings()
            .try_into()
            .expect("a shared node is reported");
        assert!(warning.contains("deployment 3 of project 1"), "{warning}");
        assert!(
            warning.contains("anti-affinity is a preference"),
            "{warning}"
        );
        // Sharing can come from the whole placement (two replicas onto one
        // empty node), so the warning must not claim every node runs one.
        assert!(
            warning.contains("cannot all run on separate eligible nodes"),
            "{warning}"
        );
        assert!(!warning.contains("already runs"), "{warning}");

        dep.drain_decision = Some(DrainDecision::Retire {
            restore_after_undrain: true,
        });
        assert!(!dep.moves_on_drain());
        assert_eq!(dep.retire_reason(), RetireReason::DrainShortfall);
    }

    /// A redeploy planned without the image's platforms says so, naming the
    /// project and environment; a retire doesn't, since no redeploy runs.
    #[test]
    fn a_redeploy_with_unknown_image_platforms_is_reported() {
        use super::{AffectedDeployment, DrainDecision};
        let mut dep = AffectedDeployment {
            project_id: 1,
            environment_id: 2,
            deployment_id: 3,
            is_current: true,
            containers_on_node: 1,
            total_active_containers: 1,
            drain_decision: Some(DrainDecision::Redeploy { shares_node: false }),
            image_platforms_unknown: Some("shop/production".to_string()),
        };
        let [warning] = dep.drain_warnings().try_into().expect("one warning");
        assert!(
            warning.starts_with(
                "Could not verify image platforms for shop/production (deployment 3); the \
                 redeploy may be refused"
            ),
            "{warning}"
        );

        dep.drain_decision = Some(DrainDecision::Redeploy { shares_node: true });
        assert_eq!(dep.drain_warnings().len(), 2);

        dep.drain_decision = Some(DrainDecision::Retire {
            restore_after_undrain: true,
        });
        assert!(dep.drain_warnings().is_empty());
    }

    #[test]
    fn a_shortfall_replica_is_kept_for_restore_even_when_its_removal_is_confirmed() {
        use super::{RetireReason, CONTAINER_STATUS_FAILED_OVER};
        assert_eq!(
            RetireReason::DrainShortfall.unconfirmed_status(),
            CONTAINER_STATUS_FAILED_OVER
        );
    }

    /// Against a real database, since this is a SQL expression. The last case is the
    /// race: the heartbeat read the node while it was still draining, then undrain
    /// finished before the heartbeat wrote.
    #[tokio::test]
    async fn recovery_status_comes_from_the_row_at_write_time() {
        let Some(test_db) = migrated_test_db().await else {
            return;
        };
        let db = test_db.connection_arc();
        let service = NodeService::new(db.clone());
        let node = service
            .register(register_req("worker-1", "hash", "https://10.100.0.2:3100"))
            .await
            .unwrap();
        let set_state = |status: &'static str, drain: bool| {
            let db = db.clone();
            let id = node.id;
            async move {
                nodes::ActiveModel {
                    id: sea_orm::ActiveValue::Unchanged(id),
                    status: Set(status.to_string()),
                    drain_requested_at: Set(drain.then(chrono::Utc::now)),
                    ..Default::default()
                }
                .update(db.as_ref())
                .await
                .unwrap()
            }
        };
        let status_now = || {
            let db = db.clone();
            let id = node.id;
            async move {
                nodes::Entity::find_by_id(id)
                    .one(db.as_ref())
                    .await
                    .unwrap()
                    .unwrap()
                    .status
            }
        };

        let stale: nodes::ActiveModel = set_state("offline", true).await.into();
        super::write_heartbeat(db.as_ref(), node.id, stale.clone(), true)
            .await
            .unwrap();
        assert_eq!(status_now().await, "draining", "the drain resumes");

        set_state("offline", false).await;
        super::write_heartbeat(db.as_ref(), node.id, stale.clone(), true)
            .await
            .unwrap();
        assert_eq!(status_now().await, "active", "no drain was asked for");

        set_state("active", false).await;
        super::write_heartbeat(db.as_ref(), node.id, stale, true)
            .await
            .unwrap();
        assert_eq!(
            status_now().await,
            "active",
            "the cancelled drain stays gone"
        );

        // Undrain wins whichever side of a recovering heartbeat it lands on: after
        // it, a node back in its drain still ends up active.
        let recovering: nodes::ActiveModel = set_state("offline", true).await.into();
        super::write_heartbeat(db.as_ref(), node.id, recovering.clone(), true)
            .await
            .unwrap();
        assert_eq!(status_now().await, "draining");
        service.mark_active(node.id).await.unwrap();
        assert_eq!(status_now().await, "active");
        // Before it, the node stays offline with no drain left to come back to.
        set_state("offline", true).await;
        service.mark_active(node.id).await.unwrap();
        assert_eq!(status_now().await, "offline");
        super::write_heartbeat(db.as_ref(), node.id, recovering.clone(), true)
            .await
            .unwrap();
        assert_eq!(status_now().await, "active");

        // Re-registering keeps a drain, and doesn't invent one.
        for (status, drain, rejoined) in [
            ("offline", true, "draining"),
            ("draining", true, "draining"),
            ("drained", true, "draining"),
            ("drained", false, "draining"),
            ("offline", false, "active"),
            ("active", false, "active"),
        ] {
            let rejoining: nodes::ActiveModel = set_state(status, drain).await.into();
            let node = super::write_rejoin(db.as_ref(), node.id, rejoining)
                .await
                .unwrap();
            assert_eq!(node.status, rejoined, "{status}, drain requested: {drain}");
            assert_eq!(node.drain_requested_at.is_some(), drain, "{status}");
        }
    }

    /// ADR 062: an agent that predates per-cluster network IDs runs every
    /// overlay on 42; in a cluster on another ID it is told to upgrade.
    #[test]
    fn an_agent_without_a_network_id_is_unavailable_off_the_default() {
        use super::overlay_predates_network_id;
        assert_eq!(overlay_predates_network_id(None, 42), None);
        assert_eq!(overlay_predates_network_id(Some(42), 5_000_123), None);
        assert_eq!(
            overlay_predates_network_id(Some(5_000_123), 5_000_123),
            None
        );
        let reason = overlay_predates_network_id(None, 5_000_123).unwrap();
        assert!(reason.contains("network ID 42"), "{reason}");
        assert!(reason.contains("uses 5000123"), "{reason}");
        assert!(reason.contains("sudo temps upgrade"), "{reason}");
    }

    /// ADR 045: how an agent's advertised Docker socket grant is persisted
    /// into the node's `capacity` JSON.
    mod docker_socket_advertisement {
        use super::super::resolve_heartbeat_capacity;
        use temps_core::docker_socket_grant::capacity_grants;

        #[test]
        fn a_reported_list_is_persisted_alongside_the_rest_of_capacity() {
            let capacity = resolve_heartbeat_capacity(
                serde_json::json!({"cpu_usage": 0.4}),
                Some(vec!["node-daemon".to_string()]),
                &serde_json::json!({}),
            );
            assert_eq!(capacity_grants(&capacity), vec!["node-daemon".to_string()]);
            assert_eq!(capacity["cpu_usage"], serde_json::json!(0.4));
        }

        #[test]
        fn advertisements_outside_the_declared_set_are_reported_as_such() {
            use super::super::undeclared_advertisements;
            use temps_core::docker_socket_grant::DockerSocketGrant;

            let declared = DockerSocketGrant::parse(Some("node-daemon"));
            // A node advertising a slug the control plane never declared does
            // nothing for scheduling, but it is never benign: either half a
            // config change, or a node naming projects nobody configured.
            assert_eq!(
                undeclared_advertisements(
                    &declared,
                    &["node-daemon".to_string(), "hostile".to_string()],
                ),
                vec!["hostile".to_string()]
            );
            // The ordinary case is silent.
            assert!(undeclared_advertisements(&declared, &["node-daemon".to_string()]).is_empty());
            assert!(undeclared_advertisements(&declared, &[]).is_empty());
        }

        #[test]
        fn an_empty_reported_list_clears_a_previous_grant() {
            // The operator removed the grant and restarted the agent. The
            // scheduler must stop placing the project there on the next beat,
            // not at the next re-join.
            let capacity = resolve_heartbeat_capacity(
                serde_json::json!({}),
                Some(Vec::new()),
                &serde_json::json!({"docker_socket_projects": ["node-daemon"]}),
            );
            assert!(capacity_grants(&capacity).is_empty());
        }

        #[test]
        fn an_unreported_list_carries_the_previous_value_forward() {
            // A pre-ADR-045 agent binary reports nothing. Clearing here would
            // make the control plane refuse placements the node would in fact
            // have honoured.
            let capacity = resolve_heartbeat_capacity(
                serde_json::json!({"cpu_usage": 0.1}),
                None,
                &serde_json::json!({"docker_socket_projects": ["infra-agent"]}),
            );
            assert_eq!(capacity_grants(&capacity), vec!["infra-agent".to_string()]);
        }

        #[test]
        fn an_unreported_list_with_no_previous_value_stays_absent() {
            let capacity = resolve_heartbeat_capacity(
                serde_json::json!({"cpu_usage": 0.1}),
                None,
                &serde_json::json!({}),
            );
            assert!(capacity_grants(&capacity).is_empty());
        }
    }

    /// A node registering under a fresh name must not be able to claim
    /// another node's address — the cluster CA signs SANs built from exactly
    /// these fields, so that certificate would be good for the victim's
    /// identity. Name-vs-address is checked crosswise because `san_from_str`
    /// emits an IP SAN for a name that parses as an address.
    #[test]
    fn identity_conflicts_are_detected_across_fields() {
        let owner_name = "worker-1";
        let owner_address = "203.0.113.7";
        let owner_private = "10.44.0.2";

        // Claiming the victim's public address under a different name.
        assert_eq!(
            super::identity_conflict_value(
                &["attacker".to_string(), "203.0.113.7".to_string()],
                owner_name,
                owner_address,
                owner_private,
            ),
            Some("203.0.113.7".to_string())
        );

        // Claiming the victim's address as a *name* (becomes an IP SAN).
        assert_eq!(
            super::identity_conflict_value(
                &["10.44.0.2".to_string()],
                owner_name,
                owner_address,
                owner_private,
            ),
            Some("10.44.0.2".to_string())
        );

        // Claiming the victim's name.
        assert_eq!(
            super::identity_conflict_value(
                &["worker-1".to_string()],
                owner_name,
                owner_address,
                owner_private,
            ),
            Some("worker-1".to_string())
        );

        // A genuinely distinct identity is not a conflict.
        assert_eq!(
            super::identity_conflict_value(
                &[
                    "worker-2".to_string(),
                    "203.0.113.9".to_string(),
                    "10.44.0.3".to_string()
                ],
                owner_name,
                owner_address,
                owner_private,
            ),
            None
        );
    }

    /// Node names are matched case-insensitively: DNS labels are, and the
    /// database column is not `citext`, so `Worker-1` would otherwise register
    /// alongside `worker-1` and get a certificate for the same identity.
    #[test]
    fn identity_conflicts_ignore_name_case() {
        assert_eq!(
            super::identity_conflict_value(
                &["Worker-1".to_string()],
                "worker-1",
                "203.0.113.7",
                "10.44.0.2",
            ),
            Some("Worker-1".to_string())
        );
        assert_eq!(
            super::identity_conflict_value(
                &["worker-1".to_string()],
                "WORKER-1",
                "203.0.113.7",
                "10.44.0.2",
            ),
            Some("worker-1".to_string())
        );
    }

    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_entities::deployments;

    #[test]
    fn reserved_identity_claimed_matches_case_insensitively() {
        let reserved = vec![
            ("temps.example.com".to_string(), "host"),
            ("10.201.0.1".to_string(), "mesh address"),
        ];
        let claimed = vec!["worker-1".to_string(), "TEMPS.example.COM".to_string()];
        assert_eq!(
            reserved_identity_claimed(&claimed, &reserved),
            Some(("TEMPS.example.COM".to_string(), "host"))
        );
        let claimed = vec!["worker-1".to_string(), "10.100.0.2".to_string()];
        assert_eq!(reserved_identity_claimed(&claimed, &reserved), None);
    }

    #[test]
    fn node_address_host_reads_the_external_url_host() {
        assert_eq!(
            node_address_host("https://temps.example.com/"),
            "temps.example.com"
        );
        assert_eq!(node_address_host("https://10.201.0.1:51820"), "10.201.0.1");
        assert_eq!(node_address_host("https://[fd00::1]:3100"), "fd00::1");
        assert_eq!(node_address_host("10.100.0.2"), "10.100.0.2");
    }

    /// The single row a paginator COUNT returns.
    fn count_row(count: i64) -> std::collections::BTreeMap<String, sea_orm::Value> {
        std::collections::BTreeMap::from([(
            "num_items".to_string(),
            sea_orm::Value::BigInt(Some(count)),
        )])
    }

    fn sample_node() -> nodes::Model {
        nodes::Model {
            architecture: None,
            id: 1,
            name: "worker-1".to_string(),
            token_hash: "hash123".to_string(),
            token_encrypted: None,
            address: "https://10.100.0.2:3100".to_string(),
            private_address: "10.100.0.2".to_string(),
            public_endpoint: Some("203.0.113.50:51820".to_string()),
            wg_public_key: Some("pubkey123".to_string()),
            role: "worker".to_string(),
            status: "active".to_string(),
            labels: serde_json::json!({}),
            capacity: serde_json::json!({}),
            last_heartbeat: Some(chrono::Utc::now()),
            edge_public_key: None,
            compute_cidr: None,
            underlay_address: None,
            mesh_wg_public_key: None,
            mesh_wg_endpoint: None,
            mesh_wg_address: None,
            failover_at: None,
            drain_requested_at: None,
            dns_resolver_running: None,
            dns_resolver_tasks_alive: None,
            dns_resolver_last_sync_at: None,
            dns_resolver_consecutive_failures: 0,
            dns_resolver_last_error: None,
            dns_resolver_record_count: None,
            deployments_without_resolver: None,
            build_limits: None,
            public_ingress_enabled: false,
            public_ingress_running: None,
            public_ingress_last_error: None,
            public_ingress_certificate_count: None,
            public_ingress_route_count: None,
            public_ingress_unsupported_route_count: None,
            public_ingress_unsupported_reasons: serde_json::json!([]),
            public_ingress_lease_secs: None,
            occupied_ranges: None,
            overlay_status: None,
            overlay_last_error: None,
            overlay_ready_cidr: None,
            overlay_remediation: None,
            overlay_network_name: None,
            reported_labels: None,
            overlay_vxlan_vni: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    /// Build a register request with sensible defaults for tests.
    pub(super) fn register_req(name: &str, token_hash: &str, address: &str) -> RegisterNodeRequest {
        RegisterNodeRequest {
            architecture: None,
            name: name.to_string(),
            token_hash: token_hash.to_string(),
            token_encrypted: None,
            address: address.to_string(),
            private_address: "10.100.0.2".to_string(),
            public_endpoint: None,
            wg_public_key: None,
            role: "worker".to_string(),
            labels: serde_json::json!({}),
            edge_public_key: None,
            prior_token_hash: None,
            name_bound: false,
        }
    }

    #[tokio::test]
    async fn test_register_validates_empty_name() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let service = NodeService::new(Arc::new(db));

        let result = service
            .register(register_req("", "hash", "https://10.100.0.2:3100"))
            .await;

        assert!(matches!(result.unwrap_err(), NodeError::Validation { .. }));
    }

    #[tokio::test]
    async fn test_register_validates_empty_address() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let service = NodeService::new(Arc::new(db));

        let result = service.register(register_req("worker-1", "hash", "")).await;

        assert!(matches!(result.unwrap_err(), NodeError::Validation { .. }));
    }

    /// Queue the results of `remove`'s first step: the DNS generation lock,
    /// then deleting the node's DNS records (none here, so no bump follows).
    /// The statements every removal runs first: the node placement lock,
    /// then the DNS registry's generation read and endpoint delete.
    fn with_no_dns_records(db: MockDatabase) -> MockDatabase {
        db.append_exec_results(vec![sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .append_query_results(vec![vec![std::collections::BTreeMap::from([(
            "current".to_string(),
            sea_orm::Value::BigInt(Some(5)),
        )])]])
        .append_exec_results(vec![sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 0,
        }])
    }

    /// ADR-048: a node that still hosts sandboxes is not removed — its
    /// sandboxes would otherwise be silently re-homed to the control plane
    /// by `ON DELETE SET NULL`.
    #[tokio::test]
    async fn test_remove_refuses_node_with_live_sandboxes() {
        let db = with_no_dns_records(MockDatabase::new(DatabaseBackend::Postgres))
            .append_query_results(vec![vec![sample_node()]]) // FOR UPDATE lock
            .append_query_results(vec![vec![std::collections::BTreeMap::from([(
                "num_items".to_string(),
                sea_orm::Value::BigInt(Some(2)),
            )])]])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let err = service.remove(1).await.unwrap_err();
        assert!(
            matches!(
                err,
                NodeError::HasLiveSandboxes {
                    node_id: 1,
                    ref node_name,
                    count: 2
                } if node_name == "worker-1"
            ),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn test_remove_deletes_node_without_sandboxes() {
        let db = with_no_dns_records(MockDatabase::new(DatabaseBackend::Postgres))
            .append_query_results(vec![vec![sample_node()]]) // FOR UPDATE lock
            .append_query_results(vec![vec![std::collections::BTreeMap::from([(
                "num_items".to_string(),
                sea_orm::Value::BigInt(Some(0)),
            )])]])
            // no managed service or cluster member on the node
            .append_query_results(vec![Vec::<external_services::Model>::new()])
            // nothing serving on the node under the lock
            .append_query_results(vec![vec![count_row(0)]])
            // no Compose stack lives on the node
            .append_query_results(vec![Vec::<temps_entities::compose_placements::Model>::new()])
            // no environment or project targets the node
            .append_query_results(vec![Vec::<environments::Model>::new()])
            .append_query_results(vec![Vec::<projects::Model>::new()])
            // orphan any unconfirmed containers (none here)
            .append_exec_results(vec![sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 0,
            }])
            // drop the node's alert rules (none here)
            .append_exec_results(vec![sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 0,
            }])
            // lock/remove stale runtimes, remove authorities, finish outbox work
            .append_exec_results(vec![
                sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 0,
                };
                4
            ])
            // re-anchor clusters created on the node (none here)
            .append_exec_results(vec![sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 0,
            }])
            .append_exec_results(vec![sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let removal = service.remove(1).await.unwrap();
        assert!(removal.placements_updated.is_empty());
    }

    /// A node that is still a Compose stack's home is never removed: the
    /// stack's volumes are there, and the refusal names its environment.
    #[tokio::test]
    async fn test_remove_refuses_a_node_that_is_a_compose_stack_home() {
        let now = chrono::Utc::now();
        let db = with_no_dns_records(MockDatabase::new(DatabaseBackend::Postgres))
            .append_query_results(vec![vec![sample_node()]]) // FOR UPDATE lock
            .append_query_results(vec![vec![std::collections::BTreeMap::from([(
                "num_items".to_string(),
                sea_orm::Value::BigInt(Some(0)),
            )])]])
            // no managed service or cluster member on the node
            .append_query_results(vec![Vec::<external_services::Model>::new()])
            .append_query_results(vec![vec![count_row(0)]])
            // The placement joined with its live environment.
            .append_query_results(vec![vec![(
                temps_entities::compose_placements::Model {
                    environment_id: 42,
                    node_id: Some(1),
                    pinned_at: now,
                    vacate_pending: false,
                    vacate_node_id: None,
                    updated_at: now,
                },
                sample_environment(42, 7, None),
            )]])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let err = service.remove(1).await.unwrap_err();
        assert!(
            matches!(
                err,
                NodeError::HostsComposeStacks { node_id: 1, count: 1, ref environment_ids, .. }
                    if environment_ids == "42"
            ),
            "{err:?}"
        );
        assert!(err.to_string().contains("Move each stack"), "{err}");
    }

    /// A stack whose move away from the node has not been deployed yet still
    /// runs there; removing the node would leave it running with nothing to
    /// stop it.
    #[tokio::test]
    async fn test_remove_refuses_a_node_a_compose_stack_is_moving_away_from() {
        let now = chrono::Utc::now();
        let db = with_no_dns_records(MockDatabase::new(DatabaseBackend::Postgres))
            .append_query_results(vec![vec![sample_node()]]) // FOR UPDATE lock
            .append_query_results(vec![vec![std::collections::BTreeMap::from([(
                "num_items".to_string(),
                sea_orm::Value::BigInt(Some(0)),
            )])]])
            // no managed service or cluster member on the node
            .append_query_results(vec![Vec::<external_services::Model>::new()])
            .append_query_results(vec![vec![count_row(0)]])
            // The placement joined with its live environment.
            .append_query_results(vec![vec![(
                temps_entities::compose_placements::Model {
                    environment_id: 43,
                    node_id: None,
                    pinned_at: now,
                    vacate_pending: true,
                    vacate_node_id: Some(1),
                    updated_at: now,
                },
                sample_environment(43, 7, None),
            )]])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let err = service.remove(1).await.unwrap_err();
        assert!(
            matches!(
                err,
                NodeError::HostsComposeStacks { node_id: 1, count: 1, ref environment_ids, .. }
                    if environment_ids == "43"
            ),
            "{err:?}"
        );
        assert!(err.to_string().contains("moving away"), "{err}");
    }

    /// A deployment that placed a container on the node after the caller
    /// checked must not have it orphaned: the check is repeated under the
    /// node lock and refuses.
    #[tokio::test]
    async fn test_remove_refuses_a_container_placed_after_the_check() {
        let db = with_no_dns_records(MockDatabase::new(DatabaseBackend::Postgres))
            .append_query_results(vec![vec![sample_node()]]) // FOR UPDATE lock
            .append_query_results(vec![vec![count_row(0)]]) // no live sandboxes
            .append_query_results(vec![Vec::<external_services::Model>::new()]) // no managed services
            .append_query_results(vec![vec![count_row(1)]]) // one serving container
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let err = service.remove(1).await.unwrap_err();
        assert!(
            matches!(
                err,
                NodeError::StillServing {
                    node_id: 1,
                    count: 1,
                    ..
                }
            ),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn test_remove_unknown_node_is_not_found() {
        let db = with_no_dns_records(MockDatabase::new(DatabaseBackend::Postgres))
            .append_query_results(vec![Vec::<nodes::Model>::new()])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let err = service.remove(99).await.unwrap_err();
        assert!(
            matches!(err, NodeError::NotFoundById { node_id: 99 }),
            "{err:?}"
        );
    }

    /// A migrated Postgres for the tests below, or `None` when there is
    /// nothing to run against: no `TEMPS_TEST_DATABASE_URL` and no reachable
    /// Docker daemon. Every other setup failure (schema creation, a broken
    /// migration) panics, so the tests never pass without running.
    pub(super) async fn migrated_test_db() -> Option<temps_test_utils::TestDatabase> {
        if std::env::var("TEMPS_TEST_DATABASE_URL").is_err() {
            let docker_up = match bollard::Docker::connect_with_local_defaults() {
                Ok(docker) => docker.ping().await.is_ok(),
                Err(_) => false,
            };
            if !docker_up {
                println!("Docker not available and TEMPS_TEST_DATABASE_URL unset, skipping");
                return None;
            }
        }
        match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => Some(db),
            Err(e) => panic!("test database setup failed: {e}"),
        }
    }

    /// A deployment record pointing at `node_id`, as the internal DNS
    /// publisher writes it on every route reload.
    fn deployment_record(
        owner_id: i64,
        node_id: Option<i32>,
        ip: &str,
    ) -> temps_dns::EndpointDraft {
        temps_dns::EndpointDraft {
            fqdn: "production.app.temps.local".into(),
            record_type: temps_dns::services::RecordType::A,
            target_ip: Some(ip.into()),
            target_port: Some(80),
            ttl: 10,
            owner_kind: temps_dns::services::OwnerKind::Deployment,
            owner_id,
            node_id,
        }
    }

    /// A live project and one environment of it with `target_nodes` set.
    async fn seed_placement(
        db: &sea_orm::DatabaseConnection,
        slug: &str,
        project_targets: Option<Vec<i32>>,
        environment_targets: Option<Vec<i32>>,
    ) -> (temps_entities::projects::Model, environments::Model) {
        use temps_entities::deployment_config::DeploymentConfig;
        use temps_entities::{preset::Preset, upstream_config::UpstreamList};
        let config = |targets: Option<Vec<i32>>| {
            targets.map(|target_nodes| DeploymentConfig {
                target_nodes: Some(target_nodes),
                ..Default::default()
            })
        };
        let project = projects::ActiveModel {
            name: Set(format!("Project {slug}")),
            slug: Set(slug.to_string()),
            repo_owner: Set("owner".to_string()),
            repo_name: Set("repo".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(Preset::NextJs),
            directory: Set("/".to_string()),
            deployment_config: Set(config(project_targets)),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            is_deleted: Set(false),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            slug: Set(format!("{slug}-production")),
            host: Set(format!("{slug}.example.test")),
            subdomain: Set(format!("{slug}.example.test")),
            upstreams: Set(UpstreamList::default()),
            deployment_config: Set(config(environment_targets)),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        (project, environment)
    }

    /// A deleted environment's Compose stack was stopped when it was
    /// deleted; its placement is kept for a restore, and must not keep the
    /// node from ever being removed. A live one still refuses.
    #[tokio::test]
    async fn test_remove_releases_compose_placements_of_deleted_environments() {
        use sea_orm::ActiveModelTrait;
        use temps_entities::compose_placements;
        let Some(test_db) = migrated_test_db().await else {
            return;
        };
        let db = test_db.connection_arc();
        let service = NodeService::new(db.clone());
        let node = service
            .register(register_req("worker-1", "hash", "https://10.100.0.2:3100"))
            .await
            .unwrap();
        let (_, home_here) = seed_placement(db.as_ref(), "home-here", None, None).await;
        let (_, leaving_here) = seed_placement(db.as_ref(), "leaving-here", None, None).await;
        let (_, live) = seed_placement(db.as_ref(), "live", None, None).await;
        let placement = |environment_id, node_id, vacate_node_id: Option<i32>| {
            compose_placements::ActiveModel {
                environment_id: Set(environment_id),
                node_id: Set(node_id),
                pinned_at: Set(chrono::Utc::now()),
                vacate_pending: Set(vacate_node_id.is_some()),
                vacate_node_id: Set(vacate_node_id),
                updated_at: Set(chrono::Utc::now()),
            }
        };
        placement(home_here.id, Some(node.id), None)
            .insert(db.as_ref())
            .await
            .unwrap();
        placement(leaving_here.id, None, Some(node.id))
            .insert(db.as_ref())
            .await
            .unwrap();
        placement(live.id, Some(node.id), None)
            .insert(db.as_ref())
            .await
            .unwrap();
        for environment in [&home_here, &leaving_here] {
            let mut deleted: environments::ActiveModel = environment.clone().into();
            deleted.deleted_at = Set(Some(chrono::Utc::now()));
            deleted.update(db.as_ref()).await.unwrap();
        }

        // The live stack still holds the node.
        let error = service.remove(node.id).await.unwrap_err();
        assert!(
            matches!(
                error,
                NodeError::HostsComposeStacks { count: 1, ref environment_ids, .. }
                    if *environment_ids == live.id.to_string()
            ),
            "{error:?}"
        );

        // Once it has moved off, the deleted environments do not.
        compose_placements::Entity::delete_by_id(live.id)
            .exec(db.as_ref())
            .await
            .unwrap();
        service.remove(node.id).await.unwrap();
        assert!(compose_placements::Entity::find_by_id(home_here.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .is_none());
        let leaving = compose_placements::Entity::find_by_id(leaving_here.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(leaving.pending_vacate(), None);
        assert_eq!(leaving.node_id, None);
    }

    /// A node recorded as lost does not hold its Compose stacks hostage:
    /// their volumes went with it, a move off it could never tear the stack
    /// down there, and refusing would leave the node unremovable. Both a
    /// stack at home there and one moving away are released and reported.
    /// While the node still heartbeats, the refusal stands.
    #[tokio::test]
    async fn test_remove_as_lost_releases_live_compose_placements_of_an_unreachable_node() {
        use sea_orm::ActiveModelTrait;
        use temps_entities::compose_placements;
        let Some(test_db) = migrated_test_db().await else {
            return;
        };
        let db = test_db.connection_arc();
        let service = NodeService::new(db.clone());
        let node = service
            .register(register_req(
                "worker-gone",
                "hash",
                "https://10.100.0.2:3100",
            ))
            .await
            .unwrap();
        let (_, at_home) = seed_placement(db.as_ref(), "at-home", None, None).await;
        let (_, moving_away) = seed_placement(db.as_ref(), "moving-away", None, None).await;
        let mut source_request =
            register_req("worker-source", "source-hash", "https://10.100.0.3:3100");
        source_request.private_address = "10.100.0.3".to_string();
        let source = service.register(source_request).await.unwrap();
        let (_, from_worker) = seed_placement(db.as_ref(), "from-worker", None, None).await;
        let (_, from_local) = seed_placement(db.as_ref(), "from-local", None, None).await;
        for (environment_id, node_id, vacate_pending, vacate_node_id) in [
            (at_home.id, Some(node.id), false, None),
            (moving_away.id, None, true, Some(node.id)),
            (from_worker.id, Some(node.id), true, Some(source.id)),
            (from_local.id, Some(node.id), true, None),
        ] {
            compose_placements::ActiveModel {
                environment_id: Set(environment_id),
                node_id: Set(node_id),
                pinned_at: Set(chrono::Utc::now()),
                vacate_pending: Set(vacate_pending),
                vacate_node_id: Set(vacate_node_id),
                updated_at: Set(chrono::Utc::now()),
            }
            .insert(db.as_ref())
            .await
            .unwrap();
        }
        let heartbeat = |seconds_ago: i64| {
            let mut row: nodes::ActiveModel = node.clone().into();
            row.last_heartbeat = Set(Some(
                chrono::Utc::now() - chrono::Duration::seconds(seconds_ago),
            ));
            row
        };

        // Still heartbeating: forcing does not discard the stacks' data.
        heartbeat(5).update(db.as_ref()).await.unwrap();
        let error = service
            .remove_with(node.id, ServingContainers::RecordLost)
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodeError::HostsComposeStacks { count: 4, .. }),
            "{error:?}"
        );

        // Silent past the threshold, without the operator's say-so: refused.
        heartbeat(NODE_HEARTBEAT_STALE_SECS + 30)
            .update(db.as_ref())
            .await
            .unwrap();
        let error = service.remove(node.id).await.unwrap_err();
        assert!(
            matches!(error, NodeError::HostsComposeStacks { count: 4, .. }),
            "{error:?}"
        );

        // Recorded as lost: only stacks that held data there are reported lost.
        let removal = service
            .remove_with(node.id, ServingContainers::RecordLost)
            .await
            .unwrap();
        let mut lost = removal.lost_environments;
        lost.sort();
        let mut expected = vec![
            compose_stack_lost_note(&at_home.name, at_home.id),
            compose_stack_lost_note(&moving_away.name, moving_away.id),
        ];
        expected.sort();
        assert_eq!(lost, expected);
        assert!(nodes::Entity::find_by_id(node.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .is_none());
        assert!(compose_placements::Entity::find_by_id(at_home.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .is_none());
        let moving = compose_placements::Entity::find_by_id(moving_away.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(moving.pending_vacate(), None);
        assert_eq!(moving.node_id, None);
        // Removing the pending destination preserves both worker and local
        // source homes, so the next deploy cannot start an untracked copy.
        for (environment_id, expected_home) in
            [(from_worker.id, Some(source.id)), (from_local.id, None)]
        {
            let restored = compose_placements::Entity::find_by_id(environment_id)
                .one(db.as_ref())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(restored.node_id, expected_home);
            assert_eq!(restored.pending_vacate(), None);
        }
    }

    fn stored_targets(environment: &environments::Model) -> Option<Vec<i32>> {
        environment
            .deployment_config
            .as_ref()
            .and_then(|config| config.target_nodes.clone())
    }

    /// ADR 056: the heartbeat stores the overlay state and occupied ranges,
    /// keeps the applied allocation once reported ready, and moves a
    /// never-applied allocation off the node's own occupied ranges.
    #[tokio::test]
    async fn heartbeat_persists_overlay_status_and_moves_an_unapplied_colliding_allocation() {
        use sea_orm::ConnectionTrait;
        let Some(test_db) = migrated_test_db().await else {
            return;
        };
        let db = test_db.connection_arc();
        db.execute_unprepared(
            "UPDATE network_config SET compute_pool_cidr = '10.202.0.0/16', \
             subnet_prefix_len = 24, wireguard_cidr = '10.201.0.0/16' WHERE id = 1",
        )
        .await
        .unwrap();
        let service = NodeService::new(db.clone());
        let node = service
            .register(register_req("worker-1", "hash", "https://10.100.0.2:3100"))
            .await
            .unwrap();
        db.execute_unprepared(&format!(
            "UPDATE nodes SET compute_cidr = '10.202.0.0/24' WHERE id = {}",
            node.id
        ))
        .await
        .unwrap();
        let beat =
            |overlay: Option<OverlayHeartbeatUpdate>,
             occupied: Option<Vec<temps_network::occupied::OccupiedRange>>| {
                HeartbeatRequest {
                    deployments_without_resolver: None,
                    architecture: None,
                    capacity: serde_json::json!({}),
                    labels: None,
                    dns_resolver: None,
                    docker_socket_projects: None,
                    public_ingress: None,
                    overlay,
                    occupied_ranges: occupied,
                    overlay_vxlan_vni: Some(42),
                }
            };
        let collision = "overlay subnet 10.202.0.0/24, which this node routes, overlaps Docker \
                         network 'shop_default' (10.202.0.0/20). Fix: ...";

        service
            .heartbeat(
                node.id,
                beat(
                    Some(OverlayHeartbeatUpdate {
                        ready: false,
                        compute_cidr: Some("10.202.0.0/24".parse().unwrap()),
                        last_error: Some(collision.into()),
                    }),
                    Some(vec![temps_network::occupied::OccupiedRange::docker(
                        "10.202.0.0/20".parse().unwrap(),
                        "shop_default",
                    )]),
                ),
            )
            .await
            .unwrap();
        let stored = service.get_by_id(node.id).await.unwrap();
        assert_eq!(stored.overlay_status.as_deref(), Some(OVERLAY_UNAVAILABLE));
        assert_eq!(stored.overlay_last_error.as_deref(), Some(collision));
        assert_eq!(stored.overlay_ready_cidr, None);
        assert_eq!(
            stored.occupied_ranges,
            Some(serde_json::json!([
                {"cidr": "10.202.0.0/20", "source": "docker", "name": "shop_default"}
            ]))
        );
        let moved: ipnet::Ipv4Net = stored.compute_cidr.as_deref().unwrap().parse().unwrap();
        let occupied: ipnet::Ipv4Net = "10.202.0.0/20".parse().unwrap();
        assert!(
            !occupied.contains(&moved.network()),
            "the never-applied allocation moved off the occupied range, got {moved}"
        );
        assert!(
            stored
                .overlay_remediation
                .as_deref()
                .is_some_and(|note| note.contains("moved from 10.202.0.0/24")),
            "{:?}",
            stored.overlay_remediation
        );

        // A heartbeat sent before the move, ready on the old subnet: never
        // recorded as applied, so it cannot make the new one look free.
        service
            .heartbeat(
                node.id,
                beat(
                    Some(OverlayHeartbeatUpdate {
                        ready: true,
                        compute_cidr: Some("10.202.0.0/24".parse().unwrap()),
                        last_error: None,
                    }),
                    None,
                ),
            )
            .await
            .unwrap();
        let stored = service.get_by_id(node.id).await.unwrap();
        assert_eq!(stored.overlay_ready_cidr, None);
        assert_eq!(stored.compute_cidr, Some(moved.to_string()));

        // Up on the new allocation: ready, error cleared, recorded as applied.
        service
            .heartbeat(
                node.id,
                beat(
                    Some(OverlayHeartbeatUpdate {
                        ready: true,
                        compute_cidr: Some(moved),
                        last_error: None,
                    }),
                    None,
                ),
            )
            .await
            .unwrap();
        let stored = service.get_by_id(node.id).await.unwrap();
        assert_eq!(stored.overlay_status.as_deref(), Some(OVERLAY_READY));
        assert_eq!(stored.overlay_last_error, None);
        assert_eq!(stored.overlay_ready_cidr, Some(moved.to_string()));
        assert!(stored.occupied_ranges.is_some(), "absent ranges are kept");

        // A later failure keeps the applied allocation recorded, so it is
        // never moved automatically and keeps locking the pool.
        service
            .heartbeat(
                node.id,
                beat(
                    Some(OverlayHeartbeatUpdate {
                        ready: false,
                        compute_cidr: Some(moved),
                        last_error: Some("peer route collides".into()),
                    }),
                    Some(vec![temps_network::occupied::OccupiedRange::route(
                        moved, "wg-corp",
                    )]),
                ),
            )
            .await
            .unwrap();
        let stored = service.get_by_id(node.id).await.unwrap();
        assert_eq!(stored.overlay_status.as_deref(), Some(OVERLAY_UNAVAILABLE));
        assert_eq!(stored.overlay_ready_cidr, Some(moved.to_string()));
        assert_eq!(
            stored.compute_cidr,
            Some(moved.to_string()),
            "applied: not moved"
        );

        // An agent that does not report the overlay leaves it untouched.
        service.heartbeat(node.id, beat(None, None)).await.unwrap();
        let stored = service.get_by_id(node.id).await.unwrap();
        assert_eq!(stored.overlay_status.as_deref(), Some(OVERLAY_UNAVAILABLE));
        assert_eq!(
            stored.overlay_last_error.as_deref(),
            Some("peer route collides")
        );
    }

    /// #1390: the removed node's ID used to stay in `target_nodes`, so the
    /// placement silently stopped targeting the machine once it rejoined
    /// under a new ID.
    #[tokio::test]
    async fn removing_a_node_takes_it_out_of_every_placement_and_reports_them() {
        let Some(test_db) = migrated_test_db().await else {
            return;
        };
        let db = test_db.connection_arc();
        let service = NodeService::new(db.clone());
        let first = service
            .register(register_req("worker-1", "hash", "https://10.100.0.2:3100"))
            .await
            .unwrap();
        let mut second_request = register_req("worker-2", "hash-2", "https://10.100.0.3:3100");
        second_request.private_address = "10.100.0.3".to_string();
        let second = service.register(second_request).await.unwrap();
        let (a, b) = (first.id, second.id);

        let (shop, shop_production) =
            seed_placement(db.as_ref(), "shop", Some(vec![a, b]), Some(vec![0, a, b])).await;
        let (_, untouched) = seed_placement(db.as_ref(), "blog", None, Some(vec![0, a])).await;

        let removal = service.remove(b).await.unwrap();

        let mut reported: Vec<(Option<i32>, Vec<i32>)> = removal
            .placements_updated
            .iter()
            .map(|p| (p.environment_id, p.target_nodes.clone()))
            .collect();
        reported.sort();
        assert_eq!(
            reported,
            vec![(None, vec![a]), (Some(shop_production.id), vec![0, a])]
        );
        let production = environments::Entity::find_by_id(shop_production.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored_targets(&production), Some(vec![0, a]));
        let project = projects::Entity::find_by_id(shop.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            project.deployment_config.and_then(|c| c.target_nodes),
            Some(vec![a])
        );
        let blog = environments::Entity::find_by_id(untouched.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored_targets(&blog), Some(vec![0, a]), "not targeting it");
    }

    /// ADR-055 phase 6: the sandbox driver mode columns are gone from the
    /// real schema, nodes register and load without them, and the drop
    /// migration's `down` and `up` are both real.
    #[tokio::test]
    async fn sandbox_driver_mode_columns_are_dropped_and_down_restores_them() {
        use sea_orm::ConnectionTrait;
        let Some(test_db) = migrated_test_db().await else {
            return;
        };
        let db = test_db.connection_arc();
        let service = NodeService::new(db.clone());
        let worker = service
            .register(register_req("worker-1", "hash", "https://10.100.0.2:3100"))
            .await
            .unwrap();
        assert_eq!(service.get_by_id(worker.id).await.unwrap().name, "worker-1");
        for sql in [
            "SELECT sandbox_driver_mode FROM nodes",
            "SELECT control_plane_sandbox_driver_mode FROM network_config",
        ] {
            assert!(
                db.execute_unprepared(sql).await.is_err(),
                "column still exists: {sql}"
            );
        }

        db.execute_unprepared(temps_migrations::DROP_SANDBOX_DRIVER_MODE_DOWN_SQL)
            .await
            .expect("down");
        for sql in [
            "SELECT sandbox_driver_mode FROM nodes WHERE sandbox_driver_mode = 'legacy'",
            "SELECT control_plane_sandbox_driver_mode FROM network_config \
             WHERE control_plane_sandbox_driver_mode = 'legacy'",
        ] {
            db.execute_unprepared(sql)
                .await
                .unwrap_or_else(|e| panic!("down restores the column ({sql}): {e}"));
        }
        // The entity ignores the restored column, so a rolled-back schema
        // still loads nodes.
        assert_eq!(service.get_by_id(worker.id).await.unwrap().name, "worker-1");

        db.execute_unprepared(temps_migrations::DROP_SANDBOX_DRIVER_MODE_UP_SQL)
            .await
            .expect("up again");
        assert!(db
            .execute_unprepared("SELECT sandbox_driver_mode FROM nodes")
            .await
            .is_err());
    }

    /// Emptying a pinned placement would let it run on any node, so the
    /// removal is refused, names the environment, and changes nothing.
    #[tokio::test]
    async fn removing_the_only_target_of_a_placement_is_refused_and_changes_nothing() {
        let Some(test_db) = migrated_test_db().await else {
            return;
        };
        let db = test_db.connection_arc();
        let service = NodeService::new(db.clone());
        let node = service
            .register(register_req("worker-1", "hash", "https://10.100.0.2:3100"))
            .await
            .unwrap();
        let (_, pinned) = seed_placement(db.as_ref(), "pinned", None, Some(vec![node.id])).await;
        let (_, shared) = seed_placement(db.as_ref(), "shared", None, Some(vec![0, node.id])).await;

        let only_here = service.placements_pinned_only_to(node.id).await.unwrap();
        assert_eq!(
            only_here
                .iter()
                .map(|p| p.environment_id)
                .collect::<Vec<_>>(),
            vec![Some(pinned.id)]
        );

        let error = service.remove(node.id).await.unwrap_err();
        match &error {
            NodeError::OnlyPlacementTarget { placements, .. } => {
                assert_eq!(placements.len(), 1);
                assert_eq!(placements[0].environment_id, Some(pinned.id));
            }
            other => panic!("expected OnlyPlacementTarget, got {other:?}"),
        }
        let message = error.to_string();
        assert!(
            message.contains("environment 'production'") && message.contains("Project pinned"),
            "{message}"
        );

        assert!(nodes::Entity::find_by_id(node.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .is_some());
        let shared = environments::Entity::find_by_id(shared.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored_targets(&shared), Some(vec![0, node.id]));
    }

    #[tokio::test]
    async fn test_remove_deletes_the_nodes_dns_records() {
        let Some(test_db) = migrated_test_db().await else {
            return;
        };
        let db = test_db.connection_arc();
        let service = NodeService::new(db.clone());
        let registry = temps_dns::DnsRegistry::new(db.clone());
        let node = service
            .register(register_req("worker-1", "hash", "https://10.100.0.2:3100"))
            .await
            .unwrap();

        // One record on the worker, one on the control plane (no node).
        registry
            .replace_endpoints_for_owner(
                temps_dns::services::OwnerKind::Deployment,
                7,
                &[
                    deployment_record(7, Some(node.id), "172.20.1.1"),
                    deployment_record(7, None, "172.20.0.1"),
                ],
            )
            .await
            .unwrap();
        let before = registry.get_full_zone().await.unwrap().generation;

        service.remove(node.id).await.unwrap();

        let zone = registry.get_full_zone().await.unwrap();
        let ips: Vec<_> = zone.records.iter().map(|r| r.target_ip.clone()).collect();
        assert_eq!(
            ips,
            vec![Some("172.20.0.1".to_string())],
            "only the removed node's record is gone"
        );
        assert!(
            zone.generation > before,
            "resolvers must see the removal as a new generation"
        );
    }

    /// A managed service row of `topology`, placed on `node_id`.
    async fn seed_service(
        db: &sea_orm::DatabaseConnection,
        name: &str,
        topology: &str,
        node_id: Option<i32>,
    ) -> external_services::Model {
        external_services::ActiveModel {
            name: Set(name.to_string()),
            service_type: Set("postgres".to_string()),
            status: Set("running".to_string()),
            topology: Set(topology.to_string()),
            node_id: Set(node_id),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap()
    }

    /// ADR-055 phase 0: a node that hosts a database, directly or as a
    /// cluster member, cannot be removed. Removal used to succeed and the
    /// `ON DELETE SET NULL` on `external_services.node_id` silently moved
    /// the service onto the control plane, where no container exists.
    #[tokio::test]
    async fn test_remove_refuses_a_node_that_hosts_managed_services() {
        let Some(test_db) = migrated_test_db().await else {
            return;
        };
        let db = test_db.connection_arc();
        let service = NodeService::new(db.clone());
        let node = service
            .register(register_req("worker-db", "hash", "https://10.100.0.3:3100"))
            .await
            .unwrap();

        let standalone = seed_service(db.as_ref(), "orders-db", "standalone", Some(node.id)).await;
        // A cluster whose service row sits on the control plane but has a
        // member on the worker.
        let cluster = seed_service(db.as_ref(), "cache-cluster", "cluster", None).await;
        let member = service_members::ActiveModel {
            service_id: Set(cluster.id),
            node_id: Set(Some(node.id)),
            role: Set("replica".to_string()),
            container_name: Set("cache-cluster-1".to_string()),
            status: Set("running".to_string()),
            ordinal: Set(1),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        // A service elsewhere must not be listed.
        seed_service(db.as_ref(), "elsewhere-db", "standalone", None).await;

        let err = service.remove(node.id).await.unwrap_err();
        match &err {
            NodeError::HostsManagedServices {
                node_id, services, ..
            } => {
                assert_eq!(*node_id, node.id);
                let ids: Vec<_> = services.iter().map(|s| s.service_id).collect();
                assert_eq!(ids, vec![standalone.id, cluster.id]);
            }
            other => panic!("expected HostsManagedServices, got {other:?}"),
        }
        let message = err.to_string();
        assert!(
            message.contains("orders-db") && message.contains("cache-cluster"),
            "{message}"
        );

        // Nothing moved: the services still point at the node.
        let reloaded = external_services::Entity::find_by_id(standalone.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reloaded.node_id, Some(node.id));
        assert!(nodes::Entity::find_by_id(node.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .is_some());

        // Once both are gone from the node, it can be removed.
        service_members::Entity::delete_by_id(member.id)
            .exec(db.as_ref())
            .await
            .unwrap();
        external_services::Entity::delete_by_id(standalone.id)
            .exec(db.as_ref())
            .await
            .unwrap();
        service.remove(node.id).await.unwrap();
    }

    /// Regression: removing a node while a route reload republishes its DNS
    /// records used to deadlock. The publish held an endpoint row lock and
    /// waited on the node row (the `node_id` foreign key on its INSERT),
    /// while the node DELETE held the node row and its ON DELETE SET NULL
    /// cascade waited on that endpoint row. Postgres aborted the removal and
    /// the API answered 500.
    ///
    /// This replays the publish's statements by hand to pause it at the
    /// exact point where the cycle formed: after its DELETE, before its
    /// INSERT.
    #[tokio::test]
    async fn test_remove_does_not_deadlock_with_a_concurrent_dns_publish() {
        use sea_orm::ConnectionTrait;

        let Some(test_db) = migrated_test_db().await else {
            return;
        };
        let db = test_db.connection_arc();
        let service = Arc::new(NodeService::new(db.clone()));
        let registry = temps_dns::DnsRegistry::new(db.clone());
        let node = service
            .register(register_req("worker-1", "hash", "https://10.100.0.2:3100"))
            .await
            .unwrap();
        registry
            .replace_endpoints_for_owner(
                temps_dns::services::OwnerKind::Deployment,
                7,
                &[deployment_record(7, Some(node.id), "172.20.1.1")],
            )
            .await
            .unwrap();

        // The publish, paused after deleting the owner's old record.
        let publish = db.begin().await.unwrap();
        for sql in [
            "UPDATE dns_generation SET current = current + 1 WHERE id = 1",
            "DELETE FROM service_endpoints WHERE owner_kind = 'deployment' AND owner_id = 7",
        ] {
            publish
                .execute(sea_orm::Statement::from_string(
                    DatabaseBackend::Postgres,
                    sql.to_string(),
                ))
                .await
                .unwrap();
        }

        // The removal starts while the publish is in flight.
        let node_id = node.id;
        let removal = tokio::spawn({
            let service = service.clone();
            async move { service.remove(node_id).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        // The publish re-inserts the record for the node. Postgres'
        // deadlock_timeout is 1s, so a lock cycle surfaces well within this.
        let insert = format!(
            "INSERT INTO service_endpoints \
             (fqdn, record_type, target_ip, target_port, ttl, owner_kind, owner_id, node_id, \
              generation, created_at, updated_at) \
             VALUES ('production.app.temps.local', 'A', '172.20.1.1', 80, 10, 'deployment', 7, \
                     {node_id}, (SELECT current FROM dns_generation WHERE id = 1), now(), now())"
        );
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            publish.execute(sea_orm::Statement::from_string(
                DatabaseBackend::Postgres,
                insert,
            )),
        )
        .await
        .expect("publish INSERT must not hang")
        .expect("publish INSERT must not be chosen as a deadlock victim");
        publish.commit().await.unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(10), removal)
            .await
            .expect("node removal must not hang")
            .unwrap()
            .expect("node removal must not be chosen as a deadlock victim");

        // The removal ran after the publish committed, so it also removed the
        // record the publish had just written.
        let zone = registry.get_full_zone().await.unwrap();
        assert!(
            zone.records.is_empty(),
            "no record may point at a removed node: {:?}",
            zone.records
        );
    }

    /// A registration context on the public API, with no control-plane host.
    fn public_context() -> RegistrationContext {
        RegistrationContext::default()
    }

    /// A registration of `name` whose address and private address are both
    /// `address`.
    fn register_at(name: &str, address: &str) -> RegisterNodeRequest {
        let mut request = register_req(
            name,
            &format!("hash-{name}"),
            &format!("https://{address}:3100"),
        );
        request.private_address = address.to_string();
        request
    }

    #[tokio::test]
    async fn the_reserved_control_plane_name_is_refused_before_any_database_work() {
        // An empty mock: any query would fail the test with a database error.
        let service = NodeService::new(Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres).into_connection(),
        ));
        let reserved = temps_core::node_pki::CONTROL_PLANE_SERVER_NAME;

        // As a name it is longer than any node name may be.
        let error = service
            .register_with_context(register_at(reserved, "10.100.0.2"), &public_context())
            .await
            .unwrap_err();
        assert!(matches!(error, NodeError::Validation { .. }), "{error:?}");

        // As an address (any case, with a root dot), through the service
        // without the handler's IP validation.
        let mut request = register_at("worker-1", "10.100.0.2");
        request.address = format!("https://{}.:3100", reserved.to_uppercase());
        let error = service
            .register_with_context(request, &public_context())
            .await
            .unwrap_err();
        assert!(
            matches!(
                &error,
                NodeError::ControlPlaneIdentity { role, .. } if role == "reserved TLS server name"
            ),
            "{error:?}"
        );
    }

    /// While the mesh is off, its pool (the default one here) is reserved
    /// all the same: the control plane's future mesh address and every other
    /// address in it, as a name, address or private address.
    #[tokio::test]
    async fn registration_reserves_the_mesh_pool_while_the_mesh_is_off() {
        let Some(test_db) = migrated_test_db().await else {
            return;
        };
        let db = test_db.connection_arc();
        assert!(temps_network::mesh::load_settings(db.as_ref())
            .await
            .unwrap()
            .is_none());
        let service = NodeService::new(db.clone());

        let error = service
            .register_with_context(register_at("worker-1", "10.201.0.1"), &public_context())
            .await
            .unwrap_err();
        assert!(
            matches!(
                &error,
                NodeError::ControlPlaneIdentity { claimed, role }
                    if claimed == "10.201.0.1" && role == "mesh address"
            ),
            "{error:?}"
        );

        let mut named = register_at("10.201.4.4", "10.100.0.2");
        named.name = "10.201.4.4".into();
        let mut private = register_at("worker-2", "10.100.0.3");
        private.private_address = "10.201.9.9".into();
        for request in [named, private] {
            let error = service
                .register_with_context(request, &public_context())
                .await
                .unwrap_err();
            assert!(
                matches!(
                    &error,
                    NodeError::MeshIdentityReserved {
                        holder: temps_network::mesh::MeshIdentityHolder::Pool { .. },
                        ..
                    }
                ),
                "{error:?}"
            );
            assert!(error.to_string().contains("10.201.0.0/16"), "{error}");
        }

        // Outside the pool registers as before.
        service
            .register_with_context(register_at("worker-3", "10.100.0.4"), &public_context())
            .await
            .unwrap();
    }

    /// Another member's mesh address, or one a pending pairing reserved, is
    /// refused even when it lies outside the current pool (rows written
    /// before the pool was frozen for pending pairings).
    #[tokio::test]
    async fn registration_refuses_another_members_mesh_address() {
        use sea_orm::ConnectionTrait;
        let Some(test_db) = migrated_test_db().await else {
            return;
        };
        let db = test_db.connection_arc();
        let service = NodeService::new(db.clone());
        db.execute_unprepared(
            "UPDATE network_config SET wireguard_cidr = '10.203.0.0/16' WHERE id = 1",
        )
        .await
        .unwrap();

        let member = service
            .register_with_context(register_at("worker-1", "10.100.0.2"), &public_context())
            .await
            .unwrap();
        let mut active: nodes::ActiveModel = member.clone().into();
        active.mesh_wg_address = Set(Some("10.201.0.5".into()));
        active.update(db.as_ref()).await.unwrap();

        let error = service
            .register_with_context(register_at("worker-2", "10.201.0.5"), &public_context())
            .await
            .unwrap_err();
        assert!(
            matches!(
                &error,
                NodeError::MeshIdentityReserved {
                    holder: temps_network::mesh::MeshIdentityHolder::Node { node_id, .. },
                    ..
                } if *node_id == member.id
            ),
            "{error:?}"
        );

        let now = chrono::Utc::now();
        let token = temps_entities::node_enrollment_tokens::ActiveModel {
            token_hash: Set("hash-edge-1".into()),
            max_uses: Set(1),
            used_count: Set(0),
            expires_at: Set(now + chrono::Duration::minutes(30)),
            bound_node_name: Set(Some("edge-1".into())),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let pairing = temps_entities::node_pairings::ActiveModel {
            pairing_id: Set("pairing-edge-1".into()),
            name: Set("edge-1".into()),
            node_endpoint: Set(Some("10.100.0.9:51820".into())),
            mesh_address: Set("10.201.0.6".into()),
            secret_encrypted: Set("encrypted".into()),
            enrollment_token_id: Set(token.id),
            status: Set(temps_network::pairing::STATUS_WAITING.into()),
            expires_at: Set(now + chrono::Duration::minutes(30)),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let error = service
            .register_with_context(register_at("worker-3", "10.201.0.6"), &public_context())
            .await
            .unwrap_err();
        assert!(
            matches!(
                &error,
                NodeError::MeshIdentityReserved {
                    holder: temps_network::mesh::MeshIdentityHolder::Pairing { pairing_id, .. },
                    ..
                } if *pairing_id == pairing.id
            ),
            "{error:?}"
        );
    }

    /// ADR 048: a pairing's enrollment token is accepted only over the mesh
    /// node API, from the address the pairing reserved.
    #[tokio::test]
    async fn a_pairing_token_is_redeemed_only_from_the_pairings_mesh_address() {
        use base64::Engine;
        let Some(test_db) = migrated_test_db().await else {
            return;
        };
        let db = test_db.connection_arc();
        let service = NodeService::new(db.clone());
        temps_network::mesh::enable(db.as_ref(), None, None, None)
            .await
            .unwrap();
        let now = chrono::Utc::now();
        let token = temps_entities::node_enrollment_tokens::ActiveModel {
            token_hash: Set("hash-edge-1".into()),
            max_uses: Set(1),
            used_count: Set(0),
            expires_at: Set(now + chrono::Duration::minutes(30)),
            bound_node_name: Set(Some("edge-1".into())),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let pairing = temps_network::pairing::create(
            db.as_ref(),
            temps_network::pairing::NewPairing {
                pairing_id: "pairing-edge-1".into(),
                name: "edge-1".into(),
                node_endpoint: "10.100.0.9:51820".parse().unwrap(),
                secret_encrypted: "encrypted".into(),
                enrollment_token_id: token.id,
                expires_at: now + chrono::Duration::minutes(30),
                created_by_user_id: None,
            },
        )
        .await
        .unwrap();
        let key = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        temps_network::pairing::record_key(db.as_ref(), pairing.id, &key)
            .await
            .unwrap();
        let reserved: std::net::IpAddr = pairing.mesh_address.parse().unwrap();
        let context = |node_api_peer: Option<std::net::IpAddr>| RegistrationContext {
            pairing_token_id: Some(token.id),
            control_plane_hosts: Vec::new(),
            node_api_peer,
        };

        for peer in [None, Some("10.201.0.200".parse().unwrap())] {
            let error = service
                .register_with_context(register_at("edge-1", "10.100.0.9"), &context(peer))
                .await
                .unwrap_err();
            assert!(
                matches!(
                    &error,
                    NodeError::PairingSourceRefused { pairing_id, token_id, .. }
                        if *pairing_id == pairing.id && *token_id == token.id
                ),
                "{peer:?}: {error:?}"
            );
        }
        // Nothing was registered by the refused attempts.
        assert!(service.get_by_name("edge-1").await.is_err());

        let node = service
            .register_with_context(
                register_at("edge-1", "10.100.0.9"),
                &context(Some(reserved)),
            )
            .await
            .expect("the paired node registers from its reserved mesh address");
        let linked = temps_network::pairing::get(db.as_ref(), pairing.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(linked.node_id, Some(node.id));
        assert_eq!(linked.status, temps_network::pairing::STATUS_COMPLETED);
    }

    /// ADR 055: a worker that joined outbound only registers under the mesh
    /// address its pairing reserved. That one pool address is accepted, and
    /// only for a registration through that pairing from that address; every
    /// other mesh identity stays refused.
    #[tokio::test]
    async fn an_outbound_worker_registers_under_its_own_mesh_address_only() {
        use base64::Engine;
        use temps_network::mesh::MeshIdentityHolder;
        let Some(test_db) = migrated_test_db().await else {
            return;
        };
        let db = test_db.connection_arc();
        let service = NodeService::new(db.clone());
        temps_network::mesh::enable(db.as_ref(), Some("10.201.0.0/24"), None, None)
            .await
            .unwrap();
        let now = chrono::Utc::now();
        let token = |name: &str| temps_entities::node_enrollment_tokens::ActiveModel {
            token_hash: Set(format!("hash-{name}")),
            max_uses: Set(1),
            used_count: Set(0),
            expires_at: Set(now + chrono::Duration::minutes(30)),
            bound_node_name: Set(Some(name.into())),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
        let outbound =
            |name: &str, token_id: i32, seed: u8| temps_network::pairing::NewOutboundPairing {
                pairing_id: format!("pairing-{name}"),
                name: name.into(),
                public_key: base64::engine::general_purpose::STANDARD.encode([seed; 32]),
                secret_encrypted: "encrypted".into(),
                enrollment_token_id: token_id,
                expires_at: now + chrono::Duration::minutes(30),
                created_by_user_id: None,
            };
        let token_a = token("edge-1").insert(db.as_ref()).await.unwrap();
        let token_b = token("edge-2").insert(db.as_ref()).await.unwrap();
        let pairing =
            temps_network::pairing::create_outbound(db.as_ref(), outbound("edge-1", token_a.id, 7))
                .await
                .unwrap();
        let other =
            temps_network::pairing::create_outbound(db.as_ref(), outbound("edge-2", token_b.id, 8))
                .await
                .unwrap();
        assert_eq!(pairing.mesh_address, "10.201.0.2");
        assert_eq!(other.mesh_address, "10.201.0.3");
        let own: std::net::IpAddr = "10.201.0.2".parse().unwrap();
        let through_pairing = |node_api_peer: Option<std::net::IpAddr>| RegistrationContext {
            pairing_token_id: Some(token_a.id),
            control_plane_hosts: Vec::new(),
            node_api_peer,
        };

        // Without the pairing, the address is just a pool address.
        let error = service
            .register_with_context(register_at("edge-1", "10.201.0.2"), &public_context())
            .await
            .unwrap_err();
        assert!(
            matches!(
                &error,
                NodeError::MeshIdentityReserved {
                    holder: MeshIdentityHolder::Pool { .. },
                    ..
                }
            ),
            "{error:?}"
        );
        // Through the pairing but from anywhere else.
        for peer in [None, Some("10.201.0.3".parse().unwrap())] {
            let error = service
                .register_with_context(register_at("edge-1", "10.201.0.2"), &through_pairing(peer))
                .await
                .unwrap_err();
            assert!(
                matches!(&error, NodeError::PairingSourceRefused { .. }),
                "{peer:?}: {error:?}"
            );
        }
        // From its own address, claiming another pairing's address, another
        // pool address or the control plane's.
        for (claimed, expected) in [
            ("10.201.0.3", "pairing"),
            ("10.201.0.9", "pool"),
            ("10.201.0.1", "control plane"),
        ] {
            let mut request = register_at("edge-1", "10.201.0.2");
            request.address = format!("https://{claimed}:3100");
            let error = service
                .register_with_context(request, &through_pairing(Some(own)))
                .await
                .unwrap_err();
            let matched = match (&error, expected) {
                // Every pool address is refused as part of the pool before
                // its holder is looked up.
                (
                    NodeError::MeshIdentityReserved {
                        holder: MeshIdentityHolder::Pool { .. },
                        claimed,
                        ..
                    },
                    "pairing",
                ) => claimed == &other.mesh_address,
                (
                    NodeError::MeshIdentityReserved {
                        holder: MeshIdentityHolder::Pool { .. },
                        ..
                    },
                    "pool",
                ) => true,
                (NodeError::ControlPlaneIdentity { role, .. }, "control plane") => {
                    role == "mesh address"
                }
                _ => false,
            };
            assert!(matched, "{claimed}: {error:?}");
        }
        // Its own address is never a name.
        let mut request = register_at("edge-1", "10.201.0.2");
        request.name = "10.201.0.2".into();
        assert!(service
            .register_with_context(request, &through_pairing(Some(own)))
            .await
            .is_err());
        assert!(service.get_by_name("edge-1").await.is_err());

        let node = service
            .register_with_context(
                register_at("edge-1", "10.201.0.2"),
                &through_pairing(Some(own)),
            )
            .await
            .expect("an outbound worker registers under its own mesh address");
        assert_eq!(node.private_address, "10.201.0.2");
        let node = service.get_by_name("edge-1").await.unwrap();
        assert_eq!(node.mesh_wg_address.as_deref(), Some("10.201.0.2"));
        assert_eq!(node.mesh_wg_endpoint, None);
        assert_eq!(
            temps_network::pairing::get(db.as_ref(), pairing.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            temps_network::pairing::STATUS_COMPLETED
        );
        // Another node can no longer claim it, pairing or not.
        let error = service
            .register_with_context(register_at("edge-3", "10.201.0.2"), &public_context())
            .await
            .unwrap_err();
        assert!(
            matches!(
                &error,
                NodeError::IdentityClaimed { .. } | NodeError::MeshIdentityReserved { .. }
            ),
            "{error:?}"
        );
    }

    /// Only undrain ends a drain: a worker restarted during its maintenance keeps it.
    #[tokio::test]
    async fn rejoining_keeps_a_drain_that_was_in_progress() {
        let mut offline = sample_node();
        offline.status = "offline".to_string();
        offline.drain_requested_at = Some(chrono::Utc::now());

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![offline]])
                .append_query_results(vec![Vec::<nodes::Model>::new()])
                .append_query_results(vec![vec![sample_node()]])
                .into_connection(),
        );
        let service = NodeService::new(db.clone());
        let mut request = register_req("worker-1", "new-hash", "https://10.100.0.3:3100");
        // The worker proves it is the node: it sends its current agent token.
        request.prior_token_hash = Some("hash123".to_string());
        service
            .register(request)
            .await
            .expect("an offline node may re-register with proof of its token");
        drop(service);

        let log = Arc::try_unwrap(db)
            .expect("service dropped its connection clone")
            .into_transaction_log();
        let update = log.last().expect("the update").statements()[0].sql.clone();
        // (`RETURNING` lists every column, so match the SET assignment.)
        assert!(!update.contains("\"drain_requested_at\" ="), "{update}");
        assert!(update.contains(STATUS_AFTER_REJOIN_SQL), "{update}");
    }

    #[tokio::test]
    async fn test_register_reconnect_offline_node_rebinds_with_proof() {
        // An offline node re-provisioned with new credentials is rebound when
        // the worker proves it is that node with its current agent token.
        let mut offline = sample_node();
        offline.status = "offline".to_string();

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![offline]]) // find by name
            .append_query_results(vec![Vec::<nodes::Model>::new()]) // identity guard: unclaimed
            .append_query_results(vec![vec![sample_node()]]) // update
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let mut request = register_req("worker-1", "new-hash", "https://10.100.0.3:3100");
        request.prior_token_hash = Some("hash123".to_string());
        let result = service.register(request).await;

        assert_eq!(result.expect("rebound with proof").name, "worker-1");
    }

    /// Against the real schema: a cluster created on node A whose members
    /// all run elsewhere does not hold A (inventory and removal guard), while
    /// a standalone service and a member-less cluster still do; removing A
    /// re-anchors the cluster onto a member's node instead of letting the
    /// foreign key set it to NULL (the control plane).
    #[tokio::test]
    async fn a_cluster_created_on_a_node_its_members_left_does_not_hold_it() {
        use sea_orm::{FromQueryResult, Statement};
        use temps_test_utils::TestDatabase;

        #[derive(FromQueryResult)]
        struct Id {
            id: i32,
        }
        #[derive(FromQueryResult)]
        struct Anchor {
            node_id: Option<i32>,
        }
        let database = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) => {
                eprintln!("test database unavailable, skipping: {error}");
                return;
            }
        };
        let conn = database.connection_arc();
        let c = conn.as_ref();
        let insert = |sql: String| async move {
            Id::find_by_statement(Statement::from_string(DatabaseBackend::Postgres, sql))
                .one(c)
                .await
                .expect("insert")
                .expect("returned id")
                .id
        };
        let node = |name: &'static str, address: &'static str| {
            insert(format!(
                "INSERT INTO nodes (name, token_hash, address, private_address, role, status, \
                     labels, capacity, created_at, updated_at) \
                 VALUES ('{name}', 'hash-{name}', 'https://{address}:3100', '{address}', \
                     'worker', 'offline', '{{}}'::jsonb, '{{}}'::jsonb, NOW(), NOW()) \
                 RETURNING id"
            ))
        };
        let gone = node("gone-1", "10.100.0.11").await;
        let other = node("other-1", "10.100.0.12").await;
        let service = |name: &'static str, topology: &'static str, node_id: i32| {
            insert(format!(
                "INSERT INTO external_services (name, service_type, status, topology, node_id, \
                     created_at, updated_at) \
                 VALUES ('{name}', 'postgres', 'running', '{topology}', {node_id}, NOW(), NOW()) \
                 RETURNING id"
            ))
        };
        let moved = service("orders", "cluster", gone).await;
        let empty_cluster = service("ledger", "cluster", gone).await;
        let standalone = service("cache", "standalone", gone).await;
        insert(format!(
            "INSERT INTO service_members (service_id, role, container_name, status, ordinal, \
                 node_id, created_at, updated_at) \
             VALUES ({moved}, 'replica', 'orders-node-2', 'running', 2, {other}, NOW(), NOW()) \
             RETURNING id"
        ))
        .await;

        let hosted: Vec<i32> = crate::services::hosted_services::hosted_services_on(c, gone)
            .await
            .expect("inventory")
            .into_iter()
            .map(|h| h.service_id)
            .collect();
        assert_eq!(hosted, vec![empty_cluster, standalone]);
        let on_other = crate::services::hosted_services::hosted_services_on(c, other)
            .await
            .expect("inventory");
        assert_eq!(on_other.len(), 1);
        assert_eq!(on_other[0].member.as_deref(), Some("orders-node-2"));

        let guarded: Vec<i32> = NodeService::managed_services_on(c, gone)
            .await
            .expect("guard")
            .into_iter()
            .map(|s| s.service_id)
            .collect();
        assert_eq!(guarded, vec![empty_cluster, standalone]);

        // Once the blocking ones are gone, the removal re-anchors the cluster.
        c.execute(Statement::from_string(
            DatabaseBackend::Postgres,
            format!("DELETE FROM external_services WHERE id IN ({empty_cluster}, {standalone})"),
        ))
        .await
        .expect("delete");
        assert!(NodeService::managed_services_on(c, gone)
            .await
            .expect("guard")
            .is_empty());
        assert_eq!(
            NodeService::reanchor_clusters_off(c, gone)
                .await
                .expect("re-anchor"),
            1
        );
        let anchor = Anchor::find_by_statement(Statement::from_string(
            DatabaseBackend::Postgres,
            format!("SELECT node_id FROM external_services WHERE id = {moved}"),
        ))
        .one(c)
        .await
        .expect("read")
        .expect("row");
        assert_eq!(anchor.node_id, Some(other));
    }

    /// F-node-9: a join whose answer was lost after the control plane
    /// stored its new token retries with that token, from a changed address
    /// and with the replaced token as its prior one: holding the stored
    /// token proves it is the node.
    #[tokio::test]
    async fn a_retry_with_the_token_already_stored_is_proven() {
        let mut node = sample_node();
        node.token_hash = "token-b-hash".to_string();

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node]]) // find by name
            .append_query_results(vec![Vec::<nodes::Model>::new()]) // unclaimed
            .append_query_results(vec![vec![sample_node()]]) // update
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let mut request = register_req("worker-1", "token-b-hash", "https://10.100.0.9:3100");
        request.prior_token_hash = Some("token-a-hash".to_string());
        let result = service.register(request).await;

        assert_eq!(result.expect("proven by the stored token").name, "worker-1");
    }

    /// F-node-9: a new machine with a dead node's hostname never takes over
    /// that node's ID and records, whatever the dead node's status. It is
    /// told to join as a new node, with a free name to use.
    #[tokio::test]
    async fn a_same_name_machine_without_proof_never_takes_over_a_dead_node() {
        for status in ["offline", "draining", "drained", "pending"] {
            let mut dead = sample_node();
            dead.status = status.to_string();
            dead.last_heartbeat = Some(chrono::Utc::now() - chrono::Duration::hours(6));

            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results(vec![vec![dead]]) // find by name
                    .append_query_results(vec![Vec::<nodes::Model>::new()]) // unclaimed
                    // Names already taken after "worker-1-".
                    .append_query_results(vec![vec![
                        name_row("worker-1-2"),
                        name_row("Worker-1-3"),
                    ]])
                    .into_connection(),
            );
            let service = NodeService::new(db.clone());

            let mut request = register_req("worker-1", "new-hash", "https://10.100.0.3:3100");
            // A wrong proof counts as none.
            request.prior_token_hash = Some("not-the-token".to_string());
            let error = service.register(request).await.unwrap_err();
            drop(service);

            let NodeError::IdentityConflict {
                ref name,
                node_id,
                status: ref reported,
                ref suggested_name,
            } = error
            else {
                panic!("{status}: {error:?}");
            };
            assert_eq!((name.as_str(), node_id), ("worker-1", 1));
            assert_eq!(reported, status);
            assert_eq!(suggested_name.as_deref(), Some("worker-1-4"));
            let message = error.to_string();
            assert!(message.contains("worker-1-4"), "{message}");
            assert!(
                message.contains("DELETE /internal/nodes/1?force=true"),
                "{message}"
            );

            // Nothing was written: no UPDATE after the refusal.
            let log = Arc::try_unwrap(db)
                .expect("service dropped its connection clone")
                .into_transaction_log();
            assert_eq!(log.len(), 3, "{status}: {log:?}");
            assert!(
                log.iter()
                    .flat_map(|t| t.statements())
                    .all(|s| !s.sql.starts_with("UPDATE")),
                "{log:?}"
            );
        }
    }

    /// Lp1: a join with an enrollment token bound to the name another node
    /// holds is told of the conflict without a suggested name, which that
    /// token could not register; nothing is looked up for one.
    #[tokio::test]
    async fn a_name_bound_token_gets_no_suggested_name() {
        let mut held = sample_node();
        held.name = "worker-1".to_string();
        held.token_hash = "other-node-token".to_string();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![held]]) // find by name
                .append_query_results(vec![Vec::<nodes::Model>::new()]) // unclaimed
                .into_connection(),
        );
        let service = NodeService::new(db.clone());

        let mut request = register_req("worker-1", "new-hash", "https://10.100.0.3:3100");
        request.name_bound = true;
        let error = service.register(request).await.unwrap_err();
        drop(service);

        let NodeError::IdentityConflict {
            ref suggested_name, ..
        } = error
        else {
            panic!("{error:?}");
        };
        assert_eq!(suggested_name, &None);
        assert!(!error.to_string().contains("for example"), "{error}");
        let log = Arc::try_unwrap(db)
            .expect("service dropped its connection clone")
            .into_transaction_log();
        assert_eq!(log.len(), 2, "no free-name lookup: {log:?}");
    }

    fn name_row(name: &str) -> std::collections::BTreeMap<String, sea_orm::Value> {
        std::collections::BTreeMap::from([(
            "name".to_string(),
            sea_orm::Value::String(Some(Box::new(name.to_string()))),
        )])
    }

    #[test]
    fn the_suggested_name_is_the_first_numbered_one_free() {
        let taken: HashSet<String> = ["web-2", "web-3", "web-5"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(first_free_name("web", &taken).as_deref(), Some("web-4"));
        assert_eq!(
            first_free_name("web", &HashSet::new()).as_deref(),
            Some("web-2")
        );
        let all: HashSet<String> = (2..=MAX_SUGGESTED_NAME_SUFFIX)
            .map(|n| format!("web-{n}"))
            .collect();
        assert_eq!(first_free_name("web", &all), None);
        assert_eq!(escape_like("a_b%c\\"), "a\\_b\\%c\\\\");
    }

    #[tokio::test]
    async fn test_register_idempotent_same_identity_reconnect() {
        // Re-registering with the SAME identity (no token/address/key change)
        // is not an identity change and is always allowed, even while live.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![sample_node()]]) // find by name (live)
            .append_query_results(vec![Vec::<nodes::Model>::new()]) // identity guard: unclaimed
            .append_query_results(vec![vec![sample_node()]]) // update
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let mut req = register_req("worker-1", "hash123", "https://10.100.0.2:3100");
        req.wg_public_key = Some("pubkey123".to_string()); // match sample_node

        let result = service.register(req).await;
        assert!(result.is_ok());
    }

    /// End-to-end through `register`: a brand-new name whose address belongs
    /// to an existing node is refused, so the cluster CA is never asked to
    /// sign a SAN for the victim's address.
    #[tokio::test]
    async fn test_register_rejects_claiming_another_nodes_address() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<nodes::Model>::new()]) // no node named "attacker"
            .append_query_results(vec![vec![sample_node()]]) // ...but its address is taken
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let result = service
            .register(register_req("attacker", "hash", "https://10.100.0.2:3100"))
            .await;

        assert!(matches!(
            result.unwrap_err(),
            NodeError::IdentityClaimed { .. }
        ));
    }

    #[tokio::test]
    async fn test_register_rejects_identity_change_on_live_node() {
        // A live node (active + recent heartbeat) cannot have its identity
        // silently rebound by a join-token holder with no proof. (enroll-1.)
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![sample_node()]]) // find by name (live)
            .append_query_results(vec![Vec::<nodes::Model>::new()]) // identity guard: unclaimed
            .append_query_results(vec![Vec::<
                std::collections::BTreeMap<String, sea_orm::Value>,
            >::new()]) // free names
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let result = service
            .register(register_req(
                "worker-1",
                "attacker-hash",
                "https://10.0.0.66:3100",
            ))
            .await;

        assert!(matches!(
            result.unwrap_err(),
            NodeError::IdentityConflict { .. }
        ));
    }

    #[tokio::test]
    async fn test_register_identity_change_with_proof_succeeds() {
        // The same identity change IS allowed when the caller proves possession
        // of the node's current token.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![sample_node()]]) // find by name (live)
            .append_query_results(vec![Vec::<nodes::Model>::new()]) // identity guard: unclaimed
            .append_query_results(vec![vec![sample_node()]]) // update
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let mut req = register_req("worker-1", "new-hash", "https://10.100.0.3:3100");
        req.prior_token_hash = Some("hash123".to_string()); // matches sample_node.token_hash

        let result = service.register(req).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_list_all() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![sample_node()]])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let nodes = service.list_all().await.unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].name, "worker-1");
    }

    /// ADR 045: only the node that actually advertises `project_slug` under
    /// `docker_socket_projects` is returned, and only its `id`/`name` --
    /// this is the query the placement gate narrows to, and it decodes via a
    /// named `#[derive(FromQueryResult)]` struct specifically because
    /// `.into_tuple()` against `MockDatabase`'s full-row mocks was found to
    /// silently decode the wrong column (see the doc comment on
    /// `granting_node_ids_and_names`). A regression there would make every
    /// node look like it grants every slug, or fail to decode at all.
    #[tokio::test]
    async fn granting_node_ids_and_names_selects_only_the_advertising_node() {
        let granting = nodes::Model {
            id: 2,
            name: "worker-a".to_string(),
            capacity: serde_json::json!({ "docker_socket_projects": ["node-daemon"] }),
            ..sample_node()
        };
        let not_granting = nodes::Model {
            id: 3,
            name: "worker-b".to_string(),
            capacity: serde_json::json!({ "docker_socket_projects": ["some-other-project"] }),
            ..sample_node()
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![granting, not_granting]])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let rows = service
            .granting_node_ids_and_names("node-daemon")
            .await
            .unwrap();

        assert_eq!(rows, vec![(2, "worker-a".to_string())]);
    }

    /// A slug nobody advertises returns an empty list rather than an error --
    /// the placement gate treats this as "no eligible host", not a failure.
    #[tokio::test]
    async fn granting_node_ids_and_names_is_empty_when_nobody_advertises_the_slug() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![sample_node()]]) // capacity: {}
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let rows = service
            .granting_node_ids_and_names("node-daemon")
            .await
            .unwrap();

        assert!(rows.is_empty());
    }

    #[tokio::test]
    async fn test_get_by_id_not_found() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<nodes::Model>::new()])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let result = service.get_by_id(999).await;
        assert!(matches!(
            result.unwrap_err(),
            NodeError::NotFoundById { node_id: 999 }
        ));
    }

    fn sample_container(id: i32, deployment_id: i32, node_id: i32) -> deployment_containers::Model {
        deployment_containers::Model {
            id,
            deployment_id,
            container_id: format!("container-{}", id),
            container_name: format!("app-{}", id),
            container_port: Some(8080),
            health_state: "unknown".to_string(),
            health_checked_at: None,
            health_detail: None,
            host_port: Some(30000 + id),
            image_name: Some("myapp:latest".to_string()),
            status: Some("running".to_string()),
            service_name: None,
            created_at: chrono::Utc::now(),
            deployed_at: chrono::Utc::now(),
            ready_at: Some(chrono::Utc::now()),
            deleted_at: None,
            node_id: Some(node_id),
            exit_code: None,
            exit_reason: None,
            oom_killed: None,
            error_message: None,
            finished_at: None,
            started_at: None,
            cpu_limit_cores: None,
            port_bindings: None,
        }
    }

    /// One entry per live replica, with the node it is on, read from the
    /// deployment's rows that are not deleted.
    #[tokio::test]
    async fn replica_nodes_lists_the_node_of_each_live_replica() {
        let mut on_control_plane = sample_container(3, 61, 0);
        on_control_plane.node_id = None;
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![
                    sample_container(1, 61, 2),
                    sample_container(2, 61, 4),
                    on_control_plane,
                ]])
                .into_connection(),
        );
        let service = NodeService::new(db.clone());
        assert_eq!(
            service.replica_nodes(61).await.expect("replica nodes"),
            vec![Some(2), Some(4), None]
        );
        drop(service);
        let log = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .unwrap_or_else(|_| panic!("db still has owners"))
                .into_transaction_log()
        );
        assert!(log.contains(r#"\"deployment_id\" = $1"#), "{log}");
        assert!(log.contains(r#"\"deleted_at\" IS NULL"#), "{log}");
        assert!(
            log.contains(r#"\"status\" = $2 OR \"deployment_containers\".\"status\" IS NULL"#),
            "only running replicas are listed: {log}"
        );
        assert!(log.contains(r#"String(Some("running"))"#), "{log}");
    }

    fn sample_deployment(id: i32, project_id: i32, environment_id: i32) -> deployments::Model {
        deployments::Model {
            id,
            project_id,
            environment_id,
            slug: format!("deploy-{}", id),
            state: "deployed".to_string(),
            metadata: None,
            deploying_at: None,
            ready_at: None,
            started_at: Some(chrono::Utc::now()),
            finished_at: Some(chrono::Utc::now()),
            context_vars: None,
            branch_ref: Some("main".to_string()),
            tag_ref: None,
            commit_sha: None,
            commit_message: None,
            commit_author: None,
            commit_json: None,
            cancelled_reason: None,
            static_dir_location: None,
            screenshot_location: None,
            image_name: None,
            deployment_config: None,
            promoted_from_deployment_id: None,
            upload_request_id: None,
            docker_socket_mounted: false,
            runs_as_root: false,
            image_user: None,
            resolved_image: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn sample_environment(
        id: i32,
        project_id: i32,
        current_deployment_id: Option<i32>,
    ) -> environments::Model {
        environments::Model {
            id,
            name: format!("environment-{id}"),
            slug: format!("environment-{id}"),
            subdomain: format!("environment-{id}.example.com"),
            last_deployment: None,
            host: format!("environment-{id}.example.com"),
            upstreams: Default::default(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            project_id,
            current_deployment_id,
            branch: Some("main".to_string()),
            deleted_at: None,
            deployment_config: None,
            is_preview: false,
            protected: false,
            sleeping: false,
            attack_mode: None,
            shield_mode: None,
            shield_exempt_paths: Default::default(),
            force_https: None,
            last_activity_at: None,
            ingress_mode: Default::default(),
            egress_recording: false,
            credential_delivery: Default::default(),
            workload_mode: Default::default(),
        }
    }

    #[tokio::test]
    async fn test_list_containers_for_node_returns_active_containers() {
        let c1 = sample_container(1, 10, 5);
        let c2 = sample_container(2, 11, 5);

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![c1.clone(), c2.clone()]])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let containers = service.list_containers_for_node(5).await.unwrap();
        assert_eq!(containers.len(), 2);
        assert_eq!(containers[0].container_id, "container-1");
        assert_eq!(containers[1].container_id, "container-2");
    }

    #[tokio::test]
    async fn test_list_containers_for_node_empty() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<deployment_containers::Model>::new()])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let containers = service.list_containers_for_node(99).await.unwrap();
        assert!(containers.is_empty());
    }

    #[tokio::test]
    async fn test_affected_environments_returns_unique_pairs() {
        // Two containers on the same deployment, one on a different deployment
        let c1 = sample_container(1, 10, 5);
        let c2 = sample_container(2, 10, 5); // same deployment
        let c3 = sample_container(3, 20, 5); // different deployment

        let d1 = sample_deployment(10, 100, 200);
        let d2 = sample_deployment(20, 100, 201);

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // list_containers_for_node
            .append_query_results(vec![vec![c1, c2, c3]])
            // deployments query
            .append_query_results(vec![vec![d1, d2]])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let affected = service.affected_environments(5).await.unwrap();
        // Should have 2 unique (project_id, environment_id) pairs
        assert_eq!(affected.len(), 2);
        assert!(affected.contains(&(100, 200)));
        assert!(affected.contains(&(100, 201)));
    }

    #[tokio::test]
    async fn test_affected_environments_empty_when_no_containers() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<deployment_containers::Model>::new()])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let affected = service.affected_environments(99).await.unwrap();
        assert!(affected.is_empty());
    }

    #[tokio::test]
    async fn test_check_drain_complete_transitions_to_drained() {
        // Node is "draining" with 0 containers → should transition to "drained"
        let mut draining_node = sample_node();
        draining_node.status = "draining".to_string();

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // check_drain_complete: find_by_id
            .append_query_results(vec![vec![draining_node.clone()]])
            // list_containers_for_node: empty → drain complete
            .append_query_results(vec![Vec::<deployment_containers::Model>::new()])
            // update status to "drained"
            .append_exec_results(vec![sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let result = service.check_drain_complete(1).await.unwrap();
        assert!(result, "Should return true when drain completes");
    }

    /// Undrain landing while the containers are listed wins: a write from the earlier
    /// read would put the node back to "drained" after it was told to work again.
    #[tokio::test]
    async fn check_drain_complete_leaves_a_node_that_stopped_draining_meanwhile() {
        let mut draining_node = sample_node();
        draining_node.status = "draining".to_string();

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![draining_node]])
                .append_query_results(vec![Vec::<deployment_containers::Model>::new()])
                .append_exec_results(vec![sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 0,
                }])
                .into_connection(),
        );
        let service = NodeService::new(db.clone());

        assert!(!service.check_drain_complete(1).await.unwrap());
        drop(service);

        let log = Arc::try_unwrap(db)
            .expect("service dropped its connection clone")
            .into_transaction_log();
        let update = &log.last().expect("the update").statements()[0];
        assert!(update.sql.contains(r#""status" ="#), "{}", update.sql);
        assert!(
            format!("{:?}", update.values).contains("draining"),
            "{:?}",
            update.values
        );
    }

    #[tokio::test]
    async fn test_check_drain_complete_still_has_containers() {
        // Node is "draining" with containers still running → should not transition
        let mut draining_node = sample_node();
        draining_node.status = "draining".to_string();

        let container = sample_container(1, 10, 1);

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // check_drain_complete: find_by_id
            .append_query_results(vec![vec![draining_node]])
            // list_containers_for_node: has containers
            .append_query_results(vec![vec![container]])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let result = service.check_drain_complete(1).await.unwrap();
        assert!(!result, "Should return false when containers remain");
    }

    #[tokio::test]
    async fn test_check_drain_complete_already_drained() {
        // Node is already "drained" → should return true immediately
        let mut drained_node = sample_node();
        drained_node.status = "drained".to_string();

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![drained_node]])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let result = service.check_drain_complete(1).await.unwrap();
        assert!(result, "Should return true for already-drained node");
    }

    #[tokio::test]
    async fn test_check_drain_complete_active_node() {
        // Node is "active" (not draining) → should return false
        let active_node = sample_node(); // status = "active"

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![active_node]])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let result = service.check_drain_complete(1).await.unwrap();
        assert!(!result, "Should return false for active node");
    }

    #[tokio::test]
    async fn test_check_drain_complete_not_found() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<nodes::Model>::new()])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let result = service.check_drain_complete(999).await;
        assert!(matches!(
            result.unwrap_err(),
            NodeError::NotFoundById { node_id: 999 }
        ));
    }

    #[tokio::test]
    async fn test_check_all_drains() {
        let mut draining_node = sample_node();
        draining_node.status = "draining".to_string();

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // check_all_drains: find draining nodes
            .append_query_results(vec![vec![draining_node.clone()]])
            // check_drain_complete: find_by_id for node 1
            .append_query_results(vec![vec![draining_node]])
            // list_containers_for_node: empty
            .append_query_results(vec![Vec::<deployment_containers::Model>::new()])
            // update: transitions to drained
            .append_exec_results(vec![sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let completed = service.check_all_drains().await.unwrap();
        assert_eq!(completed, vec![1]);
    }

    // ── Heartbeat preserves managed status ───────────────────────

    #[tokio::test]
    async fn test_heartbeat_preserves_draining_status() {
        let mut draining_node = sample_node();
        draining_node.status = "draining".to_string();

        // The updated node should still be "draining" (status unchanged)
        let mut updated_node = sample_node();
        updated_node.status = "draining".to_string();

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // find_by_id
            .append_query_results(vec![vec![draining_node]])
            // update
            .append_query_results(vec![vec![updated_node]])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let result = service
            .heartbeat(
                1,
                HeartbeatRequest {
                    deployments_without_resolver: None,
                    architecture: None,
                    capacity: serde_json::json!({"cpu": 50}),
                    labels: None,
                    dns_resolver: None,
                    docker_socket_projects: None,
                    overlay: None,
                    occupied_ranges: None,
                    overlay_vxlan_vni: None,
                    public_ingress: None,
                },
            )
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_heartbeat_reactivates_offline_node() {
        let mut offline_node = sample_node();
        offline_node.status = "offline".to_string();

        let mut reactivated_node = sample_node();
        reactivated_node.status = "active".to_string();

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![offline_node]])
            .append_query_results(vec![vec![reactivated_node]])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let result = service
            .heartbeat(
                1,
                HeartbeatRequest {
                    deployments_without_resolver: None,
                    architecture: None,
                    capacity: serde_json::json!({"cpu": 50}),
                    labels: None,
                    dns_resolver: None,
                    docker_socket_projects: None,
                    overlay: None,
                    occupied_ranges: None,
                    overlay_vxlan_vni: None,
                    public_ingress: None,
                },
            )
            .await;
        assert!(result.is_ok());
    }

    // ── Heartbeat DNS resolver health persistence ──────────────────

    /// A heartbeat carrying `dns_resolver: Some(..)` must write every one of
    /// its fields onto the node row.
    #[tokio::test]
    async fn test_heartbeat_persists_dns_resolver_fields_when_present() {
        let node = sample_node();
        let updated = sample_node();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![node]])
                .append_query_results(vec![vec![updated]])
                .into_connection(),
        );
        let service = NodeService::new(db.clone());

        let result = service
            .heartbeat(
                1,
                HeartbeatRequest {
                    deployments_without_resolver: None,
                    architecture: None,
                    capacity: serde_json::json!({"cpu": 50}),
                    labels: None,
                    dns_resolver: Some(DnsResolverHeartbeatUpdate {
                        running: true,
                        tasks_alive: false,
                        last_sync_success_at: None,
                        consecutive_sync_failures: 4,
                        last_sync_error: Some("resolver crashed: too many open files".into()),
                        record_count: 37,
                    }),
                    docker_socket_projects: None,
                    overlay: None,
                    occupied_ranges: None,
                    overlay_vxlan_vni: None,
                    public_ingress: None,
                },
            )
            .await;
        assert!(result.is_ok());

        drop(service);
        let db = Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
        let log = db.into_transaction_log();
        let update = log
            .last()
            .expect("heartbeat must issue at least one statement");
        let sql = &update.statements()[0].sql;
        for column in [
            "\"dns_resolver_running\" =",
            "\"dns_resolver_tasks_alive\" =",
            "\"dns_resolver_consecutive_failures\" =",
            "\"dns_resolver_last_error\" =",
            "\"dns_resolver_record_count\" =",
        ] {
            assert!(sql.contains(column), "UPDATE must assign {column}: {sql}");
        }
        // The SET clause only carries bound placeholders ($N); the actual
        // reported values live in `Statement::values`, so check those
        // (bare, no quoting concerns — unlike the SQL text above).
        let rendered = format!("{:?}", update.statements()[0]);
        assert!(
            rendered.contains("resolver crashed: too many open files"),
            "UPDATE must carry the reported error text: {rendered}"
        );
        assert!(
            rendered.contains("37"),
            "UPDATE must carry the reported record count: {rendered}"
        );
    }

    /// Recovery re-arms failover: a heartbeat from a node that was failed over
    /// clears `failover_at` (and flips it back to active), while a healthy
    /// node's heartbeat never touches the column.
    #[tokio::test]
    async fn test_heartbeat_clears_failover_marker_only_when_set() {
        async fn heartbeat_sql(node: nodes::Model) -> String {
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results(vec![vec![node.clone()]])
                    .append_query_results(vec![vec![node]])
                    .into_connection(),
            );
            let service = NodeService::new(db.clone());
            let result = service
                .heartbeat(
                    1,
                    HeartbeatRequest {
                        deployments_without_resolver: None,
                        architecture: None,
                        capacity: serde_json::json!({}),
                        labels: None,
                        dns_resolver: None,
                        docker_socket_projects: None,
                        overlay: None,
                        occupied_ranges: None,
                        overlay_vxlan_vni: None,
                        public_ingress: None,
                    },
                )
                .await;
            assert!(result.is_ok());
            drop(service);
            let db = Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
            let log = db.into_transaction_log();
            let update = log.last().expect("heartbeat must issue an UPDATE");
            update.statements()[0].sql.clone()
        }

        let mut failed_over = sample_node();
        failed_over.status = "offline".to_string();
        failed_over.failover_at = Some(chrono::Utc::now());
        let sql = heartbeat_sql(failed_over).await;
        assert!(sql.contains("\"failover_at\" ="), "{sql}");
        assert!(sql.contains("\"status\" ="), "{sql}");

        let sql = heartbeat_sql(sample_node()).await;
        // (`RETURNING` lists every column, so match the SET assignment.)
        assert!(!sql.contains("\"failover_at\" ="), "{sql}");
    }

    /// A heartbeat with `dns_resolver: None` (older agent, or a tick that
    /// raced ahead of the agent's own network-sync loop) must NOT blank out
    /// previously reported resolver health. Sea-ORM's `Model -> ActiveModel`
    /// conversion marks every column `Unchanged` by default, so a column we
    /// never call `.set()` on is dropped from the `UPDATE ... SET` clause
    /// entirely — the strongest form of "leave unchanged": the existing DB
    /// value is never even sent, let alone overwritten.
    #[tokio::test]
    async fn test_heartbeat_preserves_dns_resolver_fields_when_absent() {
        let mut node = sample_node();
        node.dns_resolver_running = Some(true);
        node.dns_resolver_tasks_alive = Some(true);
        node.dns_resolver_consecutive_failures = 2;
        node.dns_resolver_last_error = Some("stale error from three beats ago".into());
        node.dns_resolver_record_count = Some(9);
        let updated = node.clone();

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![node]])
                .append_query_results(vec![vec![updated]])
                .into_connection(),
        );
        let service = NodeService::new(db.clone());

        let result = service
            .heartbeat(
                1,
                HeartbeatRequest {
                    deployments_without_resolver: None,
                    architecture: None,
                    capacity: serde_json::json!({"cpu": 50}),
                    labels: None,
                    dns_resolver: None,
                    docker_socket_projects: None,
                    overlay: None,
                    occupied_ranges: None,
                    overlay_vxlan_vni: None,
                    public_ingress: None,
                },
            )
            .await;
        assert!(result.is_ok());

        drop(service);
        let db = Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
        let log = db.into_transaction_log();
        let update = log
            .last()
            .expect("heartbeat must issue at least one statement");
        // Raw `sql` (not the Debug-formatted `Statement`, whose embedded
        // double-quoted identifiers get backslash-escaped by `String`'s
        // `Debug` impl and would make a literal `"col" =` pattern never
        // match) so the SET-clause check below compares real characters.
        let sql = &update.statements()[0].sql;
        assert!(
            sql.contains("SET \"capacity\""),
            "sanity check: the UPDATE must still exist and set capacity: {sql}"
        );
        for column in [
            "\"dns_resolver_running\" =",
            "\"dns_resolver_tasks_alive\" =",
            "\"dns_resolver_last_sync_at\" =",
            "\"dns_resolver_consecutive_failures\" =",
            "\"dns_resolver_last_error\" =",
            "\"dns_resolver_record_count\" =",
        ] {
            assert!(
                !sql.contains(column),
                "a None dns_resolver must not assign {column} at all: {sql}"
            );
        }
    }

    #[test]
    fn a_reported_deployment_list_is_capped() {
        let limit = temps_deployer::resolver_coverage::MAX_REPORTED_DEPLOYMENTS;
        let reported: Vec<i64> = (0..(limit as i64 * 2)).rev().collect();

        let stored = bounded_deployment_ids(reported);

        assert_eq!(stored.len(), limit);
        assert_eq!(stored.first(), Some(&0));
    }

    /// The deployments a node runs without its resolver are stored bounded
    /// and sorted when reported, and left alone when an older agent omits
    /// them.
    #[tokio::test]
    async fn test_heartbeat_stores_deployments_without_resolver_only_when_reported() {
        async fn heartbeat_update(reported: Option<Vec<i64>>) -> (String, Vec<sea_orm::Value>) {
            let node = sample_node();
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results(vec![vec![node.clone()]])
                    .append_query_results(vec![vec![node]])
                    .into_connection(),
            );
            let service = NodeService::new(db.clone());
            service
                .heartbeat(
                    1,
                    HeartbeatRequest {
                        deployments_without_resolver: reported,
                        architecture: None,
                        capacity: serde_json::json!({}),
                        labels: None,
                        dns_resolver: None,
                        docker_socket_projects: None,
                        overlay: None,
                        occupied_ranges: None,
                        public_ingress: None,
                        overlay_vxlan_vni: None,
                    },
                )
                .await
                .unwrap_or_else(|error| panic!("heartbeat failed: {error}"));
            drop(service);
            let db = Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
            let log = db.into_transaction_log();
            let statement = log
                .last()
                .expect("heartbeat must issue an UPDATE")
                .statements()[0]
                .clone();
            let values = statement.values.map(|values| values.0).unwrap_or_default();
            (statement.sql, values)
        }

        let (sql, values) = heartbeat_update(Some(vec![9, 3, 9])).await;
        assert!(sql.contains("\"deployments_without_resolver\" ="), "{sql}");
        let stored = serde_json::json!([3, 9]);
        assert!(
            values.iter().any(|value| matches!(
                value,
                sea_orm::Value::Json(Some(json)) if **json == stored
            )),
            "the list is stored sorted and deduplicated: {values:?}"
        );

        let (sql, _) = heartbeat_update(None).await;
        assert!(!sql.contains("\"deployments_without_resolver\" ="), "{sql}");
    }

    /// A resolver that just self-healed after a crash reports `running:
    /// true` but `last_sync_success_at: None` (it hasn't completed its
    /// first sync tick yet). This must NOT regress a previously stored,
    /// known-good `dns_resolver_last_sync_at` to NULL — that would make
    /// the CLI's health classifier misreport the mid-recovery window as
    /// "healthy" instead of showing the resolver is still catching up.
    #[tokio::test]
    async fn test_heartbeat_does_not_wipe_last_sync_at_when_restarted_resolver_has_not_synced_yet()
    {
        let mut node = sample_node();
        node.dns_resolver_running = Some(true);
        node.dns_resolver_last_sync_at = Some(chrono::Utc::now() - chrono::Duration::hours(1));
        let updated = node.clone();

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![node]])
                .append_query_results(vec![vec![updated]])
                .into_connection(),
        );
        let service = NodeService::new(db.clone());

        let result = service
            .heartbeat(
                1,
                HeartbeatRequest {
                    deployments_without_resolver: None,
                    architecture: None,
                    capacity: serde_json::json!({"cpu": 50}),
                    labels: None,
                    dns_resolver: Some(DnsResolverHeartbeatUpdate {
                        running: true,
                        tasks_alive: true,
                        last_sync_success_at: None,
                        consecutive_sync_failures: 0,
                        last_sync_error: None,
                        record_count: 0,
                    }),
                    docker_socket_projects: None,
                    overlay: None,
                    occupied_ranges: None,
                    overlay_vxlan_vni: None,
                    public_ingress: None,
                },
            )
            .await;
        assert!(result.is_ok());

        drop(service);
        let db = Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
        let log = db.into_transaction_log();
        let update = log
            .last()
            .expect("heartbeat must issue at least one statement");
        let sql = &update.statements()[0].sql;
        // The resolver is still `running`, so the "just went down" escape
        // hatch doesn't apply — `last_sync_success_at` being `None` must
        // NOT be assigned onto the row, leaving the previously stored
        // timestamp untouched.
        assert!(
            !sql.contains("\"dns_resolver_last_sync_at\" ="),
            "a restarted-but-not-yet-synced resolver must not wipe the \
             existing dns_resolver_last_sync_at: {sql}"
        );
        // Other DNS fields on a real heartbeat still update normally.
        assert!(
            sql.contains("\"dns_resolver_running\" ="),
            "dns_resolver_running must still be assigned: {sql}"
        );
    }

    // ── AffectedDeployment unit tests ──────────────────────────────

    #[test]
    fn test_needs_redeploy_all_on_draining_node() {
        let dep = AffectedDeployment {
            project_id: 1,
            environment_id: 2,
            deployment_id: 10,
            is_current: true,
            containers_on_node: 3,
            total_active_containers: 3,
            drain_decision: None,
            image_platforms_unknown: None,
        };
        assert!(dep.needs_redeploy());
    }

    #[test]
    fn test_needs_redeploy_some_on_other_nodes() {
        let dep = AffectedDeployment {
            project_id: 1,
            environment_id: 2,
            deployment_id: 10,
            is_current: true,
            containers_on_node: 1,
            total_active_containers: 4,
            drain_decision: None,
            image_platforms_unknown: None,
        };
        assert!(!dep.needs_redeploy());
    }

    #[test]
    fn test_needs_redeploy_single_replica_on_node() {
        let dep = AffectedDeployment {
            project_id: 1,
            environment_id: 2,
            deployment_id: 10,
            is_current: true,
            containers_on_node: 1,
            total_active_containers: 1,
            drain_decision: None,
            image_platforms_unknown: None,
        };
        assert!(dep.needs_redeploy());
    }

    #[test]
    fn test_needs_redeploy_historical_deployment_never_redeploys() {
        // Arrange: every remaining replica belongs to a historical deployment
        // on the failed node, which previously looked like a full outage.
        let dep = AffectedDeployment {
            project_id: 1,
            environment_id: 2,
            deployment_id: 9,
            is_current: false,
            containers_on_node: 2,
            total_active_containers: 2,
            drain_decision: None,
            image_platforms_unknown: None,
        };

        // Act + Assert
        assert!(!dep.needs_redeploy());
    }

    // ── affected_deployments integration tests ─────────────────────

    /// A Compose stack pinned to the failed node is never failed over: its
    /// volumes are there, so it waits for the node or for an explicit move.
    #[tokio::test]
    async fn test_affected_deployments_skips_compose_stacks_pinned_to_the_node() {
        let now = chrono::Utc::now();
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![sample_container(1, 10, 5)]])
            .append_query_results(vec![vec![sample_deployment(10, 100, 200)]])
            .append_query_results(vec![vec![temps_entities::compose_placements::Model {
                environment_id: 200,
                node_id: Some(5),
                pinned_at: now,
                vacate_pending: false,
                vacate_node_id: None,
                updated_at: now,
            }]])
            .append_query_results(vec![vec![sample_environment(200, 100, Some(10))]])
            .append_query_results(vec![Vec::<deployment_containers::Model>::new()])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let affected = service.affected_deployments(5).await.unwrap();

        assert!(affected.is_empty(), "{affected:?}");
    }

    #[tokio::test]
    async fn test_affected_deployments_classifies_current_and_historical_with_counts() {
        // Arrange: deployment 10 is current and has a healthy replica elsewhere.
        // Deployment 20 is historical and has all of its replicas on the failed node.
        let current_on_node = sample_container(1, 10, 5);
        let historical_on_node = sample_container(2, 20, 5);
        let current_elsewhere = sample_container(3, 10, 7);

        let current = sample_deployment(10, 100, 200);
        let historical = sample_deployment(20, 100, 200);
        let environment = sample_environment(200, 100, Some(10));

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // list_containers_for_node(5): containers on the draining node
            .append_query_results(vec![vec![
                current_on_node.clone(),
                historical_on_node.clone(),
            ]])
            // deployments query
            .append_query_results(vec![vec![current, historical]])
            // no Compose stack is pinned to the node
            .append_query_results(vec![Vec::<temps_entities::compose_placements::Model>::new()])
            // environments query determines which deployment is canonical
            .append_query_results(vec![vec![environment]])
            // all active containers for these deployment IDs
            .append_query_results(vec![vec![
                current_on_node,
                current_elsewhere,
                historical_on_node,
            ]])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        // Act
        let affected = service.affected_deployments(5).await.unwrap();

        // Assert
        assert_eq!(affected.len(), 2);

        let current = affected.iter().find(|d| d.deployment_id == 10).unwrap();
        assert!(current.is_current);
        assert_eq!(current.containers_on_node, 1);
        assert_eq!(current.total_active_containers, 2);
        assert!(!current.needs_redeploy());

        let historical = affected.iter().find(|d| d.deployment_id == 20).unwrap();
        assert!(!historical.is_current);
        assert_eq!(historical.containers_on_node, 1);
        assert_eq!(historical.total_active_containers, 1);
        assert!(
            !historical.needs_redeploy(),
            "historical deployments must never trigger failover redeploys"
        );
    }

    mod leftover_removal {
        use super::*;
        use mockall::mock;
        use std::collections::HashMap;

        mock! {
            Deployer {}
            #[async_trait::async_trait]
            impl temps_deployer::ContainerDeployer for Deployer {
        async fn exec_in_container(
            &self, container_id: &str, _command: Vec<String>, _timeout: std::time::Duration,
        ) -> Result<temps_deployer::ExecResult, temps_deployer::DeployerError> {
            Err(temps_deployer::DeployerError::ExecFailed { container_id: container_id.to_string(), reason: "exec is not scripted by this test deployer".to_string() })
        }

                async fn deploy_container(&self, request: temps_deployer::DeployRequest) -> Result<temps_deployer::DeployResult, temps_deployer::DeployerError>;
                async fn start_container(&self, container_id: &str) -> Result<(), temps_deployer::DeployerError>;
                async fn stop_container(&self, container_id: &str) -> Result<(), temps_deployer::DeployerError>;
                async fn pause_container(&self, container_id: &str) -> Result<(), temps_deployer::DeployerError>;
                async fn resume_container(&self, container_id: &str) -> Result<(), temps_deployer::DeployerError>;
                async fn remove_container(&self, container_id: &str) -> Result<(), temps_deployer::DeployerError>;
                async fn get_container_info(&self, container_id: &str) -> Result<temps_deployer::ContainerInfo, temps_deployer::DeployerError>;
                async fn get_container_stats(&self, container_id: &str) -> Result<temps_deployer::ContainerStats, temps_deployer::DeployerError>;
                async fn list_containers(&self) -> Result<Vec<temps_deployer::ContainerInfo>, temps_deployer::DeployerError>;
                async fn get_container_logs(&self, container_id: &str) -> Result<String, temps_deployer::DeployerError>;
                async fn stream_container_logs(&self, container_id: &str) -> Result<Box<dyn futures::Stream<Item = String> + Unpin + Send>, temps_deployer::DeployerError>;
                async fn image_exists(&self, image_name: &str) -> Result<bool, temps_deployer::DeployerError>;
            }
        }

        fn on_node(container_id: &str, project_id: &str) -> temps_deployer::ContainerInfo {
            temps_deployer::ContainerInfo {
                container_id: container_id.to_string(),
                labels: HashMap::from([
                    ("sh.temps.managed".to_string(), "true".to_string()),
                    ("sh.temps.project_id".to_string(), project_id.to_string()),
                ]),
                ..Default::default()
            }
        }

        fn updated() -> sea_orm::MockExecResult {
            sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }
        }

        /// Nothing serving, and one page holding the containers no
        /// deployment needs: a superseded one still marked live and a
        /// retired failed one. Which rows qualify is the query's job, tested
        /// against Postgres in `removal_reads_the_node_in_bounded_pages`.
        fn removable_database(extra: impl FnOnce(MockDatabase) -> MockDatabase) -> MockDatabase {
            let mut superseded = sample_container(2, 20, 5);
            superseded.container_id = "c-superseded".to_string();
            let mut retired = sample_container(4, 40, 5);
            retired.container_id = "c-retired".to_string();
            retired.deleted_at = Some(chrono::Utc::now());
            retired.status = Some(CONTAINER_STATUS_RETIRED.to_string());
            let mut failed = sample_deployment(40, 101, 201);
            failed.state = "failed".to_string();
            extra(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results(vec![vec![count_row(0)]])
                    .append_query_results(vec![vec![
                        (superseded, sample_deployment(20, 100, 200)),
                        (retired, failed),
                    ]]),
            )
        }

        fn node() -> nodes::Model {
            let mut node = sample_node();
            node.id = 5;
            node
        }

        fn not_found(id: &str) -> temps_deployer::DeployerError {
            temps_deployer::DeployerError::ContainerNotFound(format!("container {id} not found"))
        }

        /// #1384: a replica a failover retired on a node that came back is
        /// removed once its deployment is superseded, after its labels
        /// confirm the project, and recorded as removed.
        #[tokio::test]
        async fn a_retired_container_is_removed_after_its_labels_confirm_the_project() {
            let mut retired = sample_container(7, 20, 5);
            retired.container_id = "c-failed-over".to_string();
            retired.deleted_at = Some(chrono::Utc::now());
            retired.status = Some(CONTAINER_STATUS_FAILED_OVER.to_string());
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_exec_results(vec![updated()])
                    .into_connection(),
            );
            let mut deployer = MockDeployer::new();
            deployer
                .expect_get_container_info()
                .returning(|id| Ok(on_node(id, "100")));
            deployer
                .expect_remove_container()
                .withf(|id| id == "c-failed-over")
                .times(1)
                .returning(|_| Ok(()));

            remove_retired_container(db.as_ref(), &deployer, &retired, 100)
                .await
                .expect("removed");

            let db = Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
            let log = format!("{:?}", db.into_transaction_log());
            assert!(log.contains(CONTAINER_STATUS_REMOVED), "{log}");
            // Only while the row still has the status it was read with.
            assert!(log.contains(CONTAINER_STATUS_FAILED_OVER), "{log}");
        }

        #[tokio::test]
        async fn a_retired_container_of_another_project_is_left_in_place() {
            let mut retired = sample_container(7, 20, 5);
            retired.container_id = "c-reused".to_string();
            retired.deleted_at = Some(chrono::Utc::now());
            retired.status = Some(CONTAINER_STATUS_RETIRED.to_string());
            let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
            let mut deployer = MockDeployer::new();
            deployer
                .expect_get_container_info()
                .returning(|id| Ok(on_node(id, "999")));
            deployer.expect_remove_container().never();

            let error = remove_retired_container(db.as_ref(), &deployer, &retired, 100)
                .await
                .expect_err("labels name another project");
            assert!(matches!(
                error,
                RetiredContainerRemovalError::Container(ContainerRemovalError::NotOwned { .. })
            ));
            let db = Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
            assert!(db.into_transaction_log().is_empty(), "the row is untouched");
        }

        #[tokio::test]
        async fn a_retired_container_already_gone_is_recorded_as_removed() {
            let mut retired = sample_container(7, 20, 5);
            retired.container_id = "c-gone".to_string();
            retired.deleted_at = Some(chrono::Utc::now());
            retired.status = Some(CONTAINER_STATUS_RETIRED.to_string());
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_exec_results(vec![updated()])
                    .into_connection(),
            );
            let mut deployer = MockDeployer::new();
            deployer
                .expect_get_container_info()
                .returning(|id| Err(not_found(id)));
            deployer.expect_remove_container().never();

            remove_retired_container(db.as_ref(), &deployer, &retired, 100)
                .await
                .expect("gone counts as removed");
            let db = Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
            assert_eq!(db.into_transaction_log().len(), 1);
        }

        #[tokio::test]
        async fn removal_is_refused_while_a_deployment_uses_the_node() {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![count_row(2)]])
                .into_connection();
            let service = NodeService::new(Arc::new(db));
            let mut deployer = MockDeployer::new();
            deployer.expect_get_container_info().never();
            deployer.expect_remove_container().never();

            let err = service
                .remove_leftover_containers(&node(), Some(&deployer))
                .await
                .unwrap_err();

            assert!(
                matches!(
                    err,
                    NodeError::StillServing {
                        node_id: 5,
                        count: 2,
                        ..
                    }
                ),
                "{err:?}"
            );
        }

        /// Each leftover is inspected on the node itself, never judged by a
        /// listing: one that is there is removed, one Docker reports as not
        /// found is confirmed gone, and both are recorded as removed.
        #[tokio::test]
        async fn each_leftover_is_removed_or_confirmed_gone_by_inspecting_it() {
            let db = removable_database(|db| db.append_exec_results(vec![updated(), updated()]));
            let service = NodeService::new(Arc::new(db.into_connection()));
            let mut deployer = MockDeployer::new();
            deployer.expect_list_containers().never();
            deployer
                .expect_get_container_info()
                .times(2)
                .returning(|id| match id {
                    "c-superseded" => Ok(on_node(id, "100")),
                    _ => Err(not_found(id)),
                });
            deployer
                .expect_remove_container()
                .withf(|id| id == "c-superseded")
                .times(1)
                .returning(|_| Ok(()));

            let outcome = service
                .remove_leftover_containers(&node(), Some(&deployer))
                .await
                .unwrap();

            assert_eq!(
                outcome,
                LeftoverRemoval {
                    confirmed_gone: 2,
                    unremoved_count: 0,
                    unremoved: Vec::new(),
                }
            );
        }

        /// A database failure partway through still reports what had already
        /// been done on the host, so the removal attempt can be audited with it.
        #[tokio::test]
        async fn an_interrupted_cleanup_keeps_its_progress() {
            let db = removable_database(|db| {
                db.append_exec_results(vec![updated()])
                    .append_exec_errors(vec![sea_orm::DbErr::Custom(
                        "connection reset".to_string(),
                    )])
            });
            let service = NodeService::new(Arc::new(db.into_connection()));
            let mut deployer = MockDeployer::new();
            deployer
                .expect_get_container_info()
                .times(2)
                .returning(|id| Err(not_found(id)));
            deployer.expect_remove_container().never();

            let err = service
                .remove_leftover_containers(&node(), Some(&deployer))
                .await
                .unwrap_err();

            match err {
                NodeError::LeftoverCleanupInterrupted {
                    node_id,
                    confirmed_gone,
                    unremoved_count,
                    ref reason,
                    ..
                } => {
                    assert_eq!(node_id, 5);
                    assert_eq!(confirmed_gone, 1);
                    assert_eq!(unremoved_count, 0);
                    assert!(reason.contains("connection reset"), "{reason}");
                }
                other => panic!("expected an interrupted cleanup, got {other:?}"),
            }
        }

        /// A leftover that cannot be inspected, or whose labels name another
        /// project, may still exist: it is reported and its row is left
        /// unconfirmed, so a forced removal orphans it instead of
        /// forgetting it.
        #[tokio::test]
        async fn a_leftover_that_cannot_be_confirmed_is_reported_not_forgotten() {
            let service = NodeService::new(Arc::new(removable_database(|db| db).into_connection()));
            let mut deployer = MockDeployer::new();
            deployer
                .expect_get_container_info()
                .times(2)
                .returning(|id| match id {
                    "c-superseded" => Ok(on_node(id, "999")),
                    _ => Err(temps_deployer::DeployerError::NetworkError(
                        "inspect failed".to_string(),
                    )),
                });
            deployer.expect_remove_container().never();

            let outcome = service
                .remove_leftover_containers(&node(), Some(&deployer))
                .await
                .unwrap();

            assert_eq!(outcome.confirmed_gone, 0);
            assert_eq!(outcome.unremoved_count, 2);
            let mut unremoved = outcome.unremoved.clone();
            unremoved.sort();
            assert_eq!(unremoved.len(), 2, "{unremoved:?}");
            assert!(
                unremoved[0].contains("c-superseded")
                    && unremoved[0].contains("project 100")
                    && unremoved[0].contains("left in place"),
                "{unremoved:?}"
            );
            assert!(
                unremoved[1].contains("c-retired")
                    && unremoved[1].contains("project 101")
                    && unremoved[1].contains("could not inspect container c-retired"),
                "{unremoved:?}"
            );
        }

        /// Removing an empty active node in one step marks it draining
        /// first, so nothing is placed on it meanwhile, and only an active
        /// node: one an operator drains, or one gone offline, keeps its
        /// status. A removal that did not happen makes it active again.
        #[tokio::test]
        async fn removal_cordons_only_an_active_node_and_restores_it() {
            let Some(test_db) = migrated_test_db().await else {
                return;
            };
            let db = test_db.connection_arc();
            let service = NodeService::new(db.clone());
            let node = service
                .register(register_req("worker-1", "hash", "https://10.100.0.2:3100"))
                .await
                .unwrap();
            let status = |id: i32| {
                let service = &service;
                async move { service.get_by_id(id).await.unwrap().status }
            };
            assert_eq!(status(node.id).await, "active");
            assert_eq!(service.live_sandbox_counts().await.unwrap().len(), 0);

            assert!(service.cordon_for_removal(node.id).await.unwrap());
            assert_eq!(status(node.id).await, "draining");
            // Already draining: not ours to undo.
            assert!(!service.cordon_for_removal(node.id).await.unwrap());
            service.restore_after_failed_removal(node.id).await.unwrap();
            assert_eq!(status(node.id).await, "active");

            let mut offline: nodes::ActiveModel = service.get_by_id(node.id).await.unwrap().into();
            offline.status = Set("offline".to_string());
            offline.update(db.as_ref()).await.unwrap();
            assert!(!service.cordon_for_removal(node.id).await.unwrap());
            service.restore_after_failed_removal(node.id).await.unwrap();
            assert_eq!(status(node.id).await, "offline");

            // Went offline after the cordon: it stays offline, without the marker
            // that would recover it into a drain nobody asked for.
            let mut active: nodes::ActiveModel = service.get_by_id(node.id).await.unwrap().into();
            active.status = Set("active".to_string());
            active.update(db.as_ref()).await.unwrap();
            assert!(service.cordon_for_removal(node.id).await.unwrap());
            service.mark_offline(node.id).await.unwrap();
            service.restore_after_failed_removal(node.id).await.unwrap();
            let restored = service.get_by_id(node.id).await.unwrap();
            assert_eq!(restored.status, "offline");
            assert_eq!(restored.drain_requested_at, None);
        }

        async fn seed_deployment(
            db: &sea_orm::DatabaseConnection,
            project_id: i32,
            environment_id: i32,
            slug: &str,
            state: &str,
        ) -> deployments::Model {
            deployments::ActiveModel {
                project_id: Set(project_id),
                environment_id: Set(environment_id),
                slug: Set(slug.to_string()),
                state: Set(state.to_string()),
                metadata: Set(Some(deployments::DeploymentMetadata::default())),
                created_at: Set(chrono::Utc::now()),
                updated_at: Set(chrono::Utc::now()),
                ..Default::default()
            }
            .insert(db)
            .await
            .unwrap()
        }

        fn container_row(
            deployment_id: i32,
            node_id: i32,
            container_id: &str,
            status: &str,
            retired: bool,
        ) -> deployment_containers::ActiveModel {
            deployment_containers::ActiveModel {
                deployment_id: Set(deployment_id),
                node_id: Set(Some(node_id)),
                container_id: Set(container_id.to_string()),
                container_name: Set(container_id.to_string()),
                container_port: Set(Some(8080)),
                status: Set(Some(status.to_string())),
                deleted_at: Set(retired.then(chrono::Utc::now)),
                created_at: Set(chrono::Utc::now()),
                deployed_at: Set(chrono::Utc::now()),
                ..Default::default()
            }
        }

        /// Against Postgres: which rows count as serving and which as
        /// leftovers is decided in SQL, leftovers are read a page at a time
        /// until none are left, and the report stays bounded however many
        /// containers cannot be confirmed.
        #[tokio::test]
        async fn removal_reads_the_node_in_bounded_pages() {
            use temps_entities::{preset::Preset, projects, upstream_config::UpstreamList};

            let Some(test_db) = migrated_test_db().await else {
                return;
            };
            let db = test_db.connection_arc();
            let service = NodeService::new(db.clone());
            let node = service
                .register(register_req("worker-1", "hash", "https://10.100.0.2:3100"))
                .await
                .unwrap();
            let mut other_request = register_req("worker-2", "hash-2", "https://10.100.0.3:3100");
            other_request.private_address = "10.100.0.3".to_string();
            let other_node = service.register(other_request).await.unwrap();

            let project = projects::ActiveModel {
                name: Set("Node Removal".to_string()),
                slug: Set("node-removal".to_string()),
                repo_owner: Set("owner".to_string()),
                repo_name: Set("repo".to_string()),
                main_branch: Set("main".to_string()),
                preset: Set(Preset::NextJs),
                directory: Set("/".to_string()),
                created_at: Set(chrono::Utc::now()),
                updated_at: Set(chrono::Utc::now()),
                is_deleted: Set(false),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .unwrap();
            let environment = environments::ActiveModel {
                project_id: Set(project.id),
                name: Set("prod".to_string()),
                slug: Set("prod".to_string()),
                host: Set("app.example.test".to_string()),
                subdomain: Set("app.example.test".to_string()),
                upstreams: Set(UpstreamList::default()),
                created_at: Set(chrono::Utc::now()),
                updated_at: Set(chrono::Utc::now()),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .unwrap();
            let (p, e) = (project.id, environment.id);
            let current = seed_deployment(db.as_ref(), p, e, "current", "completed").await;
            let running = seed_deployment(db.as_ref(), p, e, "running", "running").await;
            let superseded = seed_deployment(db.as_ref(), p, e, "superseded", "completed").await;
            let failed = seed_deployment(db.as_ref(), p, e, "failed", "failed").await;
            let finish = |deployment: &deployments::Model, hours_ago: i64| {
                let mut finished: deployments::ActiveModel = deployment.clone().into();
                finished.finished_at = Set(Some(
                    chrono::Utc::now() - chrono::Duration::hours(hours_ago),
                ));
                finished
            };
            // `current` finished last, so it (not `superseded`) is what the
            // in-progress `running` rollout would fall back to.
            finish(&current, 1).update(db.as_ref()).await.unwrap();
            finish(&superseded, 2).update(db.as_ref()).await.unwrap();
            let mut serving_environment: environments::ActiveModel = environment.into();
            serving_environment.current_deployment_id = Set(Some(current.id));
            let environment = serving_environment.update(db.as_ref()).await.unwrap();

            let n = node.id;
            deployment_containers::Entity::insert_many([
                container_row(current.id, n, "c-current", "running", false),
                container_row(
                    current.id,
                    n,
                    "c-current-old",
                    CONTAINER_STATUS_RETIRED,
                    true,
                ),
                container_row(running.id, n, "c-running", "running", false),
                container_row(superseded.id, n, "c-superseded", "running", false),
                container_row(failed.id, n, "c-failed", CONTAINER_STATUS_RETIRED, true),
                container_row(failed.id, n, "c-removed", CONTAINER_STATUS_REMOVED, true),
                container_row(failed.id, n, "c-orphaned", CONTAINER_STATUS_ORPHANED, true),
                container_row(
                    superseded.id,
                    other_node.id,
                    "c-elsewhere",
                    "running",
                    false,
                ),
            ])
            .exec(db.as_ref())
            .await
            .unwrap();

            // The current deployment's live container and the running one's
            // block removal; nothing is inspected.
            let mut deployer = MockDeployer::new();
            deployer.expect_get_container_info().never();
            let err = service
                .remove_leftover_containers(&node, Some(&deployer))
                .await
                .unwrap_err();
            assert!(
                matches!(err, NodeError::StillServing { count: 2, .. }),
                "{err:?}"
            );
            // The counts the console decides removal on agree, one node at a
            // time and grouped for the list.
            assert_eq!(service.serving_container_count(n).await.unwrap(), 2);
            assert_eq!(
                service
                    .serving_container_count(other_node.id)
                    .await
                    .unwrap(),
                0
            );
            assert_eq!(
                service.serving_container_counts().await.unwrap(),
                std::collections::HashMap::from([(n, 2)])
            );

            // A newer successful deployment that is not current is the
            // rollout's fallback: its container is kept too.
            finish(&superseded, 0).update(db.as_ref()).await.unwrap();
            let err = service
                .remove_leftover_containers(&node, Some(&deployer))
                .await
                .unwrap_err();
            assert!(
                matches!(err, NodeError::StillServing { count: 3, .. }),
                "{err:?}"
            );
            finish(&superseded, 2).update(db.as_ref()).await.unwrap();

            // Once neither is serving, every unconfirmed row is a leftover:
            // five recorded above plus enough to need a second page.
            let mut idle_environment: environments::ActiveModel = environment.into();
            idle_environment.current_deployment_id = Set(None);
            idle_environment.update(db.as_ref()).await.unwrap();
            let mut finished: deployments::ActiveModel = running.into();
            finished.state = Set("failed".to_string());
            finished.update(db.as_ref()).await.unwrap();
            let bulk = LEFTOVER_PAGE_SIZE as usize + 20;
            deployment_containers::Entity::insert_many((0..bulk).map(|i| {
                container_row(
                    failed.id,
                    n,
                    &format!("c-bulk-{i}"),
                    CONTAINER_STATUS_RETIRED,
                    true,
                )
            }))
            .exec(db.as_ref())
            .await
            .unwrap();

            let inspected = Arc::new(std::sync::Mutex::new(Vec::new()));
            let mut deployer = MockDeployer::new();
            deployer.expect_get_container_info().returning({
                let inspected = inspected.clone();
                move |id| {
                    if let Ok(mut seen) = inspected.lock() {
                        seen.push(id.to_string());
                    }
                    Err(not_found(id))
                }
            });
            deployer.expect_remove_container().never();
            let outcome = service
                .remove_leftover_containers(&node, Some(&deployer))
                .await
                .unwrap();
            assert_eq!(outcome.confirmed_gone, 5 + bulk);
            assert_eq!(outcome.unremoved_count, 0);
            let seen = inspected.lock().unwrap().clone();
            assert_eq!(seen.len(), 5 + bulk, "each leftover inspected once");
            for skipped in ["c-removed", "c-orphaned", "c-elsewhere"] {
                assert!(!seen.iter().any(|id| id == skipped), "{skipped} inspected");
            }
            let unconfirmed = deployment_containers::Entity::find()
                .filter(deployment_containers::Column::NodeId.eq(n))
                .filter(NodeService::not_confirmed_gone())
                .count(db.as_ref())
                .await
                .unwrap();
            assert_eq!(unconfirmed, 0, "every confirmed row is recorded as removed");

            // Without an agent, every leftover is counted but only the first
            // ones are described.
            let unreachable = MAX_DESCRIBED_UNREMOVED + 10;
            deployment_containers::Entity::insert_many((0..unreachable).map(|i| {
                container_row(
                    failed.id,
                    n,
                    &format!("c-late-{i}"),
                    CONTAINER_STATUS_RETIRED,
                    true,
                )
            }))
            .exec(db.as_ref())
            .await
            .unwrap();
            let outcome = service
                .remove_leftover_containers(&node, None)
                .await
                .unwrap();
            assert_eq!(outcome.unremoved_count, unreachable);
            assert_eq!(outcome.unremoved.len(), MAX_DESCRIBED_UNREMOVED);
            let report = outcome.unremoved_report();
            assert_eq!(report.len(), MAX_DESCRIBED_UNREMOVED + 1);
            assert_eq!(
                report.last().map(String::as_str),
                Some("and 10 more container(s) not listed here")
            );
        }

        /// Against Postgres (F-node-8): a removal as gone of a node that runs
        /// nothing stops once the node heartbeats again under its row lock,
        /// and goes ahead while it stays silent.
        #[tokio::test]
        async fn a_removal_as_gone_stops_for_a_node_that_came_back() {
            let Some(test_db) = migrated_test_db().await else {
                return;
            };
            let db = test_db.connection_arc();
            let service = NodeService::new(db.clone());
            let node = service
                .register(register_req(
                    "worker-back",
                    "hash",
                    "https://10.100.0.5:3100",
                ))
                .await
                .unwrap();
            let heartbeat = |seconds_ago: i64| {
                let mut row: nodes::ActiveModel = node.clone().into();
                row.last_heartbeat = Set(Some(
                    chrono::Utc::now() - chrono::Duration::seconds(seconds_ago),
                ));
                row
            };

            let back = heartbeat(5).update(db.as_ref()).await.unwrap();
            let err = service
                .remove_with(back.id, ServingContainers::RecordLost)
                .await
                .unwrap_err();
            assert!(
                matches!(err, NodeError::ReachableAgain { node_id, .. } if node_id == back.id),
                "{err:?}"
            );
            assert!(nodes::Entity::find_by_id(back.id)
                .one(db.as_ref())
                .await
                .unwrap()
                .is_some());

            heartbeat(NODE_HEARTBEAT_STALE_SECS + 30)
                .update(db.as_ref())
                .await
                .unwrap();
            service
                .remove_with(back.id, ServingContainers::RecordLost)
                .await
                .expect("a silent node is removed as gone");
        }

        /// Against Postgres (ADR 057): a node still serving a deployment is
        /// removed as gone only while it is unreachable. Then its serving
        /// container is recorded as orphaned and its environment reported;
        /// a heartbeat in the threshold keeps the drain-first refusal.
        #[tokio::test]
        async fn an_unreachable_node_can_be_removed_while_it_still_serves() {
            use temps_entities::{preset::Preset, projects, upstream_config::UpstreamList};

            let Some(test_db) = migrated_test_db().await else {
                return;
            };
            let db = test_db.connection_arc();
            let service = NodeService::new(db.clone());
            let node = service
                .register(register_req(
                    "worker-gone",
                    "hash",
                    "https://10.100.0.4:3100",
                ))
                .await
                .unwrap();
            let project = projects::ActiveModel {
                name: Set("Gone Node".to_string()),
                slug: Set("gone-node".to_string()),
                repo_owner: Set("owner".to_string()),
                repo_name: Set("repo".to_string()),
                main_branch: Set("main".to_string()),
                preset: Set(Preset::NextJs),
                directory: Set("/".to_string()),
                created_at: Set(chrono::Utc::now()),
                updated_at: Set(chrono::Utc::now()),
                is_deleted: Set(false),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .unwrap();
            let environment = environments::ActiveModel {
                project_id: Set(project.id),
                name: Set("prod".to_string()),
                slug: Set("prod".to_string()),
                host: Set("gone.example.test".to_string()),
                subdomain: Set("gone.example.test".to_string()),
                upstreams: Set(UpstreamList::default()),
                created_at: Set(chrono::Utc::now()),
                updated_at: Set(chrono::Utc::now()),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .unwrap();
            let current = seed_deployment(
                db.as_ref(),
                project.id,
                environment.id,
                "current",
                "completed",
            )
            .await;
            let mut serving: environments::ActiveModel = environment.into();
            serving.current_deployment_id = Set(Some(current.id));
            serving.update(db.as_ref()).await.unwrap();
            deployment_containers::Entity::insert(container_row(
                current.id,
                node.id,
                "c-serving",
                "running",
                false,
            ))
            .exec(db.as_ref())
            .await
            .unwrap();
            let heartbeat = |seconds_ago: i64| {
                let mut row: nodes::ActiveModel = node.clone().into();
                row.status = Set("draining".to_string());
                row.last_heartbeat = Set(Some(
                    chrono::Utc::now() - chrono::Duration::seconds(seconds_ago),
                ));
                row
            };

            // Still heartbeating: forcing does not pull it out from under
            // its traffic, and nothing is touched.
            let fresh = heartbeat(5).update(db.as_ref()).await.unwrap();
            assert!(!node_is_unreachable(&fresh, chrono::Utc::now()));
            let err = service
                .remove_leftover_containers_with(&fresh, None, ServingContainers::RecordLost)
                .await
                .unwrap_err();
            assert!(
                matches!(err, NodeError::StillServing { count: 1, .. }),
                "{err:?}"
            );
            let err = service
                .remove_with(fresh.id, ServingContainers::RecordLost)
                .await
                .unwrap_err();
            assert!(
                matches!(err, NodeError::StillServing { count: 1, .. }),
                "{err:?}"
            );

            // Draining but silent past the threshold: gone. Without the
            // operator's say-so the refusal stands.
            let silent = heartbeat(NODE_HEARTBEAT_STALE_SECS + 30)
                .update(db.as_ref())
                .await
                .unwrap();
            assert!(node_is_unreachable(&silent, chrono::Utc::now()));
            let err = service.remove(silent.id).await.unwrap_err();
            assert!(
                matches!(err, NodeError::StillServing { count: 1, .. }),
                "{err:?}"
            );
            assert_eq!(
                service.serving_environments(silent.id).await.unwrap(),
                vec!["environment 'prod' of project 'Gone Node'".to_string()]
            );

            let outcome = service
                .remove_leftover_containers_with(&silent, None, ServingContainers::RecordLost)
                .await
                .unwrap();
            assert_eq!(
                outcome.unremoved_count, 0,
                "a serving container is no leftover"
            );
            let removal = service
                .remove_with(silent.id, ServingContainers::RecordLost)
                .await
                .unwrap();
            assert_eq!(
                removal.lost_environments,
                vec!["environment 'prod' of project 'Gone Node'".to_string()]
            );
            assert!(nodes::Entity::find_by_id(silent.id)
                .one(db.as_ref())
                .await
                .unwrap()
                .is_none());
            let lost = deployment_containers::Entity::find()
                .filter(deployment_containers::Column::ContainerId.eq("c-serving"))
                .one(db.as_ref())
                .await
                .unwrap()
                .expect("the row is kept");
            assert_eq!(lost.status.as_deref(), Some(CONTAINER_STATUS_ORPHANED));
            assert!(lost.deleted_at.is_some());
            assert!(
                lost.error_message
                    .as_deref()
                    .is_some_and(|note| note.contains("worker-gone")),
                "{:?}",
                lost.error_message
            );
        }

        /// Without an agent nothing is confirmed: every leftover is reported
        /// and no row is rewritten.
        #[tokio::test]
        async fn an_unreachable_node_reports_every_leftover() {
            let service = NodeService::new(Arc::new(removable_database(|db| db).into_connection()));

            let outcome = service
                .remove_leftover_containers(&node(), None)
                .await
                .unwrap();

            assert_eq!(outcome.confirmed_gone, 0);
            assert_eq!(outcome.unremoved.len(), 2);
            assert!(outcome
                .unremoved
                .iter()
                .all(|line| line.contains("cannot be reached")));
        }
    }

    /// Never heard from, or silent past the threshold, is unreachable
    /// whatever the status; a recent heartbeat is not, even while draining
    /// or marked offline (ADR 057).
    #[test]
    fn a_node_is_unreachable_once_silent_past_the_threshold() {
        let now = chrono::Utc::now();
        let with = |status: &str, seconds_ago: Option<i64>| {
            let mut node = sample_node();
            node.status = status.to_string();
            node.last_heartbeat = seconds_ago.map(|s| now - chrono::Duration::seconds(s));
            node
        };
        assert!(node_is_unreachable(&with("active", None), now));
        // An `offline` written just after a heartbeat brought the node back
        // does not make it removable as gone.
        assert!(!node_is_unreachable(&with("offline", Some(1)), now));
        assert!(node_is_unreachable(
            &with("draining", Some(NODE_HEARTBEAT_STALE_SECS + 1)),
            now
        ));
        assert!(!node_is_unreachable(
            &with("draining", Some(NODE_HEARTBEAT_STALE_SECS - 1)),
            now
        ));
        assert!(!node_is_unreachable(&with("active", Some(0)), now));
    }

    #[tokio::test]
    async fn test_affected_deployments_empty() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<deployment_containers::Model>::new()])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let affected = service.affected_deployments(99).await.unwrap();
        assert!(affected.is_empty());
    }

    #[tokio::test]
    async fn test_retire_containers_on_node() {
        // 2 containers for deployment 10 on node 5
        let c1 = sample_container(1, 10, 5);
        let c2 = sample_container(2, 10, 5);

        // After update, containers come back with deleted status
        let mut c1_updated = sample_container(1, 10, 5);
        c1_updated.status = Some("removed".to_string());
        c1_updated.deleted_at = Some(chrono::Utc::now());
        let mut c2_updated = sample_container(2, 10, 5);
        c2_updated.status = Some("removed".to_string());
        c2_updated.deleted_at = Some(chrono::Utc::now());

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // find containers on node for deployment
            .append_query_results(vec![vec![c1, c2]])
            // update c1
            .append_query_results(vec![vec![c1_updated]])
            // update c2
            .append_query_results(vec![vec![c2_updated]])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let count = service
            .retire_containers_on_node(5, 10, &HashSet::new(), RetireReason::Drain)
            .await
            .unwrap();
        assert_eq!(count, 2);
    }

    // ── mark_active (undrain) tests ──────────────────────────────

    #[tokio::test]
    async fn test_mark_active_decides_in_the_update_itself() {
        let mut reactivated = sample_node();
        reactivated.status = "active".to_string();

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![reactivated]])
                .into_connection(),
        );
        let service = NodeService::new(db.clone());

        service.mark_active(1).await.expect("undrained");
        drop(service);

        // A single statement: nothing read first that could be out of date by the write.
        let log = Arc::try_unwrap(db)
            .expect("service dropped its connection clone")
            .into_transaction_log();
        assert_eq!(log.len(), 1, "{log:?}");
        let statement = &log[0].statements()[0];
        assert!(
            statement.sql.contains(STATUS_AFTER_UNDRAIN_SQL),
            "{}",
            statement.sql
        );
        assert!(
            statement
                .sql
                .contains(r#""drain_requested_at" IS NOT NULL"#),
            "{}",
            statement.sql
        );
    }

    #[tokio::test]
    async fn test_mark_active_rejects_active_node() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<nodes::Model>::new()])
            .append_query_results(vec![vec![sample_node()]]) // status = "active"
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let error = service.mark_active(1).await.unwrap_err();
        assert!(
            matches!(&error, NodeError::Validation { message } if message.contains("'active'")),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn test_mark_active_rejects_offline_node_with_no_drain() {
        let mut offline_node = sample_node();
        offline_node.status = "offline".to_string();

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<nodes::Model>::new()])
            .append_query_results(vec![vec![offline_node]])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let error = service.mark_active(1).await.unwrap_err();
        assert!(
            matches!(&error, NodeError::Validation { message } if message.contains("'offline'")),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn test_mark_active_not_found() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<nodes::Model>::new()])
            .append_query_results(vec![Vec::<nodes::Model>::new()])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let result = service.mark_active(999).await;
        assert!(matches!(
            result.unwrap_err(),
            NodeError::NotFoundById { node_id: 999 }
        ));
    }

    #[tokio::test]
    async fn builder_limits_update_only_the_worker_record() {
        let node = sample_node();
        let limits = temps_deployer::build_protocol::BuildLimits {
            concurrency: 3,
            queue_wait_seconds: 45,
            build_timeout_seconds: 600,
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![node]])
                .append_query_results([vec![std::collections::BTreeMap::from([(
                    "revision".to_string(),
                    sea_orm::Value::from("1"),
                )])]])
                .into_connection(),
        );
        let service = NodeService::new(db.clone());
        assert_eq!(
            service.set_build_limits(1, limits, None).await.unwrap(),
            "1"
        );
        drop(service);
        let db = Arc::try_unwrap(db).unwrap();
        let log = format!("{:?}", db.into_transaction_log());
        assert!(log.contains("build_limits"));
        assert!(log.contains("queue_wait_seconds"));
        assert!(log.contains("600"));
    }
    #[tokio::test]
    async fn builder_limits_versions_increase_under_concurrent_saves() {
        let db = match temps_test_utils::TestDatabase::new().await {
            Ok(db) => db,
            Err(error) => {
                eprintln!("Database unavailable; skipping builder version integration: {error}");
                return;
            }
        };
        let conn = db.db.clone();
        let schema = sea_orm::Schema::new(sea_orm::DatabaseBackend::Postgres);
        conn.execute(
            conn.get_database_backend()
                .build(&schema.create_table_from_entity(nodes::Entity)),
        )
        .await
        .unwrap();
        let active: nodes::ActiveModel = sample_node().into();
        active.insert(conn.as_ref()).await.unwrap();
        let service = NodeService::new(conn.clone());
        let first = temps_deployer::build_protocol::BuildLimits {
            concurrency: 8,
            ..Default::default()
        };
        let last = temps_deployer::build_protocol::BuildLimits {
            concurrency: 1,
            ..Default::default()
        };
        let (a, b) = tokio::join!(
            service.set_build_limits(1, first, None),
            service.set_build_limits(1, last, None)
        );
        a.unwrap();
        b.unwrap();
        let value = service.get_by_id(1).await.unwrap().build_limits.unwrap();
        assert_eq!(value["_version"], 2);
        assert_eq!(service.set_build_limits(1, last, None).await.unwrap(), "3");
        let value = service.get_by_id(1).await.unwrap().build_limits.unwrap();
        assert_eq!(value["_version"], 3);
        assert_eq!(value["concurrency"], 1);
    }

    /// #2081: admin A reads the limits, admin B saves, then A saves what it
    /// read with one field changed. A's save must be refused, not revert B's.
    #[tokio::test]
    async fn a_build_limits_save_from_a_stale_read_is_refused() {
        let db = match temps_test_utils::TestDatabase::new().await {
            Ok(db) => db,
            Err(error) => {
                eprintln!("Database unavailable; skipping stale build limits test: {error}");
                return;
            }
        };
        let conn = db.db.clone();
        let schema = sea_orm::Schema::new(sea_orm::DatabaseBackend::Postgres);
        conn.execute(
            conn.get_database_backend()
                .build(&schema.create_table_from_entity(nodes::Entity)),
        )
        .await
        .unwrap();
        let active: nodes::ActiveModel = sample_node().into();
        active.insert(conn.as_ref()).await.unwrap();
        let service = NodeService::new(conn.clone());

        let read_by_a = service.get_build_limits(1).await.unwrap();
        assert!(read_by_a.is_default);
        assert_eq!(read_by_a.revision, "0");
        let read_by_b = service.get_build_limits(1).await.unwrap();
        let saved_by_b = temps_deployer::build_protocol::BuildLimits {
            concurrency: 4,
            ..read_by_b.limits
        };
        let b_revision = service
            .set_build_limits(1, saved_by_b, Some(&read_by_b.revision))
            .await
            .unwrap();
        assert_eq!(b_revision, "1");

        let saved_by_a = temps_deployer::build_protocol::BuildLimits {
            build_timeout_seconds: 900,
            ..read_by_a.limits
        };
        match service
            .set_build_limits(1, saved_by_a, Some(&read_by_a.revision))
            .await
        {
            Err(NodeError::StaleRevision(stale)) => {
                assert_eq!(stale.expected, "0");
                assert_eq!(stale.current, "1");
                assert!(stale.resource.contains("node 1"), "{stale}");
            }
            other => panic!("expected a stale revision, got {other:?}"),
        }
        let stored = service.get_build_limits(1).await.unwrap();
        assert_eq!(stored.limits, saved_by_b, "B's save is kept");
        assert_eq!(stored.revision, "1");

        // Re-read and saved again, A's change applies on top of B's.
        let saved_by_a = temps_deployer::build_protocol::BuildLimits {
            build_timeout_seconds: 900,
            ..stored.limits
        };
        assert_eq!(
            service
                .set_build_limits(1, saved_by_a, Some(&stored.revision))
                .await
                .unwrap(),
            "2"
        );
        // A client that sends no revision still saves (older CLIs).
        assert_eq!(
            service.set_build_limits(1, saved_by_b, None).await.unwrap(),
            "3"
        );
    }
    #[tokio::test]
    async fn builder_limits_reject_missing_node_and_non_worker() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<nodes::Model>::new()])
            .into_connection();
        let service = NodeService::new(Arc::new(db));
        assert!(matches!(
            service.set_build_limits(99, Default::default(), None).await,
            Err(NodeError::NotFoundById { node_id: 99 })
        ));
        let mut node = sample_node();
        node.role = "edge".into();
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node]])
            .into_connection();
        let service = NodeService::new(Arc::new(db));
        assert!(matches!(
            service.set_build_limits(1, Default::default(), None).await,
            Err(NodeError::Validation { .. })
        ));
    }
    #[tokio::test]
    async fn builder_limits_validate_before_accessing_storage() {
        let service = NodeService::new(Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres).into_connection(),
        ));
        assert!(matches!(
            service
                .set_build_limits(
                    1,
                    temps_deployer::build_protocol::BuildLimits {
                        concurrency: 0,
                        ..Default::default()
                    },
                    None,
                )
                .await,
            Err(NodeError::Validation { .. })
        ));
    }
    #[tokio::test]
    async fn builder_limits_report_node_removed_during_save() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![sample_node()]])
            .append_query_results([
                Vec::<std::collections::BTreeMap<String, sea_orm::Value>>::new(),
            ])
            .append_query_results([Vec::<nodes::Model>::new()])
            .into_connection();
        let service = NodeService::new(Arc::new(db));
        assert!(matches!(
            service.set_build_limits(1, Default::default(), None).await,
            Err(NodeError::NotFoundById { node_id: 1 })
        ));
    }
    #[tokio::test]
    async fn builder_limits_report_database_failure() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("worker lookup unavailable".into())])
            .into_connection();
        let service = NodeService::new(Arc::new(db));
        assert!(matches!(
            service.set_build_limits(1, Default::default(), None).await,
            Err(NodeError::Database(_))
        ));
    }

    #[tokio::test]
    async fn set_public_ingress_enabled_updates_worker() {
        let node = sample_node();
        let mut updated = node.clone();
        updated.public_ingress_enabled = true;
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node], vec![updated.clone()]])
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let result = service.set_public_ingress_enabled(1, true).await;

        let returned = result.expect("worker ingress enable should succeed");
        assert!(returned.public_ingress_enabled);
    }

    #[tokio::test]
    async fn set_public_ingress_enabled_rejects_missing_node() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<nodes::Model>::new()])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        assert!(matches!(
            service.set_public_ingress_enabled(99, true).await,
            Err(NodeError::NotFoundById { node_id: 99 })
        ));
    }

    #[tokio::test]
    async fn set_public_ingress_enabled_rejects_non_worker() {
        let mut node = sample_node();
        node.role = "control-plane".to_string();
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node]])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        assert!(matches!(
            service.set_public_ingress_enabled(1, true).await,
            Err(NodeError::Validation { .. })
        ));
    }

    #[tokio::test]
    async fn set_public_ingress_enabled_reports_database_error() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom(
                "node lookup unavailable".to_string(),
            )])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        assert!(matches!(
            service.set_public_ingress_enabled(1, true).await,
            Err(NodeError::Database(_))
        ));
    }

    #[tokio::test]
    async fn disabling_public_ingress_clears_reported_readiness() {
        let mut node = sample_node();
        node.public_ingress_enabled = true;
        node.public_ingress_running = Some(true);
        node.public_ingress_certificate_count = Some(2);
        node.public_ingress_route_count = Some(3);
        node.public_ingress_unsupported_route_count = Some(1);
        node.public_ingress_unsupported_reasons = serde_json::json!(["unsupported test route"]);
        let mut updated = node.clone();
        updated.public_ingress_enabled = false;
        updated.public_ingress_running = Some(false);
        updated.public_ingress_certificate_count = Some(0);
        updated.public_ingress_route_count = Some(0);
        updated.public_ingress_unsupported_route_count = Some(0);
        updated.public_ingress_unsupported_reasons = serde_json::json!([]);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node], vec![updated]])
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let returned = service
            .set_public_ingress_enabled(1, false)
            .await
            .expect("worker ingress disable should succeed");
        assert!(!returned.public_ingress_enabled);
        assert_eq!(returned.public_ingress_running, Some(false));
        assert_eq!(returned.public_ingress_route_count, Some(0));
        assert_eq!(
            returned.public_ingress_unsupported_reasons,
            serde_json::json!([])
        );
    }

    #[test]
    fn public_ingress_heartbeat_rejects_negative_and_overflow_counts() {
        for counts in [
            (-1, 0, 0),
            (0, -1, 0),
            (0, 0, -1),
            (i64::from(i32::MAX) + 1, 0, 0),
        ] {
            assert!(matches!(
                PublicIngressHeartbeatUpdate::validated(
                    true,
                    None,
                    counts.0,
                    counts.1,
                    counts.2,
                    Vec::new(),
                ),
                Err(NodeError::Validation { .. })
            ));
        }
    }

    #[test]
    fn public_ingress_heartbeat_bounds_unsupported_reasons() {
        let too_many = vec![
            "unsupported".to_string();
            PublicIngressHeartbeatUpdate::MAX_UNSUPPORTED_REASONS + 1
        ];
        assert!(matches!(
            PublicIngressHeartbeatUpdate::validated(true, None, 0, 0, 0, too_many),
            Err(NodeError::Validation { .. })
        ));

        let too_long =
            vec!["x".repeat(PublicIngressHeartbeatUpdate::MAX_UNSUPPORTED_REASON_CHARS + 1)];
        assert!(matches!(
            PublicIngressHeartbeatUpdate::validated(true, None, 0, 0, 0, too_long),
            Err(NodeError::Validation { .. })
        ));
    }

    #[test]
    fn public_ingress_heartbeat_accepts_boundary_values() {
        let reasons = vec![
            "x".repeat(PublicIngressHeartbeatUpdate::MAX_UNSUPPORTED_REASON_CHARS);
            PublicIngressHeartbeatUpdate::MAX_UNSUPPORTED_REASONS
        ];
        let update =
            PublicIngressHeartbeatUpdate::validated(true, None, i64::from(i32::MAX), 0, 0, reasons);
        assert!(update.is_ok());
    }

    #[tokio::test]
    async fn heartbeat_validates_public_ingress_before_database_access() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let service = NodeService::new(Arc::new(db));
        let request = HeartbeatRequest {
            deployments_without_resolver: None,
            capacity: serde_json::json!({}),
            labels: None,
            architecture: None,
            dns_resolver: None,
            docker_socket_projects: None,
            overlay: None,
            occupied_ranges: None,
            overlay_vxlan_vni: None,
            public_ingress: Some(PublicIngressHeartbeatUpdate {
                running: true,
                last_error: None,
                certificate_count: -1,
                route_count: 0,
                unsupported_route_count: 0,
                unsupported_reasons: Vec::new(),
            }),
        };

        assert!(matches!(
            service.heartbeat(42, request).await,
            Err(NodeError::Validation { .. })
        ));
    }

    fn label_heartbeat(labels: serde_json::Value) -> HeartbeatRequest {
        HeartbeatRequest {
            deployments_without_resolver: None,
            capacity: serde_json::json!({}),
            labels: Some(labels),
            architecture: None,
            dns_resolver: None,
            docker_socket_projects: None,
            overlay: None,
            occupied_ranges: None,
            overlay_vxlan_vni: None,
            public_ingress: None,
        }
    }

    /// Beat once reporting `reported`, as a node that has `labels` and waits
    /// for `waiting` once its row is locked. Returns what the heartbeat changed
    /// and the statements run.
    async fn heartbeat_reporting(
        reported: serde_json::Value,
        labels: serde_json::Value,
        waiting: Option<serde_json::Value>,
    ) -> (HeartbeatChanges, Vec<String>) {
        let node = sample_node();
        let node_id = node.id;
        let mut locked_node = node.clone();
        locked_node.labels = labels;
        locked_node.reported_labels = waiting;
        // Read when the heartbeat starts, locked, then returned by its write.
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![node.clone()], vec![locked_node], vec![node]])
                .into_connection(),
        );
        let service = NodeService::new(db.clone());
        let changes = service
            .heartbeat(node_id, label_heartbeat(reported))
            .await
            .unwrap();
        drop(service);
        let statements = Arc::try_unwrap(db)
            .unwrap()
            .into_transaction_log()
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(|statement| statement.sql.clone())
            .collect();
        (changes, statements)
    }

    fn writes(statements: &[String], column: &str) -> bool {
        statements.iter().any(|sql| {
            sql.starts_with("UPDATE")
                && sql
                    .split("RETURNING")
                    .next()
                    .is_some_and(|set| set.contains(&format!("\"{column}\" =")))
        })
    }

    #[tokio::test]
    async fn a_heartbeat_with_the_nodes_labels_asks_for_nothing() {
        let labels = serde_json::json!({ "region": "eu" });
        let (changes, statements) = heartbeat_reporting(labels.clone(), labels.clone(), None).await;
        assert_eq!(changes.label_request, None);
        assert!(!changes.labels_pending);
        assert!(!writes(&statements, "labels"), "{statements:?}");
        assert!(!writes(&statements, "reported_labels"), "{statements:?}");
    }

    /// A worker, or whoever holds its token, must not
    /// decide what may be placed on it by reporting labels.
    #[tokio::test]
    async fn a_heartbeat_never_changes_the_nodes_labels() {
        for (reported, labels) in [
            (
                serde_json::json!({ "tier": "secret", "temps.sh/role": "builder" }),
                serde_json::json!({}),
            ),
            // Leaving a role would let unpinned work onto the node.
            (
                serde_json::json!({}),
                serde_json::json!({ "temps.sh/role": "dedicated" }),
            ),
        ] {
            let (changes, statements) =
                heartbeat_reporting(reported.clone(), labels.clone(), None).await;
            assert_eq!(
                changes.label_request,
                Some(crate::services::node_label_changes::node_label_changes(
                    &labels, &reported
                ))
            );
            assert!(changes.labels_pending);
            assert!(!writes(&statements, "labels"), "{statements:?}");
            assert!(writes(&statements, "reported_labels"), "{statements:?}");
            assert!(
                statements.iter().any(|sql| sql.contains("FOR UPDATE")),
                "{statements:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_request_already_waiting_is_neither_stored_nor_audited_again() {
        let reported = serde_json::json!({ "region": "us" });
        let (changes, statements) = heartbeat_reporting(
            reported.clone(),
            serde_json::json!({ "region": "eu" }),
            Some(reported),
        )
        .await;
        assert_eq!(changes.label_request, None);
        assert!(changes.labels_pending);
        assert!(!writes(&statements, "reported_labels"), "{statements:?}");
    }

    #[tokio::test]
    async fn reporting_the_nodes_labels_again_withdraws_the_request() {
        let labels = serde_json::json!({ "region": "eu" });
        let (changes, statements) = heartbeat_reporting(
            labels.clone(),
            labels,
            Some(serde_json::json!({ "region": "us" })),
        )
        .await;
        assert_eq!(changes.label_request, None);
        assert!(!changes.labels_pending);
        assert!(writes(&statements, "reported_labels"), "{statements:?}");
    }

    #[tokio::test]
    async fn labels_too_large_to_approve_are_not_kept() {
        let (changes, statements) = heartbeat_reporting(
            serde_json::json!({ "k": "v".repeat(1_000) }),
            serde_json::json!({}),
            None,
        )
        .await;
        assert_eq!(changes.label_request, None);
        assert!(!changes.labels_pending);
        assert!(changes
            .labels_refused
            .is_some_and(|reason| reason.contains("longer")));
        assert!(!writes(&statements, "reported_labels"), "{statements:?}");
    }

    /// A heartbeat that fails leaves no request behind: it would never be
    /// audited, since a retry finds it already waiting.
    #[tokio::test]
    async fn a_failed_heartbeat_commits_no_label_request() {
        let mut node = sample_node();
        node.labels = serde_json::json!({ "region": "eu" });
        let node_id = node.id;
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![node.clone()], vec![node]])
                .append_query_errors([sea_orm::DbErr::Custom("down".to_string())])
                .into_connection(),
        );
        let service = NodeService::new(db.clone());
        let result = service
            .heartbeat(
                node_id,
                label_heartbeat(serde_json::json!({ "region": "us" })),
            )
            .await;
        assert!(matches!(result, Err(NodeError::Database(_))));
        drop(service);
        let log = format!("{:?}", Arc::try_unwrap(db).unwrap().into_transaction_log());
        assert!(log.contains("ROLLBACK"), "{log}");
        assert!(!log.contains("COMMIT"), "{log}");
    }

    #[tokio::test]
    async fn only_the_labels_the_node_asks_for_can_be_approved() {
        let shown = serde_json::json!({ "region": "us" });
        for waiting in [None, Some(serde_json::json!({ "tier": "secret" }))] {
            let mut node = sample_node();
            node.reported_labels = waiting;
            let service = NodeService::new(Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![node]])
                    .into_connection(),
            ));
            assert!(matches!(
                service.approve_labels(1, &shown).await,
                Err(NodeError::LabelRequestChanged { node_id: 1, .. })
            ));
        }

        let service = NodeService::new(Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<nodes::Model>::new()])
                .into_connection(),
        ));
        assert!(matches!(
            service.approve_labels(9, &shown).await,
            Err(NodeError::NotFoundById { node_id: 9 })
        ));
    }

    /// Against a real database: what a node reports, its approval, and its
    /// next heartbeat.
    #[tokio::test]
    async fn approved_labels_take_effect_and_a_rejoin_replaces_them() {
        let Some(test_db) = migrated_test_db().await else {
            return;
        };
        let service = NodeService::new(test_db.connection_arc());
        let registration = |labels: serde_json::Value| RegisterNodeRequest {
            name: "worker-labels".to_string(),
            token_hash: "hash".to_string(),
            token_encrypted: None,
            address: "https://203.0.113.50:3100".to_string(),
            private_address: "10.100.0.50".to_string(),
            public_endpoint: None,
            wg_public_key: None,
            role: "worker".to_string(),
            labels,
            edge_public_key: None,
            architecture: None,
            prior_token_hash: None,
            name_bound: false,
        };
        let joined = serde_json::json!({ "region": "eu" });
        let wanted = serde_json::json!({ "region": "eu", "temps.sh/role": "dedicated" });
        let node_id = service
            .register(registration(joined.clone()))
            .await
            .unwrap()
            .id;

        let changes = service
            .heartbeat(node_id, label_heartbeat(wanted.clone()))
            .await
            .unwrap();
        assert!(changes.labels_pending);
        assert_eq!(changes.label_request.unwrap().changes.len(), 1);
        let node = service.get_by_id(node_id).await.unwrap();
        assert_eq!(node.labels, joined);
        assert_eq!(node.reported_labels, Some(wanted.clone()));

        // Still asking: stored once.
        let again = service
            .heartbeat(node_id, label_heartbeat(wanted.clone()))
            .await
            .unwrap();
        assert!(again.labels_pending && again.label_request.is_none());

        assert!(matches!(
            service.approve_labels(node_id, &joined).await,
            Err(NodeError::LabelRequestChanged { .. })
        ));
        let approved = service.approve_labels(node_id, &wanted).await.unwrap();
        assert_eq!(approved.changes.changes[0].key, "temps.sh/role");
        assert_eq!(approved.node.labels, wanted);
        assert_eq!(approved.node.reported_labels, None);
        let settled = service
            .heartbeat(node_id, label_heartbeat(wanted.clone()))
            .await
            .unwrap();
        assert!(!settled.labels_pending);
        assert_eq!(service.get_by_id(node_id).await.unwrap().labels, wanted);

        service
            .heartbeat(node_id, label_heartbeat(serde_json::json!({})))
            .await
            .unwrap();
        let rejoined = service
            .register(registration(joined.clone()))
            .await
            .unwrap();
        assert_eq!(rejoined.labels, joined);
        assert_eq!(rejoined.reported_labels, None);
    }

    /// #1384: a failover that leaves replicas elsewhere records the ones it
    /// takes out of routing as `failed_over`, so they are restored when the
    /// node recovers; a drain keeps recording `retired`.
    #[tokio::test]
    async fn test_retire_reason_decides_the_status_of_unconfirmed_containers() {
        for (reason, expected) in [
            (RetireReason::Drain, CONTAINER_STATUS_RETIRED),
            (RetireReason::FailoverHistorical, CONTAINER_STATUS_RETIRED),
            (RetireReason::FailoverReplica, CONTAINER_STATUS_FAILED_OVER),
        ] {
            let container = sample_container(1, 10, 5);
            let mut updated = container.clone();
            updated.status = Some(expected.to_string());
            updated.deleted_at = Some(chrono::Utc::now());
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results(vec![vec![container]])
                    .append_query_results(vec![vec![updated]])
                    .into_connection(),
            );
            let service = NodeService::new(db.clone());
            let count = service
                .retire_containers_on_node(5, 10, &HashSet::new(), reason)
                .await
                .unwrap();
            assert_eq!(count, 1);
            drop(service);
            let db = Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
            let log = format!("{:?}", db.into_transaction_log());
            assert!(log.contains(expected), "{reason:?}: {log}");
        }
    }

    /// Greptile on #1395: a queued restore must not end the restore. Rows
    /// stay pending as `failed_over_recovering`, are selected again once the
    /// retry interval has passed, and settle only from a pending status.
    #[tokio::test]
    async fn test_queued_replica_restores_stay_pending_and_are_retried() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![Vec::<
                    std::collections::BTreeMap<String, sea_orm::Value>,
                >::new()])
                .append_exec_results(vec![sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let service = NodeService::new(db.clone());
        let retry_before = chrono::Utc::now() - chrono::Duration::minutes(10);
        service
            .failed_over_replicas_on_recovered_nodes(100, retry_before)
            .await
            .unwrap();
        assert_eq!(
            service.mark_failed_over_recovery_queued(&[]).await.unwrap(),
            0
        );
        assert_eq!(
            service
                .mark_failed_over_recovery_queued(&[9])
                .await
                .unwrap(),
            1
        );
        drop(service);

        let db = Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
        let log = db.into_transaction_log();
        assert_eq!(log.len(), 2, "an empty mark issues no statement");
        let select = &log[0].statements()[0];
        assert!(select.sql.contains(r#""deleted_at" <"#), "{}", select.sql);
        let select_values = format!("{:?}", select.values);
        assert!(
            select_values.contains(CONTAINER_STATUS_FAILED_OVER_RECOVERING),
            "{select_values}"
        );
        let mark = &log[1].statements()[0];
        assert!(mark.sql.contains(r#""deleted_at" ="#), "{}", mark.sql);
        let mark_values = format!("{:?}", mark.values);
        assert!(
            mark_values.contains(CONTAINER_STATUS_FAILED_OVER_RECOVERING),
            "{mark_values}"
        );
        assert!(
            !mark_values.contains("\"retired\""),
            "a queued restore is not settled: {mark_values}"
        );
    }

    /// A replica whose node could not be asked is moved behind the others
    /// (its `deleted_at` stamped) without leaving the pending statuses.
    #[tokio::test]
    async fn test_deferred_replicas_keep_their_status_and_move_behind() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_exec_results(vec![sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 2,
                }])
                .into_connection(),
        );
        let service = NodeService::new(db.clone());
        assert_eq!(service.defer_failed_over_replicas(&[]).await.unwrap(), 0);
        assert_eq!(
            service.defer_failed_over_replicas(&[3, 4]).await.unwrap(),
            2
        );
        drop(service);

        let db = Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
        let log = db.into_transaction_log();
        assert_eq!(log.len(), 1, "an empty defer issues no statement");
        let update = &log[0].statements()[0];
        assert!(
            update.sql.contains(r#"SET "deleted_at" ="#),
            "{}",
            update.sql
        );
        assert!(!update.sql.contains(r#""status" ="#), "{}", update.sql);
        let values = format!("{:?}", update.values);
        assert!(values.contains(CONTAINER_STATUS_FAILED_OVER), "{values}");
        assert!(
            values.contains(CONTAINER_STATUS_FAILED_OVER_RECOVERING),
            "{values}"
        );
    }

    #[tokio::test]
    async fn test_failed_over_replicas_are_found_only_on_active_nodes_and_settled_once() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![Vec::<
                    std::collections::BTreeMap<String, sea_orm::Value>,
                >::new()])
                .append_exec_results(vec![sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 2,
                }])
                .into_connection(),
        );
        let service = NodeService::new(db.clone());
        assert!(service
            .failed_over_replicas_on_recovered_nodes(100, chrono::Utc::now())
            .await
            .unwrap()
            .is_empty());
        assert_eq!(service.settle_failed_over_replicas(&[]).await.unwrap(), 0);
        assert_eq!(
            service.settle_failed_over_replicas(&[3, 4]).await.unwrap(),
            2
        );
        drop(service);

        let db = Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
        let log = db.into_transaction_log();
        assert_eq!(log.len(), 2, "an empty settle issues no statement");
        let select = &log[0].statements()[0];
        assert!(select.sql.contains("LIMIT"), "{}", select.sql);
        let select_values = format!("{:?}", select.values);
        assert!(select_values.contains("failed_over"), "{select_values}");
        assert!(select_values.contains("active"), "{select_values}");
        // CodeRabbit on #2287: a node whose lost managed services or cluster
        // members are not restored yet waits, so the redeploy sees them.
        assert!(
            select.sql.contains(
                "NOT EXISTS (SELECT 1 FROM external_services WHERE external_services.node_id = \
                 nodes.id AND external_services.status = 'unavailable')"
            ) && select.sql.contains(
                "NOT EXISTS (SELECT 1 FROM service_members WHERE service_members.node_id = \
                 nodes.id AND service_members.status = 'unreachable')"
            ),
            "{}",
            select.sql
        );
        let update = &log[1].statements()[0];
        let update_values = format!("{:?}", update.values);
        // Only rows still `failed_over` become `retired`.
        assert!(update_values.contains("retired"), "{update_values}");
        assert!(update_values.contains("failed_over"), "{update_values}");
    }

    #[tokio::test]
    async fn test_retire_containers_on_node_empty() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<deployment_containers::Model>::new()])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let count = service
            .retire_containers_on_node(5, 10, &HashSet::new(), RetireReason::Drain)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    // ── reconcile_containers tests ──────────────────────────────

    #[tokio::test]
    async fn test_reconcile_marks_ghost_containers_as_deleted() {
        // DB has two containers, but agent only reports one
        let c1 = sample_container(1, 10, 5); // container_id = "container-1"
        let c2 = sample_container(2, 11, 5); // container_id = "container-2"

        let mut c2_updated = sample_container(2, 11, 5);
        c2_updated.status = Some("removed".to_string());
        c2_updated.deleted_at = Some(chrono::Utc::now());

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // list_containers_for_node
            .append_query_results(vec![vec![c1, c2]])
            // update c2 (ghost)
            .append_query_results(vec![vec![c2_updated]])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        // Agent reports only container-1 is running
        let actual = vec!["container-1".to_string()];
        let stale = service.reconcile_containers(5, &actual).await.unwrap();
        assert_eq!(stale, 1);
    }

    #[tokio::test]
    async fn test_reconcile_no_stale_containers() {
        // DB has two containers, agent reports both
        let c1 = sample_container(1, 10, 5);
        let c2 = sample_container(2, 11, 5);

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![c1, c2]])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let actual = vec!["container-1".to_string(), "container-2".to_string()];
        let stale = service.reconcile_containers(5, &actual).await.unwrap();
        assert_eq!(stale, 0);
    }

    #[tokio::test]
    async fn test_reconcile_empty_node() {
        // DB has no containers, agent reports none
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<deployment_containers::Model>::new()])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let stale = service.reconcile_containers(5, &[]).await.unwrap();
        assert_eq!(stale, 0);
    }

    #[tokio::test]
    async fn test_reconcile_all_containers_gone() {
        // DB has two containers, agent reports none (all crashed)
        let c1 = sample_container(1, 10, 5);
        let c2 = sample_container(2, 11, 5);

        let mut c1_updated = sample_container(1, 10, 5);
        c1_updated.status = Some("removed".to_string());
        c1_updated.deleted_at = Some(chrono::Utc::now());
        let mut c2_updated = sample_container(2, 11, 5);
        c2_updated.status = Some("removed".to_string());
        c2_updated.deleted_at = Some(chrono::Utc::now());

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // list_containers_for_node
            .append_query_results(vec![vec![c1, c2]])
            // update c1
            .append_query_results(vec![vec![c1_updated]])
            // update c2
            .append_query_results(vec![vec![c2_updated]])
            .into_connection();
        let service = NodeService::new(Arc::new(db));

        let stale = service.reconcile_containers(5, &[]).await.unwrap();
        assert_eq!(stale, 2);
    }
}

#[cfg(test)]
mod host_policy_change_tests {
    use super::host_policy_change;
    use serde_json::json;

    fn capacity(denied: &[&str]) -> serde_json::Value {
        json!({ "cpu_cores": 2, "host_policy": { "denied_capabilities": denied, "pinned_compose_checks": [] } })
    }

    /// A stored capacity: what the node last advertised, and what the audit
    /// log last recorded for it.
    fn stored(denied: &[&str], recorded: &[&str]) -> serde_json::Value {
        let mut stored = capacity(denied);
        stored["host_policy_recorded"] = capacity(recorded)["host_policy"].clone();
        stored
    }

    /// ADR-135 §9: a worker's policy is compared with the last one recorded
    /// in the audit log, and with "denies nothing" while there is none, like
    /// the control plane's. A node that reports nothing is never a change.
    #[test]
    fn a_policy_change_is_measured_from_the_last_recorded_one_or_from_nothing() {
        let older_agent = json!({ "cpu_cores": 2 });

        let first = host_policy_change(4, "worker-1", &older_agent, &capacity(&["container_exec"]))
            .expect("a first report that denies something is recorded");
        assert_eq!(first.changes.added_capabilities, ["container_exec"]);
        assert_eq!(first.node_name, "worker-1");
        assert!(host_policy_change(4, "worker-1", &older_agent, &capacity(&[])).is_none());

        let same = stored(&["container_exec"], &["container_exec"]);
        assert!(host_policy_change(4, "worker-1", &same, &capacity(&["container_exec"])).is_none());
        let lifted = host_policy_change(4, "worker-1", &same, &capacity(&[]))
            .expect("lifting a denial is recorded");
        assert_eq!(lifted.changes.removed_capabilities, ["container_exec"]);

        assert!(host_policy_change(4, "worker-1", &same, &older_agent).is_none());
    }

    /// The advertisement is stored before its audit row is written. If that
    /// write fails, the next identical heartbeat still reports the change.
    #[test]
    fn a_change_that_was_stored_but_never_recorded_is_reported_again() {
        let unrecorded = capacity(&["container_exec"]);
        assert_eq!(
            host_policy_change(4, "worker-1", &unrecorded, &unrecorded)
                .expect("still not recorded")
                .changes
                .added_capabilities,
            ["container_exec"]
        );
        // The same for lifting one: the record says it was denied.
        let lifted = stored(&[], &["container_exec"]);
        assert_eq!(
            host_policy_change(4, "worker-1", &lifted, &capacity(&[]))
                .expect("still not recorded")
                .changes
                .removed_capabilities,
            ["container_exec"]
        );
    }

    /// Regression: the audit row of a change was stored and marking it as
    /// recorded failed, so the record still said the older policy. A node
    /// that then went back to the older policy compared equal to the record,
    /// and the audit log kept saying it denied what it no longer did.
    #[test]
    fn going_back_to_the_recorded_policy_after_an_unmarked_record_is_a_change() {
        let mut unmarked = stored(&["container_exec"], &[]);
        unmarked["host_policy_recording"] = capacity(&["container_exec"])["host_policy"].clone();

        let back = host_policy_change(4, "worker-1", &unmarked, &capacity(&[]))
            .expect("the audit log may end with the denial");
        assert_eq!(back.changes.removed_capabilities, ["container_exec"]);
        assert!(back.changes.added_capabilities.is_empty());
        assert!(back.back_at_recorded);

        // Still at the policy being recorded: measured from the record, and
        // recorded again, as before.
        let again = host_policy_change(4, "worker-1", &unmarked, &capacity(&["container_exec"]))
            .expect("not marked as recorded yet");
        assert_eq!(again.changes.added_capabilities, ["container_exec"]);
        assert!(!again.back_at_recorded);

        // On to a third policy: measured from the record too.
        let third = host_policy_change(4, "worker-1", &unmarked, &capacity(&["self_update"]))
            .expect("a change");
        assert_eq!(third.changes.added_capabilities, ["self_update"]);
        assert!(third.changes.removed_capabilities.is_empty());

        // Nothing being recorded: the recorded policy is the last one.
        let settled = stored(&[], &[]);
        assert!(host_policy_change(4, "worker-1", &settled, &capacity(&[])).is_none());
    }

    /// An agent rolled back to a version without the file reports nothing for
    /// a while. That neither clears the record nor makes the same policy new.
    #[test]
    fn a_silent_agent_does_not_make_the_same_policy_look_new() {
        let mut silent = json!({ "cpu_cores": 2 });
        temps_host_policy::HostPolicyAdvertisement::carry_recorded(
            &mut silent,
            &stored(&["container_exec"], &["container_exec"]),
        );
        assert!(
            host_policy_change(4, "worker-1", &silent, &capacity(&["container_exec"])).is_none()
        );
    }
}
