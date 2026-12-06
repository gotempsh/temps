// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Per-deployment DNS publisher for the internal `*.temps.local` zone.
//!
//! ADR-012-lite: every environment with a current deployment gets a
//! stable hostname `<env-slug>.<project-slug>.temps.local`. The registry
//! holds a **multi-A** set for it: every node's bridge gateway IP — i.e.
//! the IP every internal edge-proxy listener binds to — and the control
//! plane's app-network gateway while its own internal proxy serves there.
//!
//! Each resolver answers with **its own node's address only**
//! ([`scope_internal_names`], ADR-104 D6): the internal proxy identifies a
//! caller through its own host's Docker daemon, so a container that reached
//! another node's proxy was refused as an unknown workload, depending on
//! which address its resolver library happened to pick. Every call now goes
//! to the caller's own node, whose proxy fans out to whichever container is
//! actually serving the deployment right now, on any node.
//!
//! This decouples client-side DNS from container churn: redeploys
//! don't change the FQDN's record set, so even DNS-caching clients
//! (JVM `networkaddress.cache.ttl=-1`, every connection-pooling HTTP
//! client) keep working through redeploys.
//!
//! ## Where this fits
//!
//! - **Source of truth:** `environments.current_deployment_id` joined
//!   with `projects.slug` + `environments.slug` and `nodes.compute_cidr`.
//! - **Sink:** [`crate::services::DnsRegistry::replace_endpoints_for_owner`]
//!   under [`OwnerKind::Environment`], with `owner_id = environment.id`.
//!   The environment owns the name (ADR-055 §10): before, the owner was the
//!   deployment, a new id on every redeploy, which made every redeploy
//!   collide with the previous one on the same `(fqdn, A, bridge IP)`.
//! - **Trigger:** called from the same path that reloads the L7 route
//!   table after `current_deployment_id` changes (PG NOTIFY → listener).
//!   Keeps DNS and route-table in lockstep with one source of truth.
//!
//! ## Idempotence
//!
//! [`reconcile_all`] is whole-set idempotent: it computes the desired
//! record set for every active deployment and replaces each owner's
//! records via the registry's atomic per-owner replace. Safe to run on
//! every route reload; the registry only bumps generation when records
//! actually change.
//!
//! ## Multi-A semantics
//!
//! For one environment, we emit N records (one per node) with the same
//! FQDN, all `record_type=A`, each with the `node_id` it is for (`NULL` for
//! the control plane). The registry's unique index on
//! `(fqdn, record_type, target_ip)` accepts this. Resolvers do not serve the
//! set as it is: the worker sync endpoint and the control plane's own feeder
//! pass the zone through [`scope_internal_names`], so each node's containers
//! get their own node's address.

use std::sync::Arc;

use std::collections::HashSet;

use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QuerySelect};
use temps_entities::{deployments, environments, nodes, projects, service_endpoints};
use tracing::{debug, info, warn};

use crate::services::dns_registry::{
    DnsRegistry, DnsRegistryError, EndpointDraft, OwnerKind, RecordType,
};

/// TTL on the deployment FQDN. Short enough that node-set changes
/// (worker added / removed) propagate within seconds; long enough that
/// busy clients aren't re-resolving on every connect. Resolvers honor
/// this verbatim.
const DEPLOYMENT_TTL_SECS: i32 = 10;

/// Port advertised in the A record. Internal edge proxy always binds
/// `:80` on the bridge gateway — TLS terminates at the public edge,
/// the internal name is plain HTTP only (overlay-only, not exposed).
/// `target_port` is informational on A records; only used by clients
/// that resolve port via SRV-like pathways. Kept for symmetry with
/// the rest of the registry.
const INTERNAL_PROXY_PORT: i32 = 80;

pub struct DeploymentDnsPublisher {
    db: Arc<DatabaseConnection>,
    registry: Arc<DnsRegistry>,
    /// The control plane's app-network gateway while its resolver serves
    /// there (ADR-104 D3), shared with the deployer. `None` for a publisher
    /// that never points names at the control plane.
    control_plane_gateway: Option<temps_node_dns::OverlayDnsSlot>,
    /// When this process started watching heartbeats: a node's silence
    /// counts from here ([`temps_core::node_liveness::heartbeat_is_stale`]),
    /// the same moment the route table counts from.
    watching_since: chrono::DateTime<chrono::Utc>,
    /// Held across each reconcile, from reading the nodes to the last
    /// publish, and across a removal: every route reload starts one, and
    /// without it a run that read the nodes earlier could publish after a
    /// later one.
    publish_lock: tokio::sync::Mutex<()>,
}

/// How often [`DeploymentDnsPublisher::run_silence_watch`] reads which workers
/// are silent: one indexed query of the small `nodes` table, at the route
/// table's own cadence, so a name's fallback follows within seconds of the
/// routes and a failed announcement is retried as soon.
const SILENCE_POLL: std::time::Duration = std::time::Duration::from_secs(5);

/// Where one environment's name points: a node's bridge gateway, or the
/// control plane's app-network gateway (`node_id` `None`, ADR-104 D3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameTarget {
    pub node_id: Option<i32>,
    pub ip: String,
}

/// The addresses every environment's name points at (ADR-104 D3, D6): every
/// worker's bridge gateway, and the control plane's app-network gateway while
/// its internal proxy serves there, with or without workers. Each resolver
/// then answers with its own entry only ([`scope_internal_names`]). IPv6
/// gateways are skipped: the internal names are A records.
///
/// A control-plane gateway equal to a worker's bridge address adds no
/// target: the registry keys records by `(fqdn, record_type, target_ip)`, so a
/// second draft for that address would overwrite the worker's `node_id` with
/// `NULL` and drop the name from that worker's view. The worker keeps the
/// record, and the control plane's resolver recognises it as its own by
/// address ([`ResolverScope::ControlPlane`]).
pub fn name_targets(
    worker_bridges: Vec<(i32, String)>,
    control_plane_gateway: Option<std::net::IpAddr>,
) -> Vec<NameTarget> {
    let control_plane = control_plane_gateway
        .filter(std::net::IpAddr::is_ipv4)
        .map(|gateway| gateway.to_string())
        .filter(|gateway| !worker_bridges.iter().any(|(_, ip)| ip == gateway))
        .map(|ip| NameTarget { node_id: None, ip });
    worker_bridges
        .into_iter()
        .map(|(node_id, ip)| NameTarget {
            node_id: Some(node_id),
            ip,
        })
        .chain(control_plane)
        .collect()
}

/// Whose resolver a view of the zone is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolverScope {
    /// The control plane's resolver, on its app-network gateway `gateway`
    /// while its internal proxy serves there. Its records carry `node_id`
    /// `NULL`; a worker's record at the gateway's own address is its too
    /// (see [`name_targets`]). With `gateway` `None` nothing serves those
    /// records, so they are dropped and the workers' addresses answered.
    ControlPlane { gateway: Option<std::net::IpAddr> },
    /// A worker's resolver, on its overlay bridge (`nodes.id`).
    Worker(i32),
}

impl ResolverScope {
    /// Whether `record` is this resolver's own proxy. `gateway` is the
    /// control plane's serving gateway, formatted once per view: without
    /// one, no record is the control plane's.
    fn owns(self, record: &service_endpoints::Model, gateway: Option<&str>) -> bool {
        match self {
            ResolverScope::ControlPlane { .. } => gateway.is_some_and(|gateway| {
                record.node_id.is_none() || record.target_ip.as_deref() == Some(gateway)
            }),
            ResolverScope::Worker(id) => record.node_id == Some(id),
        }
    }
}

/// Owner kinds whose A records are internal-proxy addresses, one per node:
/// an environment's name and its subdomain alias (and the legacy
/// deployment-owned name an older binary may still write).
fn is_internal_proxy_name(record: &service_endpoints::Model) -> bool {
    record.record_type == RecordType::A.as_str()
        && [
            OwnerKind::Environment.as_str(),
            OwnerKind::EnvironmentSubdomain.as_str(),
            OwnerKind::Deployment.as_str(),
        ]
        .contains(&record.owner_kind.as_str())
}

/// The zone as the resolver of `scope` serves it (ADR-104 D6).
///
/// An environment's name is answered with the caller's own node's internal
/// proxy only. That proxy knows who the caller is: it identifies callers
/// through its own host's Docker daemon, re-checked per request, and refuses
/// a container it cannot see as an unknown workload (403), even one of the
/// route's own project. A multi-A answer left the choice to each client's
/// resolver library, which sorts, rotates or races addresses as it likes, so
/// same-project calls failed depending on the library and the node.
///
/// When the scope has no entry for a name (its proxy is not serving, or the
/// node has no bridge yet), the other nodes' addresses are answered as
/// before, so the name still resolves; nobody gets the control plane's
/// app-network gateway then (a worker cannot route to it, and on the control
/// plane nothing serves it). Every other
/// record is kept as it is: a service member or role legitimately lives on
/// one node and is reached across the overlay.
///
/// Workers in `silent` (sorted), whose heartbeat is stale
/// ([`temps_core::node_liveness::heartbeat_is_stale`]), are left out of that
/// fallback while another worker can answer: their proxy is unreachable, and
/// the caller would otherwise get an address nothing answers on. A silent
/// worker keeps its own entry in its own view: its containers still reach
/// their own proxy, the only one that can identify them, and a heartbeat that
/// stopped arriving does not mean its node's network did. When every worker
/// with the name is silent, they are all kept: withdrawing every address
/// would turn a lost network path into NXDOMAIN, which clients cache.
///
/// Pure, and applied to a full snapshot: the sync endpoint always serves the
/// whole zone, so a name's records are always all present together.
pub fn scope_internal_names(
    records: Vec<service_endpoints::Model>,
    scope: ResolverScope,
    silent: &[i32],
) -> Vec<service_endpoints::Model> {
    let gateway = match scope {
        ResolverScope::ControlPlane { gateway } => gateway.map(|gateway| gateway.to_string()),
        ResolverScope::Worker(_) => None,
    };
    let gateway = gateway.as_deref();
    let served_here: HashSet<String> = records
        .iter()
        .filter(|record| is_internal_proxy_name(record) && scope.owns(record, gateway))
        .map(|record| record.fqdn.clone())
        .collect();
    let is_silent = |node_id: i32| silent.binary_search(&node_id).is_ok();
    // Names some worker that is not silent can answer.
    let answered: HashSet<String> = records
        .iter()
        .filter(|record| {
            is_internal_proxy_name(record) && record.node_id.is_some_and(|id| !is_silent(id))
        })
        .map(|record| record.fqdn.clone())
        .collect();
    records
        .into_iter()
        .filter(|record| {
            if !is_internal_proxy_name(record) {
                return true;
            }
            if served_here.contains(&record.fqdn) {
                return scope.owns(record, gateway);
            }
            // Not served here: the workers' addresses, but a silent
            // worker's only while no other worker has the name. A
            // control-plane record (`node_id` `NULL`) is left out too: with
            // a serving gateway every one is served here, so this one points
            // at a gateway whose proxy stopped, and a worker cannot route to
            // it.
            record
                .node_id
                .is_some_and(|id| !is_silent(id) || !answered.contains(&record.fqdn))
        })
        .collect()
}

impl DeploymentDnsPublisher {
    pub fn new(db: Arc<DatabaseConnection>, registry: Arc<DnsRegistry>) -> Self {
        Self {
            db,
            registry,
            control_plane_gateway: None,
            watching_since: temps_core::node_liveness::process_watching_since(),
            publish_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Point names at the control plane when no worker can serve them
    /// (ADR-104 D3). `slot` holds the gateway while the control plane's
    /// resolver serves on it, which is when its internal proxy runs there too.
    pub fn with_control_plane_gateway(mut self, slot: temps_node_dns::OverlayDnsSlot) -> Self {
        self.control_plane_gateway = Some(slot);
        self
    }

    fn current_control_plane_gateway(&self) -> Option<std::net::IpAddr> {
        let slot = self.control_plane_gateway.as_ref()?;
        match slot.read() {
            Ok(gateway) => *gateway,
            Err(_) => {
                warn!(
                    "the control plane's DNS gateway slot is poisoned; not publishing names at it"
                );
                None
            }
        }
    }

    /// Remove every environment record that points at the control plane
    /// (`node_id IS NULL`), once its gateway no longer serves them: cluster
    /// DNS was turned off, or its resolver stopped. Workers' records are left
    /// as they are.
    async fn withdraw_control_plane_names(&self) -> Result<usize, DnsRegistryError> {
        let owners: Vec<(String, i64)> = temps_entities::service_endpoints::Entity::find()
            .select_only()
            .column(temps_entities::service_endpoints::Column::OwnerKind)
            .column(temps_entities::service_endpoints::Column::OwnerId)
            .filter(temps_entities::service_endpoints::Column::OwnerKind.is_in([
                OwnerKind::Environment.as_str(),
                OwnerKind::EnvironmentSubdomain.as_str(),
            ]))
            .filter(temps_entities::service_endpoints::Column::NodeId.is_null())
            .distinct()
            .into_tuple::<(String, i64)>()
            .all(self.db.as_ref())
            .await?;
        for (kind, owner_id) in &owners {
            let kind = if kind == OwnerKind::EnvironmentSubdomain.as_str() {
                OwnerKind::EnvironmentSubdomain
            } else {
                OwnerKind::Environment
            };
            self.registry
                .replace_endpoints_for_owner(kind, *owner_id, &[])
                .await?;
        }
        if !owners.is_empty() {
            info!(
                environments = owners.len(),
                "withdrew internal names that pointed at the control plane's gateway"
            );
        }
        Ok(owners.len())
    }

    /// Publish the full deployment-FQDN set. Walks every environment
    /// with a current deployment, computes the multi-A record set
    /// (one record per node bridge gateway), and replaces the
    /// environment owner's records atomically.
    ///
    /// The records are owned by the **environment**, not the deployment
    /// (ADR-055 §10): the name outlives every redeploy, so its owner must
    /// too, or the registry could not tell a redeploy from another owner
    /// taking the name.
    ///
    /// Returns the number of environments whose records were
    /// reconciled. Failures for individual environments are logged
    /// and skipped — one bad row (or a name another owner holds) doesn't
    /// poison the rest.
    ///
    /// Every worker's address is published, silent or not: a silent worker's
    /// own resolver still answers with it, and the others leave it out of
    /// their fallback ([`scope_internal_names`]). Which workers are silent is
    /// announced by [`Self::run_silence_watch`].
    pub async fn reconcile_all(&self) -> Result<usize, DnsRegistryError> {
        let _publishing = self.publish_lock.lock().await;
        self.publish_names().await
    }

    /// Tell resolvers whenever a worker goes silent or comes back, for the
    /// life of the process. Which workers are silent is not stored in the
    /// zone, so the generation is advanced for every resolver to fetch the
    /// zone again and scope it with the new set. The first set read after a
    /// start is announced too: a resolver may still hold a view scoped by the
    /// previous process.
    pub async fn run_silence_watch(self: std::sync::Arc<Self>) {
        let mut interval = tokio::time::interval(SILENCE_POLL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let failures = temps_core::log_transitions::FailureLatch::default();
        let mut announced: Option<Vec<i32>> = None;
        loop {
            interval.tick().await;
            match self.announce_silence(&mut announced).await {
                Ok(()) => {
                    if let Some(failures) = failures.record_success() {
                        info!(
                            failures,
                            "telling DNS resolvers which workers are silent works again"
                        );
                    }
                }
                Err(error) => {
                    let log = failures.record_failure();
                    if log.should_log() {
                        warn!(
                            %error,
                            consecutive = log.consecutive(),
                            "could not tell DNS resolvers which workers are silent; internal names keep the fallback they had, retrying"
                        );
                    }
                }
            }
        }
    }

    /// Advance the generation when the silent workers differ from
    /// `announced`, the set resolvers were last told about (`None` before the
    /// first announcement), and record the new set. On an error nothing is
    /// recorded, so the next call tries again.
    async fn announce_silence(
        &self,
        announced: &mut Option<Vec<i32>>,
    ) -> Result<(), DnsRegistryError> {
        let silent = self.registry.silent_worker_ids(self.watching_since).await?;
        if announced.as_ref() == Some(&silent) {
            return Ok(());
        }
        self.registry.bump_generation().await?;
        info!(silent = ?silent, "workers that stopped sending heartbeats changed; resolvers refresh their internal names");
        *announced = Some(silent);
        Ok(())
    }

    /// [`Self::reconcile_all`]'s publish, run under its lock.
    async fn publish_names(&self) -> Result<usize, DnsRegistryError> {
        let bridge_ips = name_targets(
            self.collect_bridge_gateway_ips().await?,
            self.current_control_plane_gateway(),
        );
        if bridge_ips.is_empty() {
            // No node has a usable compute_cidr yet and the control plane
            // does not serve the names either. Nothing to advertise; don't
            // error, it is a fresh cluster or cluster DNS is off. Names that
            // pointed at the control plane go: nothing answers them there.
            if self.control_plane_gateway.is_some() {
                self.withdraw_control_plane_names().await?;
            }
            debug!("no node bridge gateway IPs known; skipping deployment DNS publish");
            return Ok(0);
        }

        // One query: live environments with a current deployment, and
        // their project.
        let active_envs = environments::Entity::find()
            .find_also_related(projects::Entity)
            .filter(environments::Column::CurrentDeploymentId.is_not_null())
            .filter(environments::Column::DeletedAt.is_null())
            .all(self.db.as_ref())
            .await?;

        // One query: which of those current deployments still exist.
        // current_deployment_id can briefly point at a deleted row;
        // advertising a name that has no proxy backing is worse than
        // briefly NXDOMAIN'ing.
        let current_ids: Vec<i32> = active_envs
            .iter()
            .filter_map(|(env, _)| env.current_deployment_id)
            .collect();
        let present: HashSet<i32> = if current_ids.is_empty() {
            HashSet::new()
        } else {
            deployments::Entity::find()
                .select_only()
                .column(deployments::Column::Id)
                .filter(deployments::Column::Id.is_in(current_ids))
                .into_tuple::<i32>()
                .all(self.db.as_ref())
                .await?
                .into_iter()
                .collect()
        };

        let mut reconciled = 0;

        for (env, project) in active_envs {
            let Some(deployment_id) = env.current_deployment_id else {
                continue;
            };

            // Skip sleeping environments — their deployment exists
            // on paper but has no live containers, so resolving the
            // hostname would point at a proxy that returns 503 for
            // every request. Better to NXDOMAIN until the env is
            // awake.
            if env.sleeping {
                continue;
            }

            let env_slug = env.slug.trim().to_string();
            if env_slug.is_empty() {
                continue;
            }

            let Some(project) = project else {
                warn!(
                    environment_id = env.id,
                    project_id = env.project_id,
                    "environment references missing project; skipping DNS publish"
                );
                continue;
            };

            let proj_slug = project.slug.trim().to_string();
            if proj_slug.is_empty() {
                continue;
            }

            if !present.contains(&deployment_id) {
                continue;
            }

            // ADR-105 D7: the environment's subdomain under the zone, owned
            // separately so a name another owner holds refuses only the alias.
            self.publish_alias(env.id, &env.subdomain, &bridge_ips)
                .await;

            let fqdn = format!("{}.{}.temps.local", env_slug, proj_slug);
            let drafts = environment_drafts(OwnerKind::Environment, env.id, &fqdn, &bridge_ips);

            match self
                .registry
                .replace_endpoints_for_owner(OwnerKind::Environment, env.id as i64, &drafts)
                .await
            {
                Ok(_generation) => {
                    reconciled += 1;
                    debug!(
                        deployment_id,
                        environment_id = env.id,
                        fqdn = %fqdn,
                        nodes = drafts.len(),
                        "published deployment DNS"
                    );
                }
                // Already recorded and logged by the registry, at `warn`
                // the first time only; repeating it on every route reload
                // would flood the log.
                Err(DnsRegistryError::NameClaimed { .. }) => {
                    debug!(
                        environment_id = env.id,
                        fqdn = %fqdn,
                        "deployment DNS name is held by another owner; publish refused"
                    );
                }
                Err(e) => {
                    warn!(
                        deployment_id,
                        environment_id = env.id,
                        fqdn = %fqdn,
                        error = %e,
                        "failed to publish deployment DNS; will retry on next reconcile"
                    );
                }
            }
        }

        if reconciled > 0 {
            info!(
                environments = reconciled,
                nodes = bridge_ips.len(),
                "reconciled internal deployment DNS"
            );
        }
        Ok(reconciled)
    }

    /// Publish `<subdomain>.temps.local` for one environment (ADR-105 D7), or
    /// withdraw it when the subdomain is not one DNS label. Its own owner, so
    /// a managed service or any other owner holding the name refuses only
    /// the alias: the registry records the conflict, and the environment's
    /// `<env>.<project>.temps.local` name is published as before.
    async fn publish_alias(&self, environment_id: i32, subdomain: &str, targets: &[NameTarget]) {
        let drafts = temps_core::internal_access::environment_alias_name(subdomain)
            .map(|alias| {
                environment_drafts(
                    OwnerKind::EnvironmentSubdomain,
                    environment_id,
                    &alias,
                    targets,
                )
            })
            .unwrap_or_default();
        match self
            .registry
            .replace_endpoints_for_owner(
                OwnerKind::EnvironmentSubdomain,
                environment_id as i64,
                &drafts,
            )
            .await
        {
            Ok(_) => {}
            // Recorded as a conflict and logged once by the registry.
            Err(DnsRegistryError::NameClaimed { .. }) => {
                debug!(
                    environment_id,
                    subdomain, "environment alias is held by another owner; not published"
                );
            }
            Err(error) => {
                warn!(
                    environment_id,
                    subdomain,
                    %error,
                    "failed to publish the environment's subdomain alias; will retry on next reconcile"
                );
            }
        }
    }

    /// Drop all DNS records of an environment's stable name and its subdomain
    /// alias, and release both names. Called when the environment is torn
    /// down, so its hostnames stop resolving and another owner may claim them.
    pub async fn delete_for_environment(
        &self,
        environment_id: i32,
    ) -> Result<(), DnsRegistryError> {
        let _publishing = self.publish_lock.lock().await;
        for kind in [OwnerKind::Environment, OwnerKind::EnvironmentSubdomain] {
            self.registry
                .delete_by_owner(kind, environment_id as i64)
                .await?;
        }
        Ok(())
    }

    /// Read every answering node's bridge-gateway IP — the `.1` of its
    /// `compute_cidr`. Returns `(node_id, ip_string)` pairs.
    /// Nodes without a `compute_cidr` (not yet provisioned) are
    /// skipped silently; they'll appear once their agent registers.
    async fn collect_bridge_gateway_ips(&self) -> Result<Vec<(i32, String)>, DnsRegistryError> {
        Ok(worker_bridge_gateways(self.db.as_ref()).await?)
    }
}

/// Every worker's bridge gateway, from its `compute_cidr`: where the names
/// point while any is known. Empty on a single-server install, which is when
/// the control plane serves its own containers' names (ADR-104 D1, D3). A
/// worker that stopped sending heartbeats keeps its record: who is answered
/// with it is decided per resolver ([`scope_internal_names`]).
pub async fn worker_bridge_gateways<C: sea_orm::ConnectionTrait>(
    db: &C,
) -> Result<Vec<(i32, String)>, sea_orm::DbErr> {
    let nodes = nodes::Entity::find().all(db).await?;
    let mut bridges = Vec::with_capacity(nodes.len());
    for node in nodes {
        let Some(cidr) = node.compute_cidr.as_deref() else {
            continue;
        };
        match bridge_gateway_from_cidr(cidr) {
            Some(ip) => bridges.push((node.id, ip)),
            None => {
                warn!(
                    node_id = node.id,
                    cidr = %cidr,
                    "could not derive bridge gateway from compute_cidr"
                );
            }
        }
    }
    Ok(bridges)
}

/// The multi-A record set for one environment's stable name: one record
/// per node bridge gateway, owned by the environment.
fn environment_drafts(
    owner_kind: OwnerKind,
    environment_id: i32,
    fqdn: &str,
    targets: &[NameTarget],
) -> Vec<EndpointDraft> {
    targets
        .iter()
        .map(|target| EndpointDraft {
            fqdn: fqdn.to_string(),
            record_type: RecordType::A,
            target_ip: Some(target.ip.clone()),
            target_port: Some(INTERNAL_PROXY_PORT),
            ttl: DEPLOYMENT_TTL_SECS,
            owner_kind,
            owner_id: environment_id as i64,
            node_id: target.node_id,
        })
        .collect()
}

/// Parse a CIDR string like `172.20.1.0/24` and return the first
/// usable host as a string (`172.20.1.1`). Returns `None` for
/// malformed input or for CIDRs too small to host a gateway.
///
/// We don't validate the prefix length — `bridge_gateway` for any
/// `/24` or larger network is the network address + 1, which matches
/// what `temps-network` actually allocates on the bridge.
fn bridge_gateway_from_cidr(cidr: &str) -> Option<String> {
    let (addr, _prefix) = cidr.split_once('/')?;
    let mut octets: Vec<u8> = addr
        .split('.')
        .map(|s| s.parse::<u8>().ok())
        .collect::<Option<Vec<_>>>()?;
    if octets.len() != 4 {
        return None;
    }
    // Network address has 0 in the host bits; add 1 to get the
    // first usable IP. For all CIDRs the bridge actually uses
    // (/24 or /20), this is the gateway address.
    *octets.last_mut()? = octets.last()?.wrapping_add(1);
    Some(format!(
        "{}.{}.{}.{}",
        octets[0], octets[1], octets[2], octets[3]
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_from_24() {
        assert_eq!(
            bridge_gateway_from_cidr("172.20.1.0/24"),
            Some("172.20.1.1".to_string())
        );
        assert_eq!(
            bridge_gateway_from_cidr("172.20.0.0/24"),
            Some("172.20.0.1".to_string())
        );
    }

    #[test]
    fn gateway_from_invalid_input() {
        assert_eq!(bridge_gateway_from_cidr("not-a-cidr"), None);
        assert_eq!(bridge_gateway_from_cidr("172.20.1.0"), None);
        assert_eq!(bridge_gateway_from_cidr("garbage/24"), None);
        assert_eq!(bridge_gateway_from_cidr("999.0.0.0/24"), None);
    }

    fn gateway() -> Option<std::net::IpAddr> {
        Some("172.20.0.1".parse().unwrap())
    }

    #[test]
    fn every_node_and_the_serving_control_plane_get_a_record() {
        // With workers, the control plane's gateway is published too while
        // its proxy serves (ADR-104 D6); each resolver then keeps its own.
        let targets = name_targets(
            vec![(3, "10.205.0.1".into()), (4, "10.206.0.1".into())],
            gateway(),
        );
        assert_eq!(
            targets,
            vec![
                NameTarget {
                    node_id: Some(3),
                    ip: "10.205.0.1".into()
                },
                NameTarget {
                    node_id: Some(4),
                    ip: "10.206.0.1".into()
                },
                NameTarget {
                    node_id: None,
                    ip: "172.20.0.1".into()
                },
            ]
        );
        // Its proxy not serving: the workers only, as before.
        assert_eq!(
            name_targets(vec![(3, "10.205.0.1".into())], None),
            vec![NameTarget {
                node_id: Some(3),
                ip: "10.205.0.1".into()
            }]
        );
    }

    fn record(
        id: i64,
        fqdn: &str,
        owner_kind: &str,
        ip: &str,
        node_id: Option<i32>,
    ) -> service_endpoints::Model {
        service_endpoints::Model {
            id,
            fqdn: fqdn.into(),
            record_type: "A".into(),
            target_ip: Some(ip.into()),
            target_port: Some(80),
            ttl: 10,
            owner_kind: owner_kind.into(),
            owner_id: 7,
            node_id,
            generation: 1,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    const NAME: &str = "production.shop.temps.local";

    /// The control plane's gateway in [`zone`].
    fn cp() -> Option<std::net::IpAddr> {
        Some("172.20.0.1".parse().unwrap())
    }

    /// One environment's name on a cluster of two workers and a control
    /// plane that runs replicas, plus a database member on worker 4.
    fn zone() -> Vec<service_endpoints::Model> {
        vec![
            record(1, NAME, "environment", "10.205.0.1", Some(3)),
            record(2, NAME, "environment", "10.206.0.1", Some(4)),
            record(3, NAME, "environment", "172.20.0.1", None),
            record(
                4,
                "shop.temps.local",
                "environment_subdomain",
                "10.205.0.1",
                Some(3),
            ),
            record(
                5,
                "shop.temps.local",
                "environment_subdomain",
                "10.206.0.1",
                Some(4),
            ),
            record(
                6,
                "shop.temps.local",
                "environment_subdomain",
                "172.20.0.1",
                None,
            ),
            record(
                7,
                "db-0.db.temps.local",
                "service_member",
                "10.206.0.5",
                Some(4),
            ),
        ]
    }

    fn answers(records: &[service_endpoints::Model], fqdn: &str) -> Vec<String> {
        records
            .iter()
            .filter(|record| record.fqdn == fqdn)
            .filter_map(|record| record.target_ip.clone())
            .collect()
    }

    /// F-app-3: every node's containers get their own node's proxy, the one
    /// that can identify them, whatever their resolver library would pick.
    #[test]
    fn each_resolver_answers_an_environment_name_with_its_own_proxy() {
        let worker_3 = scope_internal_names(zone(), ResolverScope::Worker(3), &[]);
        assert_eq!(answers(&worker_3, NAME), ["10.205.0.1"]);
        assert_eq!(answers(&worker_3, "shop.temps.local"), ["10.205.0.1"]);

        let worker_4 = scope_internal_names(zone(), ResolverScope::Worker(4), &[]);
        assert_eq!(answers(&worker_4, NAME), ["10.206.0.1"]);

        let control_plane =
            scope_internal_names(zone(), ResolverScope::ControlPlane { gateway: cp() }, &[]);
        assert_eq!(answers(&control_plane, NAME), ["172.20.0.1"]);
        assert_eq!(answers(&control_plane, "shop.temps.local"), ["172.20.0.1"]);
    }

    /// A member lives on one node and is reached across the overlay: never
    /// narrowed to the asking node.
    #[test]
    fn records_that_are_not_proxy_addresses_are_kept_everywhere() {
        for scope in [
            ResolverScope::Worker(3),
            ResolverScope::Worker(4),
            ResolverScope::ControlPlane { gateway: cp() },
        ] {
            let view = scope_internal_names(zone(), scope, &[]);
            assert_eq!(
                answers(&view, "db-0.db.temps.local"),
                ["10.206.0.5"],
                "{scope:?}"
            );
        }
    }

    /// A node without its own entry (no bridge yet) still resolves the name,
    /// to the other workers, never to the control plane's app-network
    /// gateway, which it cannot route to.
    #[test]
    fn a_node_without_its_own_entry_gets_the_other_workers() {
        let view = scope_internal_names(zone(), ResolverScope::Worker(9), &[]);
        assert_eq!(answers(&view, NAME), ["10.205.0.1", "10.206.0.1"]);
    }

    /// The control plane's proxy not serving (no record of its own): its
    /// containers get the workers' addresses, as before ADR-104 D6.
    #[test]
    fn a_control_plane_without_its_own_entry_gets_the_workers() {
        let zone: Vec<_> = zone()
            .into_iter()
            .filter(|record| record.node_id.is_some())
            .collect();
        let view = scope_internal_names(zone, ResolverScope::ControlPlane { gateway: cp() }, &[]);
        assert_eq!(answers(&view, NAME), ["10.205.0.1", "10.206.0.1"]);
    }

    /// A worker bridge at the control plane's gateway address: one target,
    /// the worker's, so the registry does not overwrite its `node_id` with
    /// `NULL`; both resolvers then answer with that address alone.
    #[test]
    fn a_gateway_shared_with_a_worker_keeps_the_worker_record_for_both() {
        let targets = name_targets(
            vec![(3, "172.20.0.1".into()), (4, "10.206.0.1".into())],
            cp(),
        );
        assert_eq!(
            targets,
            vec![
                NameTarget {
                    node_id: Some(3),
                    ip: "172.20.0.1".into()
                },
                NameTarget {
                    node_id: Some(4),
                    ip: "10.206.0.1".into()
                },
            ]
        );
        let zone = vec![
            record(1, NAME, "environment", "172.20.0.1", Some(3)),
            record(2, NAME, "environment", "10.206.0.1", Some(4)),
        ];
        let worker = scope_internal_names(zone.clone(), ResolverScope::Worker(3), &[]);
        assert_eq!(answers(&worker, NAME), ["172.20.0.1"]);
        let control_plane =
            scope_internal_names(zone, ResolverScope::ControlPlane { gateway: cp() }, &[]);
        assert_eq!(answers(&control_plane, NAME), ["172.20.0.1"]);
    }

    /// A single-server install: one record, the control plane's, served as
    /// it is.
    #[test]
    fn a_single_server_zone_is_unchanged() {
        let zone = vec![record(1, NAME, "environment", "172.20.0.1", None)];
        assert_eq!(
            scope_internal_names(
                zone.clone(),
                ResolverScope::ControlPlane { gateway: cp() },
                &[]
            ),
            zone
        );
    }

    #[test]
    fn a_single_server_install_points_names_at_its_gateway() {
        assert_eq!(
            name_targets(Vec::new(), gateway()),
            vec![NameTarget {
                node_id: None,
                ip: "172.20.0.1".into()
            }]
        );
    }

    #[test]
    fn nothing_is_published_when_nothing_serves_the_names() {
        // Cluster DNS off, or the control plane's resolver down.
        assert!(name_targets(Vec::new(), None).is_empty());
        // The names are A records; an IPv6 gateway cannot carry them.
        assert!(name_targets(Vec::new(), Some("fd00::1".parse().unwrap())).is_empty());
    }

    #[test]
    fn a_control_plane_record_has_no_node() {
        let drafts = environment_drafts(
            OwnerKind::Environment,
            12,
            "production.api.temps.local",
            &name_targets(Vec::new(), gateway()),
        );
        assert_eq!(drafts.len(), 1);
        let draft = &drafts[0];
        assert_eq!(draft.fqdn, "production.api.temps.local");
        assert_eq!(draft.target_ip.as_deref(), Some("172.20.0.1"));
        assert_eq!(draft.target_port, Some(INTERNAL_PROXY_PORT));
        assert_eq!(draft.owner_id, 12);
        assert_eq!(draft.node_id, None);
    }

    #[test]
    fn the_gateway_slot_is_read_at_publish_time() {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let slot: temps_node_dns::OverlayDnsSlot = Arc::new(std::sync::RwLock::new(None));
        let publisher = DeploymentDnsPublisher::new(db.clone(), Arc::new(DnsRegistry::new(db)))
            .with_control_plane_gateway(slot.clone());
        assert_eq!(publisher.current_control_plane_gateway(), None);
        *slot.write().unwrap() = gateway();
        assert_eq!(publisher.current_control_plane_gateway(), gateway());
    }

    /// ADR-105 D7, end to end through the publisher: an environment gets its
    /// subdomain alias next to its two-label name; a managed service holding
    /// the alias's name takes only the alias away; tearing the environment
    /// down releases both.
    /// Greptile/F-app-3 follow-up, through the registry: a worker whose
    /// bridge is the control plane's gateway address keeps its `node_id` in
    /// the stored record, so the worker's own view still answers the name,
    /// and the control plane's view answers the same address.
    #[tokio::test]
    async fn a_worker_bridge_at_the_control_plane_gateway_keeps_its_record_in_the_registry() {
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{preset::Preset, upstream_config::UpstreamList};
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Docker/DB not available, skipping test");
                return;
            }
        };
        let db = test_db.connection_arc();
        let now = chrono::Utc::now();
        let project = projects::ActiveModel {
            name: Set("Shop".into()),
            slug: Set("shop".into()),
            repo_owner: Set("owner".into()),
            repo_name: Set("repo".into()),
            main_branch: Set("main".into()),
            preset: Set(Preset::NextJs),
            directory: Set("/".into()),
            created_at: Set(now),
            updated_at: Set(now),
            is_deleted: Set(false),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let env = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".into()),
            slug: Set("production".into()),
            host: Set("shop-production.example.test".into()),
            subdomain: Set("shop-production".into()),
            upstreams: Set(UpstreamList::default()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(env.id),
            slug: Set("shop-production-1".into()),
            state: Set("completed".into()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let mut current: environments::ActiveModel = env.clone().into();
        current.current_deployment_id = Set(Some(deployment.id));
        current.update(db.as_ref()).await.unwrap();

        let mut workers = Vec::new();
        for (name, cidr) in [("worker-a", "172.20.0.0/24"), ("worker-b", "10.206.0.0/24")] {
            let node = nodes::ActiveModel {
                name: Set(name.to_string()),
                token_hash: Set("unused".to_string()),
                token_encrypted: Set(None),
                address: Set("https://127.0.0.1:1".to_string()),
                private_address: Set("127.0.0.1".to_string()),
                role: Set("worker".to_string()),
                status: Set("online".to_string()),
                labels: Set(serde_json::json!({})),
                capacity: Set(serde_json::json!({})),
                dns_resolver_consecutive_failures: Set(0),
                build_limits: Set(None),
                public_ingress_enabled: Set(false),
                public_ingress_unsupported_reasons: Set(serde_json::json!([])),
                compute_cidr: Set(Some(cidr.to_string())),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .unwrap();
            workers.push(node.id);
        }

        let registry = Arc::new(DnsRegistry::new(db.clone()));
        // The control plane's gateway is worker-a's bridge address.
        let slot: temps_node_dns::OverlayDnsSlot = Arc::new(std::sync::RwLock::new(gateway()));
        let publisher = DeploymentDnsPublisher::new(db.clone(), registry.clone())
            .with_control_plane_gateway(slot);
        assert_eq!(publisher.reconcile_all().await.unwrap(), 1);

        let zone = registry.get_full_zone().await.unwrap().records;
        let mut stored: Vec<(Option<i32>, Option<String>)> = zone
            .iter()
            .filter(|record| record.fqdn == "production.shop.temps.local")
            .map(|record| (record.node_id, record.target_ip.clone()))
            .collect();
        stored.sort();
        let mut expected = vec![
            (Some(workers[0]), Some("172.20.0.1".to_string())),
            (Some(workers[1]), Some("10.206.0.1".to_string())),
        ];
        expected.sort();
        assert_eq!(stored, expected, "no record lost its worker to NULL");

        let worker_a = scope_internal_names(zone.clone(), ResolverScope::Worker(workers[0]), &[]);
        assert_eq!(
            answers(&worker_a, "production.shop.temps.local"),
            ["172.20.0.1"]
        );
        let worker_b = scope_internal_names(zone.clone(), ResolverScope::Worker(workers[1]), &[]);
        assert_eq!(
            answers(&worker_b, "production.shop.temps.local"),
            ["10.206.0.1"]
        );
        let control_plane =
            scope_internal_names(zone, ResolverScope::ControlPlane { gateway: cp() }, &[]);
        assert_eq!(
            answers(&control_plane, "production.shop.temps.local"),
            ["172.20.0.1"]
        );
    }

    fn worker(
        id: i32,
        cidr: &str,
        heartbeat: Option<chrono::DateTime<chrono::Utc>>,
    ) -> nodes::Model {
        let now = chrono::Utc::now();
        let mut node: nodes::Model = serde_json::from_value(serde_json::json!({
            "id": id,
            "name": format!("worker-{id}"),
            "token_hash": "unused",
            "address": "https://127.0.0.1:1",
            "private_address": "127.0.0.1",
            "role": "worker",
            "status": "active",
            "labels": {},
            "capacity": {},
            "dns_resolver_consecutive_failures": 0,
            "public_ingress_enabled": false,
            "public_ingress_unsupported_reasons": [],
            "created_at": now,
            "updated_at": now,
        }))
        .expect("node fixture matches the entity");
        node.compute_cidr = Some(cidr.to_string());
        node.last_heartbeat = heartbeat;
        node
    }

    /// F-dns-3: a worker that stopped sending heartbeats is not handed to a
    /// resolver without an entry of its own while another worker has the
    /// name, and keeps its own entry in its own view: its containers still
    /// reach the only proxy that can identify them.
    #[test]
    fn a_silent_worker_is_left_out_of_the_fallback_but_keeps_its_own_name() {
        let fallback = scope_internal_names(zone(), ResolverScope::Worker(9), &[4]);
        assert_eq!(answers(&fallback, NAME), ["10.205.0.1"]);
        assert_eq!(answers(&fallback, "shop.temps.local"), ["10.205.0.1"]);
        let control_plane =
            scope_internal_names(zone(), ResolverScope::ControlPlane { gateway: None }, &[4]);
        assert_eq!(answers(&control_plane, NAME), ["10.205.0.1"]);

        let own = scope_internal_names(zone(), ResolverScope::Worker(4), &[4]);
        assert_eq!(answers(&own, NAME), ["10.206.0.1"]);
        assert_eq!(answers(&own, "shop.temps.local"), ["10.206.0.1"]);

        // A member on the silent worker is not a proxy address: kept.
        assert_eq!(answers(&fallback, "db-0.db.temps.local"), ["10.206.0.5"]);
    }

    /// When every worker with the name is silent there is nothing better to
    /// answer with, and no answer would be cached as NXDOMAIN.
    #[test]
    fn every_worker_stays_in_the_fallback_when_all_are_silent() {
        let view = scope_internal_names(zone(), ResolverScope::Worker(9), &[3, 4]);
        assert_eq!(answers(&view, NAME), ["10.205.0.1", "10.206.0.1"]);
    }

    /// An app's internal name stops being handed out for a worker that went
    /// silent, except to that worker's own containers, and is again once the
    /// worker is back.
    #[tokio::test]
    async fn a_silent_workers_name_leaves_the_fallback_and_comes_back() {
        use sea_orm::{ActiveModelTrait, ColumnTrait, QueryFilter, Set};
        use temps_entities::{preset::Preset, upstream_config::UpstreamList};
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker/DB not available, skipping test: {error}");
                return;
            }
            Err(error) => panic!("could not create the test database: {error}"),
        };
        let db = test_db.connection_arc();
        let now = chrono::Utc::now();
        let project = projects::ActiveModel {
            name: Set("Shop".into()),
            slug: Set("shop".into()),
            repo_owner: Set("owner".into()),
            repo_name: Set("repo".into()),
            main_branch: Set("main".into()),
            preset: Set(Preset::NextJs),
            directory: Set("/".into()),
            created_at: Set(now),
            updated_at: Set(now),
            is_deleted: Set(false),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let env = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".into()),
            slug: Set("production".into()),
            host: Set("shop-production.example.test".into()),
            subdomain: Set("shop-production".into()),
            upstreams: Set(UpstreamList::default()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(env.id),
            slug: Set("shop-production-1".into()),
            state: Set("completed".into()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let mut current: environments::ActiveModel = env.clone().into();
        current.current_deployment_id = Set(Some(deployment.id));
        current.update(db.as_ref()).await.unwrap();

        let stale = now - chrono::Duration::minutes(10);
        let mut workers = Vec::new();
        for (id, cidr, heartbeat) in [(11, "172.20.0.0/24", now), (12, "10.206.0.0/24", stale)] {
            let node = nodes::ActiveModel::from(worker(id, cidr, Some(heartbeat)));
            workers.push(node.insert(db.as_ref()).await.unwrap().id);
        }

        let registry = Arc::new(DnsRegistry::new(db.clone()));
        let mut publisher = DeploymentDnsPublisher::new(db.clone(), registry.clone());
        // Watching for longer than the stale threshold.
        let watching_since = now - chrono::Duration::hours(1);
        publisher.watching_since = watching_since;
        // What the resolver of `scope` answers the name with, as it would
        // scope the zone right now.
        let resolved = |scope: ResolverScope| {
            let registry = registry.clone();
            async move {
                let zone = registry.get_full_zone().await.unwrap().records;
                let silent = registry.silent_worker_ids(watching_since).await.unwrap();
                let mut ips = answers(
                    &scope_internal_names(zone, scope, &silent),
                    "production.shop.temps.local",
                );
                ips.sort();
                ips
            }
        };
        let generation = || {
            let registry = registry.clone();
            async move { registry.get_full_zone().await.unwrap().generation }
        };
        // The control plane's resolver while it serves no names answers
        // with the workers' addresses.
        let control_plane = ResolverScope::ControlPlane { gateway: None };

        publisher.reconcile_all().await.unwrap();
        // The first set read after a start is announced: a resolver may hold
        // a view the previous process scoped.
        let mut announced = None;
        let published_generation = generation().await;
        publisher.announce_silence(&mut announced).await.unwrap();
        assert_eq!(announced, Some(vec![workers[1]]));
        assert!(generation().await > published_generation);
        assert_eq!(
            registry.silent_worker_ids(watching_since).await.unwrap(),
            [workers[1]]
        );
        assert_eq!(
            resolved(control_plane).await,
            ["172.20.0.1"],
            "the silent worker is left out of the fallback"
        );
        assert_eq!(
            resolved(ResolverScope::Worker(workers[1])).await,
            ["10.206.0.1"],
            "the silent worker's own containers keep their own proxy"
        );
        let silent_generation = generation().await;

        // The worker is back.
        nodes::Entity::update_many()
            .col_expr(
                nodes::Column::LastHeartbeat,
                sea_orm::sea_query::Expr::value(Some(chrono::Utc::now())),
            )
            .filter(nodes::Column::Id.eq(workers[1]))
            .exec(db.as_ref())
            .await
            .unwrap();
        // A reconcile waits for the one in flight, so runs publish in the
        // order they read the nodes.
        {
            let _in_flight = publisher.publish_lock.lock().await;
            assert!(
                tokio::time::timeout(
                    std::time::Duration::from_millis(200),
                    publisher.reconcile_all()
                )
                .await
                .is_err(),
                "a reconcile ran beside another"
            );
        }
        publisher.reconcile_all().await.unwrap();
        assert_eq!(
            generation().await,
            silent_generation,
            "a reconcile no longer announces silence"
        );
        publisher.announce_silence(&mut announced).await.unwrap();
        assert!(
            generation().await > silent_generation,
            "resolvers are told to fetch the zone again, though no record changed"
        );
        assert_eq!(resolved(control_plane).await, ["10.206.0.1", "172.20.0.1"]);

        // Nothing changed since: nothing for resolvers to fetch.
        let back_generation = generation().await;
        publisher.announce_silence(&mut announced).await.unwrap();
        assert_eq!(generation().await, back_generation);
    }

    /// A failed announcement records nothing, so the watch's next poll
    /// announces again.
    #[tokio::test]
    async fn a_failed_silence_announcement_is_retried() {
        use sea_orm::{DatabaseBackend, DbErr, MockDatabase, Value};
        let silent_row =
            || std::collections::BTreeMap::from([("id".to_string(), Value::Int(Some(4)))]);
        let generation_row = |generation: i64| {
            std::collections::BTreeMap::from([(
                "current".to_string(),
                Value::BigInt(Some(generation)),
            )])
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // First poll: worker 4 is silent, the generation cannot advance.
            .append_query_results([vec![silent_row()]])
            .append_query_errors([DbErr::Custom("connection reset".into())])
            // Second poll: the same set, and the generation advances.
            .append_query_results([vec![silent_row()]])
            .append_query_results([vec![generation_row(42)]])
            .into_connection();
        let db = Arc::new(db);
        let mut publisher =
            DeploymentDnsPublisher::new(db.clone(), Arc::new(DnsRegistry::new(db.clone())));
        publisher.watching_since = chrono::Utc::now() - chrono::Duration::hours(1);

        let mut announced = None;
        assert!(publisher.announce_silence(&mut announced).await.is_err());
        assert_eq!(
            announced, None,
            "nothing announced, so the next poll retries"
        );
        publisher.announce_silence(&mut announced).await.unwrap();
        assert_eq!(announced, Some(vec![4]));
    }

    #[tokio::test]
    async fn an_environment_publishes_its_subdomain_alias_beside_its_name() {
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{preset::Preset, service_endpoints, upstream_config::UpstreamList};
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Docker/DB not available, skipping test");
                return;
            }
        };
        let db = test_db.connection_arc();
        let now = chrono::Utc::now();
        let project = projects::ActiveModel {
            name: Set("Orders".into()),
            slug: Set("orders".into()),
            repo_owner: Set("owner".into()),
            repo_name: Set("repo".into()),
            main_branch: Set("main".into()),
            preset: Set(Preset::NextJs),
            directory: Set("/".into()),
            created_at: Set(now),
            updated_at: Set(now),
            is_deleted: Set(false),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let env = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".into()),
            slug: Set("production".into()),
            host: Set("orders-production.example.test".into()),
            subdomain: Set("orders-production".into()),
            upstreams: Set(UpstreamList::default()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(env.id),
            slug: Set("orders-production-1".into()),
            state: Set("completed".into()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let mut current: environments::ActiveModel = env.clone().into();
        current.current_deployment_id = Set(Some(deployment.id));
        current.update(db.as_ref()).await.unwrap();

        let registry = Arc::new(DnsRegistry::new(db.clone()));
        let slot: temps_node_dns::OverlayDnsSlot = Arc::new(std::sync::RwLock::new(gateway()));
        let publisher = DeploymentDnsPublisher::new(db.clone(), registry.clone())
            .with_control_plane_gateway(slot);
        let owners = |fqdn: &'static str| {
            let db = db.clone();
            async move {
                service_endpoints::Entity::find()
                    .filter(service_endpoints::Column::Fqdn.eq(fqdn))
                    .all(db.as_ref())
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|r| (r.owner_kind, r.owner_id, r.target_ip))
                    .collect::<Vec<_>>()
            }
        };
        let env_id = i64::from(env.id);
        let at_gateway = Some("172.20.0.1".to_string());

        assert_eq!(publisher.reconcile_all().await.unwrap(), 1);
        assert_eq!(
            owners("production.orders.temps.local").await,
            [("environment".to_string(), env_id, at_gateway.clone())]
        );
        assert_eq!(
            owners("orders-production.temps.local").await,
            [(
                "environment_subdomain".to_string(),
                env_id,
                at_gateway.clone()
            )]
        );

        // A managed service named `orders-production` takes the alias's name.
        let service = EndpointDraft {
            fqdn: "orders-production.temps.local".into(),
            record_type: RecordType::A,
            target_ip: Some("10.0.0.9".into()),
            target_port: Some(5432),
            ttl: 10,
            owner_kind: OwnerKind::ServiceRole,
            owner_id: 3,
            node_id: None,
        };
        registry
            .replace_endpoints_for_owner(OwnerKind::ServiceRole, 3, &[service])
            .await
            .unwrap();
        assert_eq!(
            publisher.reconcile_all().await.unwrap(),
            1,
            "the environment's own name still publishes"
        );
        assert_eq!(
            owners("orders-production.temps.local").await,
            [("service_role".to_string(), 3, Some("10.0.0.9".to_string()))]
        );
        assert_eq!(
            owners("production.orders.temps.local").await,
            [("environment".to_string(), env_id, at_gateway)]
        );
        assert!(registry
            .list_name_conflicts()
            .await
            .unwrap()
            .iter()
            .any(|c| c.fqdn == "orders-production.temps.local"
                && c.owner_kind == "environment_subdomain"
                && c.owner_id == env_id));

        publisher.delete_for_environment(env.id).await.unwrap();
        assert!(owners("production.orders.temps.local").await.is_empty());
        assert_eq!(owners("orders-production.temps.local").await.len(), 1);
    }
}
