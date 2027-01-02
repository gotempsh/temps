// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Cluster membership: member queries, primary lookup, and adding, removing and
//! promoting members.

use super::cluster_lifecycle::{MemberRemovalClaim, RemovalOf};
use super::cluster_provisioning::{
    cluster_member_fqdn, control_plane_members_publish_on_host_address, select_member_addressing,
    MemberAddressing,
};
use super::free_names::WorkerClients;
use super::lost_members::MemberStanding;
use super::member_container::RemovedContainer;
use super::member_ownership::{planned_monitors, refuse_taken_names, MemberName, PlannedContainer};
use crate::externalsvc::postgres_switchover::state_accepts_writes;
use crate::externalsvc::{
    postgres_cluster::PostgresClusterService, ClusterMemberSpec, ServiceConfig, ServiceType,
};
use crate::remote_service_client::{RemotePortMapping, RemoteServiceCreateParams};
use crate::services::*;
use chrono::{SubsecRound, Utc};
use sea_orm::{
    sea_query::Expr, ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect, Set, TransactionTrait,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use temps_entities::{external_services, nodes, orphaned_service_containers, service_members};
use temps_providers_postgres::cluster_membership::MonitorDrop;
use temps_service_protocol::ServiceOperation;
use tracing::{debug, error, info, warn};

/// Validated, fully-resolved input for the background member-creation
/// task. Built once by `plan_add_cluster_member` and handed off to the
/// spawned task; nothing inside it requires a DB lookup, so the task
/// never has to revalidate.
#[derive(Clone)]
struct AddMemberPlan {
    service_id: i32,
    spec: ClusterMemberSpec,
    container_name: String,
    member_fqdn: String,
    member_port: u16,
    member_params: crate::externalsvc::postgres_cluster::ClusterMemberCreateParams,
    /// Where a control-plane member publishes its port for worker members,
    /// in addition to loopback. `None` while the cluster is single-host.
    control_plane_address: Option<std::net::IpAddr>,
    /// The other members reach this one by its overlay name only, so it
    /// needs an overlay address and its DNS record.
    use_overlay_names: bool,
}

/// Whether a member added to a cluster reaches the others by overlay names,
/// or why it cannot be added.
///
/// What the cluster already uses decides, never the current host layout
/// (removing a cluster's only worker member does not change how the rest
/// registered). `registered_hosts` is the `nodehost` the monitor holds for
/// each data member, `None` when the monitor did not answer:
/// - members registered under overlay names: the new member must use them
///   too, so every host involved must support them (`addressing`);
///   otherwise the add is refused with the reason, since a member on host
///   addresses cannot resolve the names the others advertise;
/// - members registered under container names or host addresses: host
///   addressing, with its reachability checks;
/// - nothing registered, or the monitor did not answer: overlay names when
///   the existing members already span hosts with the monitor on the
///   overlay and every host can, host addressing otherwise.
///
/// `addressing` is what the hosts allow for a new cluster (one host needs
/// nothing); `readiness` whether every host can serve overlay names however
/// many there are, which a cluster already on overlay names always needs.
fn add_uses_overlay_names(
    addressing: &MemberAddressing,
    readiness: &MemberAddressing,
    existing_members: &[service_members::Model],
    registered_hosts: Option<&[String]>,
) -> Result<bool, String> {
    let overlay_ready = *addressing == MemberAddressing::OverlayNames;
    match registered_hosts {
        Some(hosts) if !hosts.is_empty() => {
            if !hosts.iter().any(|host| host.ends_with(".temps.local")) {
                return Ok(false);
            }
            match readiness {
                MemberAddressing::OverlayNames => Ok(true),
                MemberAddressing::HostAddresses { reason } => Err(format!(
                    "the cluster's members reach each other by their overlay names, and a \
                     member added now could not: {reason}"
                )),
                MemberAddressing::SingleHost => Err(
                    "the cluster's members reach each other by their overlay names, and \
                     whether this host can serve them is unknown"
                        .to_string(),
                ),
            }
        }
        _ => {
            let monitor_on_overlay = existing_members
                .iter()
                .any(|m| is_role_monitor(&m.role) && m.compute_ip.is_some());
            let hosts: std::collections::BTreeSet<Option<i32>> =
                existing_members.iter().map(|m| m.node_id).collect();
            Ok(overlay_ready && monitor_on_overlay && hosts.len() > 1)
        }
    }
}

impl ExternalServiceManager {
    /// Get all members for a cluster service.
    pub async fn get_service_members(
        &self,
        service_id: i32,
    ) -> Result<Vec<ServiceMemberInfo>, ExternalServiceError> {
        let members = service_members::Entity::find()
            .filter(service_members::Column::ServiceId.eq(service_id))
            .order_by_asc(service_members::Column::Ordinal)
            .all(self.db.as_ref())
            .await?;

        Ok(members
            .into_iter()
            .map(|m| ServiceMemberInfo {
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
                monitor_dropped_at: m.monitor_dropped_at,
                created_at: m.created_at,
                // Pure DB read — monitor enrichment is the caller's
                // responsibility via `get_service_members_with_live_state`.
                // Cheap callers (cluster_health, reconciler) avoid the
                // extra network round-trip.
                live_state: None,
            })
            .collect())
    }

    /// Resolve a persisted cluster member to the control plane endpoint that
    /// was authorized during provisioning.
    ///
    /// Monitor rows are deliberately not accepted here. The monitor is queried
    /// over self-signed (unverified) TLS and can report arbitrary
    /// `nodehost`/`nodeport` values if that channel is forged. Those values are
    /// health data, not authorization to send the cluster password somewhere.
    pub(super) async fn stored_member_endpoint(
        &self,
        service_id: i32,
        member: &ServiceMemberInfo,
    ) -> Result<(String, u16), ExternalServiceError> {
        let raw_port =
            member
                .port
                .ok_or_else(|| ExternalServiceError::ParameterValidationFailed {
                    service_id,
                    reason: format!(
                        "Persisted cluster member '{}' has no authorized TCP port",
                        member.container_name
                    ),
                })?;
        let port = u16::try_from(raw_port)
            .ok()
            .filter(|port| *port != 0)
            .ok_or_else(|| ExternalServiceError::ParameterValidationFailed {
                service_id,
                reason: format!(
                    "Persisted port {} for cluster member '{}' is outside the valid TCP range 1-65535",
                    raw_port, member.container_name
                ),
            })?;

        let host = if let Some(node_id) = member.node_id {
            let node = nodes::Entity::find_by_id(node_id)
                .one(self.db.as_ref())
                .await
                .map_err(|error| ExternalServiceError::DatabaseError {
                    reason: format!(
                        "Failed to resolve node {} for cluster member '{}' in service {}: {}",
                        node_id, member.container_name, service_id, error
                    ),
                })?
                .ok_or_else(|| ExternalServiceError::InternalError {
                    reason: format!(
                        "Cannot resolve cluster member '{}' for service {}: node {} was not found",
                        member.container_name, service_id, node_id
                    ),
                })?;
            node.data_address().to_string()
        } else {
            // Local members publish their container port on the control-plane
            // host; Docker-internal names and addresses are not host-routable.
            LOCAL_CLUSTER_HOST.to_string()
        };

        Ok((host, port))
    }

    /// Find the live primary among a cluster's members by asking the
    /// monitor for the current FSM state.
    ///
    /// Returns `Ok(None)` when:
    ///   - the service isn't a cluster
    ///   - the monitor is unreachable (callers should treat this as
    ///     "primary unknown" rather than "no primary")
    ///   - the monitor knows of no node in a writable-primary state
    ///
    /// Replaces the old `members.iter().find(|m| m.role == "primary")`
    /// pattern, which broke the moment we stopped storing the primary
    /// designation in `service_members.role`.
    pub async fn find_live_primary_member<'a>(
        &self,
        service: &external_services::Model,
        members: &'a [temps_entities::service_members::Model],
    ) -> Result<Option<&'a temps_entities::service_members::Model>, ExternalServiceError> {
        if service.topology != "cluster" {
            return Ok(None);
        }
        let health = self.cluster_health(service).await;
        if health.monitor_error.is_some() {
            return Ok(None);
        }
        let Some(name) = healthy_writable_primary_nodename(&health) else {
            return Ok(None);
        };
        let mut matches = members.iter().filter(|member| {
            is_role_data_member(&member.role)
                && member.status == "running"
                && member.container_name == name
        });
        let member = matches.next();
        if matches.next().is_some() {
            return Ok(None);
        }
        Ok(member)
    }

    /// Live primary check: ask the pg_auto_failover monitor whether the
    /// given member is currently the writable node. Returns `Ok(false)`
    /// when the monitor is unreachable so admin actions don't get
    /// blocked by a flaky control plane — callers that need stronger
    /// guarantees should explicitly probe `cluster_health` first and
    /// surface `monitor_error` to the user.
    ///
    /// Use this for "is this the primary?" gates (e.g. block deletion,
    /// reject self-promotion). Don't use for the UI label — that path
    /// reads `ServiceMemberInfo.live_state` and shows the actual
    /// FSM state including transient ones like `wait_primary`.
    pub async fn member_is_live_primary(
        &self,
        service: &external_services::Model,
        member: &temps_entities::service_members::Model,
    ) -> Result<bool, ExternalServiceError> {
        if service.topology != "cluster" {
            return Ok(false);
        }
        // A member lost with its node is never the live primary, whatever
        // it last reported (F-ha-11): a dead primary's stale row, with no
        // other writer yet because the monitor waits for it, would otherwise
        // keep it protected forever. With the monitor unreachable the
        // persisted role still refuses the node last known to be primary.
        Ok(self.member_standing(service, member).await?.live_primary)
    }

    /// [`Self::member_is_live_primary`] for an already-fetched report,
    /// before a lost member is set aside (see `lost_members::standing_of`).
    pub(super) fn member_is_primary_in(
        health: &ClusterHealthReport,
        member: &temps_entities::service_members::Model,
    ) -> bool {
        if health.monitor_error.is_some() {
            // Monitor is unreachable. Fall back to the persisted role label
            // so we still refuse to delete the node that was last known to
            // be primary — otherwise the "monitor down" branch turns
            // `remove_cluster_member` into an unconditional escape hatch
            // and can silently delete the writable node. The operator
            // override path is to first manually flip the role column or
            // run `pg_autoctl perform failover` once the monitor recovers.
            return is_role_primary(&member.role);
        }
        Self::primary_member_from_health(health, &monitor_names(member))
    }

    /// Pure decision backing `member_is_live_primary`'s live-monitor
    /// branch: given an already-fetched health report and the container
    /// name being checked, decide whether that member is the writable
    /// primary right now. No I/O — kept as its own function so
    /// `remove_cluster_member`'s delete-protection gate can be exercised
    /// directly in tests (including `wait_primary`, which only a live
    /// pg_auto_failover monitor would otherwise report) without needing a
    /// real monitor connection.
    ///
    /// Uses pg_auto_failover's own set of states that accept writes
    /// ([`state_accepts_writes`]), not a narrower one: a primary applying new
    /// replication settings (`apply_settings`) or letting a standby join
    /// (`join_primary`) still takes writes, and must not be dropped as a
    /// standby. A narrower match previously let a `wait_primary` node (promotion complete, no
    /// standby attached — genuinely writable, and the normal steady state
    /// a 2-node cluster settles into after failover) pass this check as
    /// "not the primary", which would have let `remove_cluster_member`
    /// delete the cluster's only writable node.
    ///
    /// A former primary the monitor has replaced is not the primary, even
    /// though its row keeps its last `primary` report: once its row is stale
    /// and another node is the sole healthy writer ([`primary_superseded`]),
    /// it can be removed. A node whose row is fresh, or with no other
    /// trustworthy primary, stays protected.
    ///
    /// `names` are every name the monitor may know the member by (see
    /// [`monitor_names`]): a legacy cluster registered `node-{ordinal}`.
    fn primary_member_from_health(health: &ClusterHealthReport, names: &[String]) -> bool {
        names.iter().any(|name| {
            health
                .members
                .iter()
                .find(|h| &h.nodename == name)
                .is_some_and(|h| state_accepts_writes(&h.reported_state))
                && !primary_superseded(health, name)
        })
    }

    /// The monitor name of the member the monitor confirms is now the
    /// primary, when it is not the member known by `names`: the sole
    /// healthy, recently reporting writer. `None` while the monitor cannot
    /// be read or the report is ambiguous, so nothing that depends on it is
    /// granted on the stored role alone (every data member is stored as
    /// `replica`). Whether that name is a member Temps tracks is for the
    /// caller to check against the stored rows.
    pub(super) fn confirmed_replacement<'a>(
        health: &'a ClusterHealthReport,
        names: &[String],
    ) -> Option<&'a str> {
        healthy_writable_primary_nodename(health)
            .filter(|primary| !names.iter().any(|name| name == primary))
    }

    /// Same shape as `get_service_members`, but for cluster topologies
    /// also queries the monitor and fills in `live_state` per member.
    ///
    /// Used by UI-facing endpoints. Falls back to the bare DB result if
    /// the monitor is unreachable so the page still renders — the UI
    /// then displays the stored `role` as a best-effort label.
    ///
    /// Cost: one extra `cluster_health` call (≤5s timeout). Don't use on
    /// the hot path.
    pub async fn get_service_members_with_live_state(
        &self,
        service_id: i32,
    ) -> Result<Vec<ServiceMemberInfo>, ExternalServiceError> {
        let mut members = self.get_service_members(service_id).await?;

        let service = match self.get_service(service_id).await {
            Ok(s) => s,
            Err(_) => return Ok(members),
        };
        self.add_live_state(&service, &mut members).await;
        Ok(members)
    }

    /// [`Self::get_service_members_with_live_state`] of a service whose row
    /// was just read.
    pub(super) async fn members_with_live_state_of(
        &self,
        service: &external_services::Model,
    ) -> Result<Vec<ServiceMemberInfo>, ExternalServiceError> {
        let mut members = self.get_service_members(service.id).await?;
        self.add_live_state(service, &mut members).await;
        Ok(members)
    }

    /// Fill in what the containers and the monitor of cluster `service` say
    /// about `members` now. A service that is not a cluster has neither.
    async fn add_live_state(
        &self,
        service: &external_services::Model,
        members: &mut [ServiceMemberInfo],
    ) {
        if service.topology != "cluster" {
            return;
        }

        // A row says `running` until the health monitor next sees otherwise;
        // a control-plane member's container is cheap to read here, so the
        // list never shows one as running while it is not (a member whose
        // container could not start at boot used to read `running` until
        // someone started it by hand).
        self.overlay_local_member_states(members).await;

        // A member on a node failed over as lost (marked `unreachable` by
        // `mark_services_on_lost_node`) reads `lost` whatever the monitor
        // last heard, or whether it still lists it (F-ui-4).
        // Monitor probe — best-effort. `cluster_health` already swallows
        // monitor errors and returns an empty `members` list. A former
        // primary the monitor replaced shows its demotion, not its last
        // `primary` report, so only one member reads as the primary.
        let health = self.cluster_health(service).await;
        let live: HashMap<String, (String, &ClusterMemberHealth)> =
            if health.monitor_error.is_some() {
                HashMap::new()
            } else {
                health
                    .members
                    .iter()
                    .map(|m| (m.nodename.clone(), (effective_member_state(&health, m), m)))
                    .collect()
            };

        for member in members.iter_mut() {
            if member.is_monitor() {
                continue;
            }
            let row = live
                .get(&member.container_name)
                .or_else(|| live.get(&format!("node-{}", member.ordinal)));
            member.live_state = live_member_state(
                member.status == MEMBER_STATUS_UNREACHABLE,
                row.map(|(state, row)| MonitorView {
                    reported_state: state,
                    health: row.health,
                    seconds_since_report: row.seconds_since_report,
                }),
            );
        }
    }

    /// Get the primary data node's connection address for a cluster service.
    ///
    /// Returns `Some((host, port))` if the service is a cluster with a running primary.
    /// Returns `None` if the service is standalone (not a cluster).
    ///
    /// For local clusters, `host` is the container name (Docker DNS).
    /// For remote clusters, `host` is the member's hostname (private/WireGuard IP).
    pub async fn get_cluster_primary_address(
        &self,
        service_id: i32,
    ) -> Result<Option<(String, u16)>, ExternalServiceError> {
        Ok(self
            .get_cluster_primary_endpoint(service_id)
            .await?
            .map(|(_, host, port)| (host, port)))
    }

    /// [`Self::get_cluster_primary_address`] plus the primary member's
    /// container name, which identifies the server across failovers.
    async fn get_cluster_primary_endpoint(
        &self,
        service_id: i32,
    ) -> Result<Option<(String, String, u16)>, ExternalServiceError> {
        let Some(primary) = self.get_cluster_primary_member(service_id).await? else {
            return Ok(None);
        };
        self.stored_member_endpoint(service_id, &primary)
            .await
            .map(|(host, port)| Some((primary.container_name.clone(), host, port)))
    }

    /// The member of an HA PostgreSQL cluster that pg_auto_failover currently
    /// reports as its healthy, writable primary.
    ///
    /// Returns `Ok(None)` when the service is not a cluster, and an error when
    /// it is one but no single primary can be trusted right now (monitor
    /// unreachable, failover in progress, stale reports).
    ///
    /// The primary is whichever node the monitor calls primary, never what
    /// `service_members.role` says: that column holds `replica` for every
    /// data node, so a lookup by stored role finds no primary at all, and
    /// before the rework it lagged behind every failover.
    pub async fn get_cluster_primary_member(
        &self,
        service_id: i32,
    ) -> Result<Option<ServiceMemberInfo>, ExternalServiceError> {
        let service = self.get_service(service_id).await?;
        if service.topology != "cluster" {
            return Ok(None);
        }

        let members = self.get_service_members(service_id).await?;
        let health = self.cluster_health(&service).await;
        if let Some(primary) = healthy_writable_primary_nodename(&health)
            .and_then(|nodename| trusted_primary_member(&members, nodename))
        {
            return Ok(Some(primary.clone()));
        }

        let reason = match &health.monitor_error {
            Some(monitor_error) => format!(
                "Cluster service {} '{}' has no known primary: its pg_auto_failover monitor could not be read: {}",
                service_id, service.name, monitor_error
            ),
            None => format!(
                "Cluster service {} '{}' has no unique healthy, recently reporting primary data node (monitor reports: {})",
                service_id,
                service.name,
                describe_monitor_states(&health)
            ),
        };
        Err(ExternalServiceError::InternalError { reason })
    }

    /// Connect to an HA PostgreSQL cluster's current primary as its
    /// application user.
    ///
    /// The primary is the one pg_auto_failover elected, resolved back to its
    /// stored member endpoint (see [`Self::get_cluster_primary_address`]), and
    /// is dialled through the private-only TLS ladder: TLS is required, and an
    /// unverified certificate or cleartext is only ever accepted on a private
    /// address. Used by the metrics scraper, whose stored `host`/`port` for a
    /// cluster point at no member.
    ///
    /// Returns the client and the primary member's container name.
    pub async fn connect_cluster_primary_client(
        &self,
        service_id: i32,
    ) -> Result<(tokio_postgres::Client, String), ExternalServiceError> {
        let (member, host, port) = self.get_cluster_primary_endpoint(service_id).await?.ok_or(
            ExternalServiceError::ParameterValidationFailed {
                service_id,
                reason: format!("Service {service_id} is not a cluster; it has no primary member"),
            },
        )?;
        let params = self.get_service_parameters(service_id).await?;
        let param = |key: &str, default: &str| {
            params
                .get(key)
                .and_then(|v| v.as_str())
                .filter(|v| !v.is_empty())
                .unwrap_or(default)
                .to_string()
        };
        let user = param("username", "postgres");
        let password = param("password", "");
        let database = param("database", "postgres");

        let client = temps_providers_postgres::query::connect_with_private_tls_ladder(
            &host, port, &user, &password, &database,
        )
        .await
        .map_err(|error| ExternalServiceError::InternalError {
            reason: format!(
                "Failed to connect to the primary of cluster {} ({}) at {}:{} (database '{}'): {}",
                service_id, member, host, port, database, error
            ),
        })?;
        Ok((client, member))
    }

    /// Begin adding a single new member (currently only `replica`) to a
    /// running Postgres cluster.
    ///
    /// **Returns immediately** after validating the request, resolving the
    /// existing monitor, and inserting a `service_members` row with
    /// `status='creating'` and `provisioning_step='inserting_row'`. The
    /// long-running container provisioning + DNS registration runs in a
    /// background tokio task that updates `provisioning_step` (and
    /// eventually `status='running'` / `status='failed'` +
    /// `provisioning_error`) so the UI can render a live timeline by
    /// polling the member row.
    ///
    /// Refuses `monitor` (singleton — created once at init) and
    /// `primary` (elected by pg_auto_failover, never declared by the user).
    pub async fn add_cluster_member(
        self: &Arc<Self>,
        service_id: i32,
        role: &str,
        node_id: Option<i32>,
    ) -> Result<ServiceMemberInfo, ExternalServiceError> {
        // Race-resilient insert. Two concurrent `add_cluster_member`
        // calls that observe the same `MAX(ordinal)` would each compute
        // the same next ordinal and try to insert the same
        // `(service_id, ordinal)` row. The unique constraint added in
        // m20260428_000001 makes the second insert fail; we recompute
        // the plan (which re-derives container_name + port + FQDN from
        // the new ordinal) and try again. Bounded at 8 attempts because
        // an explosion past that means something else is wrong.
        const MAX_ORDINAL_RETRIES: usize = 8;
        let (plan, member_model) = {
            let mut last_err = None;
            let mut chosen_plan: Option<AddMemberPlan> = None;
            let mut chosen_model: Option<service_members::Model> = None;
            for attempt in 0..MAX_ORDINAL_RETRIES {
                let plan = self
                    .plan_add_cluster_member(service_id, role, node_id)
                    .await?;
                let now = Utc::now();
                // See note in `initialize_cluster`: data members are stored
                // as `replica`. Promotion is a runtime concern owned by the
                // pg_auto_failover monitor and surfaced via `live_state`.
                let stored_role = if is_role_monitor(&plan.spec.role) {
                    "monitor".to_string()
                } else {
                    "replica".to_string()
                };
                let member_record = service_members::ActiveModel {
                    service_id: Set(service_id),
                    node_id: Set(plan.spec.node_id),
                    role: Set(stored_role),
                    container_id: Set(None),
                    container_name: Set(plan.container_name.clone()),
                    hostname: Set(plan.spec.hostname.clone()),
                    port: Set(None),
                    status: Set("creating".to_string()),
                    ordinal: Set(plan.spec.ordinal),
                    config: Set(None),
                    provisioning_step: Set(Some(
                        member_provisioning_step::INSERTING_ROW.to_string(),
                    )),
                    provisioning_error: Set(None),
                    created_at: Set(now),
                    updated_at: Set(now),
                    ..Default::default()
                };
                // The status check in `plan_add_cluster_member` is repeated
                // under the cluster's row lock, in the transaction that
                // inserts the member. A Stop claims the cluster under the
                // same lock (`claim_cluster`), so it either sees this member
                // or has already moved the cluster to `stopping` and this add
                // is refused. Never a member the Stop did not see.
                let lock = self.db.begin().await?;
                let checked = async {
                    let status = external_services::Entity::find_by_id(service_id)
                        .lock_exclusive()
                        .one(&lock)
                        .await?
                        .ok_or(ExternalServiceError::ServiceNotFound { id: service_id })?
                        .status;
                    if status != "running" {
                        return Err(ExternalServiceError::ParameterValidationFailed {
                            service_id,
                            reason: format!(
                                "Cluster must be in 'running' status to add a member, current: '{}'",
                                status
                            ),
                        });
                    }
                    Ok(())
                }
                .await;
                if let Err(error) = checked {
                    return Err(rollback_before_error(lock, error).await);
                }
                match member_record.insert(&lock).await {
                    Ok(model) => {
                        lock.commit().await?;
                        chosen_plan = Some(plan);
                        chosen_model = Some(model);
                        break;
                    }
                    // The failed insert is rolled back before the next attempt.
                    Err(e) if is_unique_violation(&e) => {
                        if let Err(rollback_error) = lock.rollback().await {
                            warn!(
                                service_id,
                                rollback_error = %rollback_error,
                                "Could not roll back a colliding cluster member insert"
                            );
                        }
                        // Another `add_cluster_member` won this ordinal.
                        // Loop and recompute against the now-larger
                        // member set.
                        warn!(
                            service_id,
                            attempted_ordinal = plan.spec.ordinal,
                            attempt = attempt + 1,
                            "Ordinal collision on cluster member insert; retrying with next free ordinal"
                        );
                        last_err = Some(e);
                        continue;
                    }
                    Err(e) => return Err(rollback_before_error(lock, e.into()).await),
                }
            }
            match (chosen_plan, chosen_model) {
                (Some(p), Some(m)) => (p, m),
                _ => {
                    return Err(ExternalServiceError::InternalError {
                        reason: format!(
                            "Failed to allocate a unique cluster member ordinal after {} attempts: {}",
                            MAX_ORDINAL_RETRIES,
                            last_err
                                .map(|e| e.to_string())
                                .unwrap_or_else(|| "no error captured".to_string())
                        ),
                    });
                }
            }
        };
        let member_id = member_model.id;

        // Spawn the long-running provisioning task. It owns its own Arc
        // clone of the manager so it can run independently of the request.
        let manager = self.clone();
        let plan_for_task = plan.clone();
        tokio::spawn(async move {
            manager
                .complete_add_cluster_member(member_id, plan_for_task)
                .await;
        });

        info!(
            service_id,
            member_id,
            ordinal = plan.spec.ordinal,
            "Cluster member provisioning started — see member.provisioning_step for live status"
        );

        Ok(ServiceMemberInfo {
            id: member_model.id,
            role: member_model.role,
            node_id: member_model.node_id,
            container_name: member_model.container_name,
            hostname: member_model.hostname,
            port: member_model.port,
            status: member_model.status,
            ordinal: member_model.ordinal,
            compute_ip: member_model.compute_ip,
            provisioning_step: member_model.provisioning_step,
            provisioning_error: member_model.provisioning_error,
            monitor_dropped_at: member_model.monitor_dropped_at,
            created_at: member_model.created_at,
            // Just-created members never have an FSM state to report
            // yet. The next polling cycle picks it up.
            live_state: None,
        })
    }

    /// What address should the member being added dial to reach the
    /// monitor? NOT simply "whatever's in `monitor.hostname`": that
    /// field only reflects the topology `has_remote_members` decided at
    /// the *cluster's* creation time (see `resolve_member_hostname`) and
    /// is never retroactively recomputed — for a cluster created
    /// all-local it stays the monitor's plain Docker container name
    /// forever, even after this exact call adds the cluster's first
    /// remote member. A plain container name only resolves via Docker's
    /// embedded DNS on the monitor's own host, so trusting it blindly
    /// here would hand a cross-host member an address it can never
    /// reach.
    ///
    /// Derive reachability from the actual node topology of *this* add
    /// instead — it can't go stale the way a persisted string can:
    ///   - monitor is on a remote node: always need its real underlay
    ///     address, regardless of where the new member lands.
    ///   - monitor is local but the new member is remote: the new
    ///     member needs this control-plane host's private IP, not the
    ///     monitor's container name (unreachable from another host).
    ///   - both local: same Docker host, so whatever's already
    ///     persisted (container name, or FQDN if the cluster happens to
    ///     be DNS-enabled) resolves natively.
    ///
    /// Over the overlay it is simply the monitor's overlay name.
    async fn monitor_address_for_add(
        &self,
        service_name: &str,
        monitor: &service_members::Model,
        node_id: Option<i32>,
        use_overlay_names: bool,
    ) -> Result<String, ExternalServiceError> {
        let address = if use_overlay_names {
            cluster_member_fqdn(service_name, monitor.ordinal)
        } else {
            match Self::monitor_reachability_for_add(monitor.node_id, node_id) {
                MonitorReachability::MonitorNode(nid) => {
                    let node = nodes::Entity::find_by_id(nid)
                        .one(self.db.as_ref())
                        .await?
                        .ok_or(ExternalServiceError::InternalError {
                            reason: format!("Monitor's node {} not found", nid),
                        })?;
                    node.data_address().to_string()
                }
                MonitorReachability::LocalControlPlane => self
                    .control_plane_member_address(service_name)
                    .await?
                    .to_string(),
                MonitorReachability::SameHost => monitor
                    .hostname
                    .clone()
                    .unwrap_or_else(|| format!("postgres-{}-monitor", service_name)),
            }
        };
        Ok(address)
    }

    /// The ordinal a new member of cluster `service_id` (named
    /// `service_name`) takes: the lowest one no member in `existing_members`
    /// holds and whose container name is not reserved.
    ///
    /// A removed member whose container still waits for its lost node to
    /// come back keeps its name reserved: the cleanup removes the container
    /// by that name, so no new member may take it while the cleanup is
    /// pending, whether that member's add succeeds or fails. The reservation
    /// and the member row's deletion commit together, so a concurrent add
    /// sees one or the other. A record an in-place restore released from the
    /// service (`precreate_cluster_members`) reserves its name all the same,
    /// and so does another service that has the name. Nor is it a name that a
    /// container or a volume has on `node_id`, where the member goes.
    pub(crate) async fn next_member_ordinal(
        &self,
        service_id: i32,
        service_name: &str,
        node_id: Option<i32>,
        existing_members: &[service_members::Model],
    ) -> Result<i32, ExternalServiceError> {
        let used: std::collections::BTreeSet<i32> =
            existing_members.iter().map(|m| m.ordinal).collect();
        let mut reserved = reserved_member_names(self.db.as_ref(), service_id).await?;
        reserved.extend(
            self.names_of_other_services(self.db.as_ref(), service_id, service_name)
                .await?
                .into_iter()
                .map(|holder| holder.container),
        );
        let name_of = |ordinal| {
            temps_providers_core::externalsvc::naming::postgres_cluster_member_container_name(
                service_name,
                ordinal,
            )
        };
        let mut workers = WorkerClients::new();
        loop {
            let ordinal = lowest_free_ordinal(&used, &reserved, name_of);
            let name = name_of(ordinal);
            // One that does not fit in the cluster is refused by its port.
            if ordinal >= i32::from(CLUSTER_PORT_BLOCK_SIZE) {
                return Ok(ordinal);
            }
            let Some(what) = self.in_the_way(node_id, &name, &mut workers).await? else {
                return Ok(ordinal);
            };
            warn!(
                service_id,
                "Not using a cluster member number: {}",
                what.describe(&name, node_id)
            );
            reserved.insert(name);
        }
    }

    /// The services, other than cluster `service_id` (named `service_name`), that
    /// have a name one of its members can take.
    async fn names_of_other_services<C: sea_orm::ConnectionTrait>(
        &self,
        conn: &C,
        service_id: i32,
        service_name: &str,
    ) -> Result<Vec<ContainerNameHolder>, ExternalServiceError> {
        let names = container_names_of("postgres", "cluster", service_name);
        let own = Some(service_id);
        Ok(container_name_holders(conn, &self.encryption_service, &names, own, None).await?)
    }

    /// The ordinals of `members`, in their order, for cluster `service_id`
    /// (named `service_name`) built from scratch ([`cluster_ordinals`]), except
    /// that a data member never takes a name a pending clean-up has reserved (see
    /// [`Self::next_member_ordinal`]). The cluster is then built without waiting
    /// for a lost node, and the clean-up still finds only the removed member's
    /// container under the name. Nor does it take one another service has, which
    /// both may have since before that was refused, or one of the names `taken` by
    /// something else on the machine it goes to ([`Self::free_cluster_ordinals`]). The monitor
    /// has no other name to take: it is refused on a node where its name is not
    /// free.
    ///
    /// A record is only acted on once it is
    /// [`PENDING_REMOVAL_RETRY_AFTER_SECS`] old, so one written after this read
    /// finds the new member's row holding the name, and leaves it alone.
    ///
    /// [`PENDING_REMOVAL_RETRY_AFTER_SECS`]: super::pending_removals::PENDING_REMOVAL_RETRY_AFTER_SECS
    pub(super) async fn new_cluster_ordinals<C: sea_orm::ConnectionTrait>(
        &self,
        conn: &C,
        service_id: i32,
        service_name: &str,
        members: &[ClusterMemberRequest],
        taken: &HashSet<PlannedContainer>,
    ) -> Result<Vec<i32>, ExternalServiceError> {
        let containers = reserved_member_containers(conn, service_id).await?;
        refuse_reserved_monitor(service_id, service_name, members, &containers)?;
        let others = self
            .names_of_other_services(conn, service_id, service_name)
            .await?;
        let monitors = planned_monitors(service_name, members);
        refuse_taken_names(service_id, service_name, &monitors, &others)?;
        let reserved: HashSet<String> = containers
            .into_iter()
            .map(|(_, name)| name)
            .chain(others.into_iter().map(|holder| holder.container))
            .collect();
        let ordinals = cluster_ordinals(members, |node_id, ordinal| {
            let name =
                temps_providers_core::externalsvc::naming::postgres_cluster_member_container_name(
                    service_name,
                    ordinal,
                );
            reserved.contains(&name) || taken.contains(&(name, node_id))
        });
        // Each ordinal has its own host port in the cluster's block.
        let last = ordinals.iter().max().copied().unwrap_or_default();
        if last >= i32::from(CLUSTER_PORT_BLOCK_SIZE) {
            return Err(ExternalServiceError::ClusterPortsUnavailable {
                service_id,
                reason: format!(
                    "its {} members do not fit in the cluster's {CLUSTER_PORT_BLOCK_SIZE} member \
                     numbers: some are still held by removed members whose container or data volume \
                     may be left on its node. Bring lost nodes back and update the agents of \
                     older ones so that is cleared, or remove the nodes from Temps, then try again.{}",
                    members.len(),
                    names_in_use(taken),
                ),
            });
        }
        Ok(ordinals)
    }

    /// Validate the add-member request and resolve everything needed by
    /// the background provisioner. Anything that should fail synchronously
    /// (returning a 400 to the user) belongs here.
    async fn plan_add_cluster_member(
        &self,
        service_id: i32,
        role: &str,
        node_id: Option<i32>,
    ) -> Result<AddMemberPlan, ExternalServiceError> {
        info!(
            service_id,
            role,
            node_id = ?node_id,
            "Adding cluster member (validating)"
        );

        let service = self.get_service(service_id).await?;

        if service.topology != "cluster" {
            return Err(ExternalServiceError::ParameterValidationFailed {
                service_id,
                reason: "add_cluster_member is only valid for cluster topology services"
                    .to_string(),
            });
        }
        if service.status != "running" {
            return Err(ExternalServiceError::ParameterValidationFailed {
                service_id,
                reason: format!(
                    "Cluster must be in 'running' status to add a member, current: '{}'",
                    service.status
                ),
            });
        }

        if role_from_str(role) != Some(crate::ClusterRole::Replica) {
            return Err(ExternalServiceError::ParameterValidationFailed {
                service_id,
                reason: format!(
                    "Only 'replica' members can be added at runtime (got '{}'). \
                     Monitor is a singleton; primary is elected by pg_auto_failover.",
                    role
                ),
            });
        }

        let service_type = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service_id,
                service_type: service.service_type.clone(),
            }
        })?;

        let pg_cluster = match service_type {
            ServiceType::Postgres => PostgresClusterService::new(service.name.clone()),
            _ => {
                return Err(ExternalServiceError::ParameterValidationFailed {
                    service_id,
                    reason: format!(
                        "add_cluster_member is only supported for Postgres clusters (got '{}')",
                        service.service_type
                    ),
                });
            }
        };

        let existing_members = service_members::Entity::find()
            .filter(service_members::Column::ServiceId.eq(service_id))
            .order_by_asc(service_members::Column::Ordinal)
            .all(self.db.as_ref())
            .await?;

        let monitor = existing_members
            .iter()
            .find(|m| is_role_monitor(&m.role))
            .ok_or(ExternalServiceError::InitializationFailed {
                id: service_id,
                reason: "Cannot add member: cluster has no monitor".to_string(),
            })?;

        // ADR 056: refuse a node without the cross-node overlay when the
        // cluster spans hosts once this member is added.
        let placements: Vec<Option<i32>> = existing_members
            .iter()
            .map(|m| m.node_id)
            .chain(std::iter::once(
                node_id.filter(|id| *id != Self::CONTROL_PLANE_NODE_ID),
            ))
            .collect();
        let placement_nodes: Vec<i32> = placements.iter().flatten().copied().collect();
        let candidates = nodes::Entity::find()
            .filter(nodes::Column::Id.is_in(placement_nodes))
            .all(self.db.as_ref())
            .await?;
        if let Some(node_id) = node_id
            .filter(|id| *id != Self::CONTROL_PLANE_NODE_ID)
            .filter(|id| candidates.iter().all(|node| node.id != *id))
        {
            return Err(ExternalServiceError::NodeNotFound {
                service_id,
                node_id,
            });
        }
        Self::refuse_nodes_without_overlay(service_id, &placements, &candidates)?;

        let readiness = self.overlay_readiness(&placements).await?;
        let addressing = select_member_addressing(&placements, readiness.clone());
        // How the existing members registered, as the monitor holds it.
        let report = self.cluster_health(&service).await;
        let registered_hosts: Option<Vec<String>> = report
            .monitor_error
            .is_none()
            .then(|| report.members.iter().map(|m| m.nodehost.clone()).collect());
        let use_overlay_names = add_uses_overlay_names(
            &addressing,
            &readiness,
            &existing_members,
            registered_hosts.as_deref(),
        )
        .map_err(|reason| ExternalServiceError::ParameterValidationFailed { service_id, reason })?;
        if let MemberAddressing::HostAddresses { reason } = &addressing {
            warn!(
                service_id,
                cluster = %service.name,
                reason = %reason,
                "New cluster member cannot use overlay names; falling back to host addresses, \
                 which containers may be unable to reach across the mesh"
            );
        }

        let monitor_hostname = self
            .monitor_address_for_add(&service.name, monitor, node_id, use_overlay_names)
            .await?;
        let monitor_port = monitor
            .port
            .and_then(|port| u16::try_from(port).ok())
            .ok_or(ExternalServiceError::InitializationFailed {
                id: service_id,
                reason: format!(
                    "Monitor '{}' has no valid host port recorded ({:?})",
                    monitor.container_name, monitor.port
                ),
            })?;

        // Reuse the lowest free ordinal (≥ 1 — 0 is reserved for the
        // monitor) so that delete-then-add gives the operator back the
        // same node identity (e.g. node-2 stays node-2). Falling through
        // to MAX+1 here meant a removed node-2 would come back as node-4
        // and pg_auto_failover treated the original :6152 ghost as a new
        // peer, blocking the FSM. Together with the
        // `pg_autoctl drop node` call in `remove_cluster_member`, this
        // makes delete+add idempotent from the cluster's point of view.
        let next_ordinal = self
            .next_member_ordinal(
                service_id,
                &service.name,
                node_id.filter(|id| *id != Self::CONTROL_PLANE_NODE_ID),
                &existing_members,
            )
            .await?;

        let has_any_remote =
            existing_members.iter().any(|m| m.node_id.is_some()) || node_id.is_some();
        let has_any_local =
            existing_members.iter().any(|m| m.node_id.is_none()) || node_id.is_none();
        // As at creation: members on overlay names never dial a host address.
        let control_plane_address: Option<std::net::IpAddr> =
            if control_plane_members_publish_on_host_address(
                has_any_remote && has_any_local,
                use_overlay_names,
            ) {
                Some(self.control_plane_member_address(&service.name).await?)
            } else {
                None
            };

        // A worker member must be able to reach every control-plane member
        // (the monitor to register, a local primary to replicate from). A
        // control-plane member created while the cluster was single-host —
        // or by a release that only ever published on loopback — is not
        // reachable from a worker, and adding one would just produce a member
        // that never registers. Refuse up front with the reason.
        // Over the overlay the host address is not used, so it does not matter.
        if let (Some(address), Some(_), false) = (control_plane_address, node_id, use_overlay_names)
        {
            for local in existing_members.iter().filter(|m| m.node_id.is_none()) {
                let Some(port) = local.port.and_then(|p| u16::try_from(p).ok()) else {
                    continue;
                };
                if !self
                    .local_member_published_on(&local.container_name, port, address)
                    .await?
                {
                    return Err(ExternalServiceError::ControlPlaneMemberUnreachable {
                        name: service.name.clone(),
                        container_name: local.container_name.clone(),
                        port,
                        address: address.to_string(),
                    });
                }
            }
        }
        let local_private_ip: Option<String> = match node_id {
            None => control_plane_address.map(|ip| ip.to_string()),
            Some(_) => None,
        };

        let hostname: Option<String> = if use_overlay_names {
            Some(cluster_member_fqdn(&service.name, next_ordinal))
        } else if let Some(nid) = node_id {
            let node = nodes::Entity::find_by_id(nid)
                .one(self.db.as_ref())
                .await?
                .ok_or(ExternalServiceError::NodeNotFound {
                    service_id,
                    node_id: nid,
                })?;
            Some(node.data_address().to_string())
        } else {
            local_private_ip
        };

        let spec = ClusterMemberSpec {
            role: role.to_string(),
            node_id,
            ordinal: next_ordinal,
            hostname,
        };

        // A member added to a cluster created before SCRAM auth must not be
        // the first SCRAM member: once it is primary, the existing members
        // would have no password for it. Upgrade the running members first.
        let (parameters, cluster_auth, _) = self.ensure_cluster_auth_secrets(service_id).await?;
        // Stored credentials alone do not prove an interrupted upgrade converged.
        self.prepare_cluster_auth_for_new_member(service_id).await?;
        let service_config = ServiceConfig {
            name: service.name.clone(),
            service_type,
            version: service.version.clone(),
            parameters: serde_json::to_value(&parameters).map_err(|e| {
                ExternalServiceError::InternalError {
                    reason: format!("Failed to serialize parameters: {}", e),
                }
            })?,
        };
        let cluster_config: crate::externalsvc::postgres_cluster::PostgresClusterConfig =
            serde_json::from_value(service_config.parameters.clone()).map_err(|e| {
                ExternalServiceError::InternalError {
                    reason: format!("Failed to parse cluster config: {}", e),
                }
            })?;

        // Inherit cluster-wide resource limits when adding a new member so
        // every node ends up with the same caps as the rest of the cluster.
        let member_limits =
            crate::externalsvc::ServiceResourceLimits::from_parameters(&service_config.parameters);
        if let Err(e) = member_limits.validate() {
            return Err(ExternalServiceError::InternalError {
                reason: format!("Invalid cluster resource limits: {}", e),
            });
        }

        // The monitor sits at the base of the cluster's port block, so the
        // block is read from it rather than recomputed from the service id.
        let member_port = cluster_member_port(monitor_port, spec.ordinal).ok_or(
            ExternalServiceError::ClusterPortsUnavailable {
                service_id,
                reason: format!(
                    "member ordinal {} does not fit in the cluster's {}-port block starting at \
                     {}; a cluster has at most {} members",
                    spec.ordinal, CLUSTER_PORT_BLOCK_SIZE, monitor_port, CLUSTER_PORT_BLOCK_SIZE
                ),
            },
        )?;

        let member_params = pg_cluster.build_member_params(
            &spec,
            &cluster_config,
            &monitor_hostname,
            monitor_port,
            member_port,
            member_limits,
            &cluster_auth,
        );
        let container_name = member_params.container_name.clone();
        let member_fqdn = cluster_member_fqdn(&service.name, spec.ordinal);

        Ok(AddMemberPlan {
            service_id,
            spec,
            container_name,
            member_fqdn,
            member_port,
            member_params,
            control_plane_address: node_id.is_none().then_some(control_plane_address).flatten(),
            use_overlay_names,
        })
    }

    /// Background half of `add_cluster_member`. Owns the long-running
    /// container creation + DNS registration. Updates the row's
    /// `provisioning_step` after each phase so the UI's polling loop
    /// can render progress.
    async fn complete_add_cluster_member(self: Arc<Self>, member_id: i32, plan: AddMemberPlan) {
        let service_id = plan.service_id;
        let ordinal = plan.spec.ordinal;

        info!(
            service_id,
            member_id,
            ordinal,
            container = %plan.container_name,
            "Provisioning replica container"
        );
        // Fence the irreversible step: the container is only created while
        // the member row still exists. A row deleted meanwhile (its cluster
        // was deleted) means nothing must be created for it.
        match self
            .claim_provisioning_step(member_id, member_provisioning_step::PROVISIONING_CONTAINER)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                info!(
                    service_id,
                    member_id,
                    container = %plan.container_name,
                    "Cluster member was deleted before its container was created; not creating it"
                );
                return;
            }
            Err(e) => {
                self.fail_member(
                    member_id,
                    format!("Could not record the provisioning step: {}", e),
                )
                .await;
                return;
            }
        }

        let create_outcome: Result<(String, Option<i32>, Option<String>), ExternalServiceError> =
            if let Some(nid) = plan.spec.node_id {
                let client = match self.get_remote_client(nid).await {
                    Ok(c) => c,
                    Err(e) => {
                        self.fail_member(
                            member_id,
                            format!(
                                "Could not reach worker node {} to provision container: {}",
                                nid, e
                            ),
                        )
                        .await;
                        return;
                    }
                };
                // Never an address another record on the node still names.
                let overlay = match self.cluster_member_overlay_hint(service_id, nid).await {
                    Ok(hint) => hint,
                    Err(e) => {
                        self.fail_member(member_id, e.to_string()).await;
                        return;
                    }
                };
                let volume_name = format!("{}_data", plan.container_name);
                let limits_for_remote = if plan.member_params.resource_limits.is_unlimited() {
                    None
                } else {
                    Some(plan.member_params.resource_limits.clone())
                };
                let remote_params = RemoteServiceCreateParams {
                    name: plan.container_name.clone(),
                    service_type: "postgres".to_string(),
                    image: plan.member_params.image.clone(),
                    environment: plan.member_params.environment.clone(),
                    port_mappings: vec![RemotePortMapping {
                        host_port: plan.member_params.container_port,
                        container_port: plan.member_params.container_port,
                    }],
                    volumes: HashMap::from([(volume_name, plan.member_params.volume_path.clone())]),
                    network: Some(temps_core::NETWORK_NAME.to_string()),
                    command: plan.member_params.command.clone(),
                    resource_limits: limits_for_remote,
                    overlay: Some(overlay),
                };
                client
                    .create_service(remote_params)
                    .await
                    .map(|r| (r.container_id, Some(r.host_port as i32), r.compute_ip))
                    .map_err(|e| ExternalServiceError::InitializationFailed {
                        id: service_id,
                        reason: format!(
                            "Failed to create cluster member '{}' on node {}: {}",
                            plan.container_name, nid, e
                        ),
                    })
            } else {
                self.create_local_cluster_member(
                    &plan.container_name,
                    &plan.member_params,
                    plan.control_plane_address,
                )
                .await
                .map_err(|e| ExternalServiceError::InitializationFailed {
                    id: service_id,
                    reason: format!(
                        "Failed to create local cluster member '{}': {}",
                        plan.container_name, e
                    ),
                })
            };

        let (container_id, host_port, compute_ip) = match create_outcome {
            Ok(t) => t,
            Err(e) => {
                self.fail_member(member_id, e.to_string()).await;
                return;
            }
        };

        // Promote the row to "running" with the live container metadata.
        let updated_at = Utc::now();
        let update_result = service_members::Entity::update_many()
            .col_expr(
                service_members::Column::ContainerId,
                Expr::value(container_id.clone()),
            )
            .col_expr(service_members::Column::Port, Expr::value(host_port))
            .col_expr(service_members::Column::Status, Expr::value("running"))
            .col_expr(
                service_members::Column::Hostname,
                Expr::value(plan.member_fqdn.clone()),
            )
            .col_expr(
                service_members::Column::ComputeIp,
                Expr::value(compute_ip.clone()),
            )
            .col_expr(
                service_members::Column::ProvisioningStep,
                Expr::value(member_provisioning_step::REGISTERING_DNS),
            )
            .col_expr(service_members::Column::UpdatedAt, Expr::value(updated_at))
            .filter(service_members::Column::Id.eq(member_id))
            .exec(self.db.as_ref())
            .await;
        match update_result {
            Ok(result) if result.rows_affected == 0 => {
                // The row was deleted while the container was being created
                // (its cluster was deleted): nothing tracks this container,
                // so it would run, restart and keep its volume forever.
                warn!(
                    service_id,
                    member_id,
                    container = %plan.container_name,
                    "Cluster member was deleted while its container was being created; \
                     removing the container and its volume"
                );
                self.discard_container_without_a_row(&plan, &container_id)
                    .await;
                return;
            }
            Ok(_) => {}
            Err(e) => {
                self.fail_member(
                    member_id,
                    format!("Container created but DB update failed: {}", e),
                )
                .await;
                return;
            }
        }

        // Over the overlay the other members reach this one by its name only:
        // without an overlay address or its record it would never be reached.
        if plan.use_overlay_names && compute_ip.is_none() {
            self.abandon_unreachable_member(
                &plan,
                member_id,
                &container_id,
                format!(
                    "cluster member '{}' did not get an address on the cross-node overlay, \
                     so the other members cannot reach it by its name {}",
                    plan.container_name, plan.member_fqdn
                ),
            )
            .await;
            return;
        }

        // Register Tier-2 DNS A record using the same topology-aware
        // selection as initial cluster creation.
        let (record_ip, record_port) = self
            .resolve_member_dns_endpoint(
                plan.spec.node_id,
                compute_ip.as_deref(),
                &plan.container_name,
                host_port,
                plan.member_port,
            )
            .await
            .map(|(ip, port)| (Some(ip), port))
            .unwrap_or((None, plan.member_port as i32));
        if let Some(ip) = record_ip {
            let draft = temps_dns::EndpointDraft {
                fqdn: plan.member_fqdn.clone(),
                record_type: temps_dns::InternalRecordType::A,
                target_ip: Some(ip.clone()),
                target_port: Some(record_port),
                ttl: 30,
                owner_kind: temps_dns::InternalOwnerKind::ServiceMember,
                owner_id: member_id as i64,
                node_id: plan.spec.node_id,
            };
            if let Err(e) = self
                .dns_registry
                .replace_endpoints_for_owner(
                    temps_dns::InternalOwnerKind::ServiceMember,
                    member_id as i64,
                    &[draft],
                )
                .await
            {
                if plan.use_overlay_names {
                    self.abandon_unreachable_member(
                        &plan,
                        member_id,
                        &container_id,
                        format!(
                            "could not publish the DNS name {} of cluster member '{}': {}",
                            plan.member_fqdn, plan.container_name, e
                        ),
                    )
                    .await;
                    return;
                }
                warn!(
                    service_id,
                    member_id,
                    fqdn = %plan.member_fqdn,
                    ip = %ip,
                    error = %e,
                    "Failed to register DNS record for added cluster member"
                );
            } else {
                info!(
                    service_id,
                    member_id,
                    fqdn = %plan.member_fqdn,
                    ip = %ip,
                    port = record_port,
                    "Registered DNS A record for added cluster member"
                );
            }
        }

        if let Ok(false) = self
            .claim_provisioning_step(member_id, member_provisioning_step::DONE)
            .await
        {
            // Removed while its DNS record was being registered: the removal
            // already deleted the container and the row, so the record just
            // written would point at nothing.
            if let Err(e) = self
                .dns_registry
                .delete_by_owner(
                    temps_dns::InternalOwnerKind::ServiceMember,
                    member_id as i64,
                )
                .await
            {
                warn!(
                    service_id,
                    member_id,
                    error = %e,
                    "Failed to drop the DNS record of a cluster member removed during provisioning"
                );
            }
            return;
        }
        // The new data node starts on its self-signed certificate, and the
        // cluster certificate must now name it too: re-issue and apply.
        self.reconcile_cluster_server_tls(service_id, "cluster member added")
            .await;
        info!(
            service_id,
            member_id,
            ordinal,
            "Cluster member added; reconciler will refresh role records on next tick"
        );
        self.warn_linked_apps_holding_member_addresses(service_id, "member added")
            .await;
    }

    /// Record `step` on the member row. `Ok(false)` when the row no longer
    /// exists, which is what fences each irreversible provisioning step: the
    /// update is a single statement, so it either lands on the live row or
    /// tells the task the member is gone.
    ///
    /// On a member being removed, `updated_at` is when the removal marked it
    /// ([`HeldRemoval::marked_at`]), which its age is told from: it is left
    /// alone.
    pub(super) async fn claim_provisioning_step(
        &self,
        member_id: i32,
        step: &str,
    ) -> Result<bool, sea_orm::DbErr> {
        let result = service_members::Entity::update_many()
            .col_expr(service_members::Column::ProvisioningStep, Expr::value(step))
            .col_expr(
                service_members::Column::UpdatedAt,
                Expr::case(
                    Expr::col(service_members::Column::Status).eq(MEMBER_REMOVING_STATUS),
                    Expr::col(service_members::Column::UpdatedAt),
                )
                .finally(Utc::now())
                .into(),
            )
            .filter(service_members::Column::Id.eq(member_id))
            .exec(self.db.as_ref())
            .await?;
        Ok(result.rows_affected > 0)
    }

    /// Undo an added member the others could never reach by its overlay
    /// name. Its container starts before its name is published, so it may
    /// already have registered with the monitor (under its container name),
    /// and a registered node that never answers can wedge the cluster: the
    /// container goes first, so nothing registers it again, then the
    /// registration.
    async fn abandon_unreachable_member(
        &self,
        plan: &AddMemberPlan,
        member_id: i32,
        container_id: &str,
        reason: String,
    ) {
        // Forced only once its container is gone: a container still
        // running could otherwise keep serving while the monitor forgets it.
        let removed = self
            .discard_member_container(plan, Some(container_id))
            .await;
        let mode = if removed.is_some_and(|removed| removed != RemovedContainer::NoLocalDaemon) {
            MonitorDrop::Force
        } else {
            MonitorDrop::Graceful
        };
        if let Err(e) = self
            .drop_node_from_monitor(plan.service_id, &plan.container_name, mode)
            .await
        {
            warn!(
                service_id = plan.service_id,
                member_id,
                node_name = %plan.container_name,
                error = %e,
                "Could not drop the abandoned cluster member from the monitor; \
                 it may stay listed there until removed"
            );
        }
        self.fail_member(member_id, reason).await;
    }

    /// Remove container `container_id`, which provisioning created for a member
    /// whose row was deleted meanwhile, recorded first: no row holds its name.
    async fn discard_container_without_a_row(&self, plan: &AddMemberPlan, container_id: &str) {
        let node_id = plan.spec.node_id;
        let recorded = self
            .record_container_without_a_row(node_id, &plan.container_name, container_id)
            .await;
        let record = match recorded {
            Ok(record) => record,
            // While the container exists its name is taken, and no new member can
            // mount its volume. Removing it unrecorded could leave the volume
            // under a free name.
            Err(error) => {
                error!(
                    service_id = plan.service_id,
                    ?node_id,
                    container = %plan.container_name,
                    %container_id,
                    %error,
                    "Could not record the container of a deleted cluster member, so it was not \
                     removed: remove it and its data volume on that node by hand"
                );
                return;
            }
        };
        let removed = self
            .discard_member_container(plan, Some(container_id))
            .await;
        if let (Some(record), Some(removed)) = (&record, &removed) {
            self.settle_left_container(record, false, removed).await;
        }
    }

    /// Remove the container `container_id` (and its data volume) that
    /// provisioning created for a member whose row is gone. Best effort,
    /// logged: there is no row left to record a failure on. What it left,
    /// or `None` when it failed.
    async fn discard_member_container(
        &self,
        plan: &AddMemberPlan,
        container_id: Option<&str>,
    ) -> Option<RemovedContainer> {
        let service_id = plan.service_id;
        let removed = self
            .remove_container_of_member(plan.spec.node_id, &plan.container_name, container_id)
            .await;
        match &removed {
            Ok(RemovedContainer::Gone { volumes_left }) => {
                if let Some(volumes) = volumes_left {
                    warn!(
                        service_id,
                        container = %plan.container_name,
                        "Removed the container of a deleted cluster member, but its data volume \
                         is left: {volumes}"
                    );
                }
            }
            Ok(RemovedContainer::VolumesNotReported) => warn!(
                service_id,
                node_id = ?plan.spec.node_id,
                container = %plan.container_name,
                "Removed the container of a deleted cluster member, but its node's agent is too \
                 old to report whether a data volume was left; update the agent"
            ),
            Ok(RemovedContainer::NoLocalDaemon) => {}
            Err(e) => error!(
                service_id,
                node_id = ?plan.spec.node_id,
                container = %plan.container_name,
                error = %e,
                "Failed to remove the container of a deleted cluster member"
            ),
        }
        removed.ok()
    }

    /// Mark the member as failed and stash the error message so the UI
    /// can render it. Best-effort: a DB write failure here is logged but
    /// can't be recovered from.
    ///
    /// A member being removed keeps that status: a provisioning task that
    /// fails late must not hand a reserved member back to the quorum count.
    pub(super) async fn fail_member(&self, member_id: i32, error_message: String) {
        warn!(
            member_id,
            error = %error_message,
            "Cluster member provisioning failed"
        );
        let result = service_members::Entity::update_many()
            .col_expr(service_members::Column::Status, Expr::value("failed"))
            .col_expr(
                service_members::Column::ProvisioningStep,
                Expr::value(member_provisioning_step::FAILED),
            )
            .col_expr(
                service_members::Column::ProvisioningError,
                Expr::value(error_message),
            )
            .col_expr(service_members::Column::UpdatedAt, Expr::value(Utc::now()))
            .filter(service_members::Column::Id.eq(member_id))
            .filter(service_members::Column::Status.ne(MEMBER_REMOVING_STATUS))
            .exec(self.db.as_ref())
            .await;
        if let Err(e) = result {
            warn!(member_id, error = %e, "Failed to mark member as failed");
        }
    }

    /// Look up a single cluster member. Returns `NotFound` if the row
    /// doesn't belong to the named service so callers can return a 404
    /// without leaking the existence of unrelated members.
    pub async fn get_cluster_member(
        &self,
        service_id: i32,
        member_id: i32,
    ) -> Result<ServiceMemberInfo, ExternalServiceError> {
        let member = service_members::Entity::find_by_id(member_id)
            .one(self.db.as_ref())
            .await?
            .filter(|m| m.service_id == service_id)
            .ok_or(ExternalServiceError::ClusterMemberNotFound {
                service_id,
                member_id,
            })?;

        Ok(ServiceMemberInfo {
            id: member.id,
            role: member.role,
            node_id: member.node_id,
            container_name: member.container_name,
            hostname: member.hostname,
            port: member.port,
            status: member.status,
            ordinal: member.ordinal,
            compute_ip: member.compute_ip,
            provisioning_step: member.provisioning_step,
            provisioning_error: member.provisioning_error,
            monitor_dropped_at: member.monitor_dropped_at,
            created_at: member.created_at,
            // Single-member fetch path. Callers that need live state for
            // a single member should use `member_is_live_primary` or
            // `get_service_members_with_live_state` instead.
            live_state: None,
        })
    }

    /// Under cluster `service_id`'s row lock, refuse while a Stop, Start or
    /// member restart holds it ([`cluster_claim_is_held`]), while it is
    /// `creating` (provisioned, rebuilt or restored in place), or when removing
    /// `member` would break quorum ([`member_removal_breaks_quorum`]), else
    /// fence any stale claim and record `member` as
    /// [`MEMBER_REMOVING_STATUS`]. The member restart claims the cluster
    /// under the same lock, so either it sees the member being removed, or
    /// the removal sees it busy.
    ///
    /// pg_auto_failover needs two data members (a primary and a standby)
    /// for HA. Members already being removed do not count, and the count is
    /// taken under the lock, so two concurrent removals are serialized: the
    /// second sees the first's mark and is refused if too few would remain.
    /// `lost_replacement` is the monitor name of the primary that replaced
    /// `member`, given only when `member`'s node is offline. It lowers the
    /// floor to one remaining data member, but only if it names another
    /// stored data member that is not itself being removed, judged under
    /// the lock: a writer Temps does not track, or one a concurrent removal
    /// already holds, would leave a cluster whose remaining member was never
    /// confirmed as the primary. A member already being removed was
    /// admitted before: a retry finishes it without being admitted again,
    /// even if its node has come back.
    ///
    /// With [`QuorumSource::Confirm`], the monitor and the members' nodes
    /// are read again right before the lock is taken (see
    /// [`confirm_quorum`]), never while it is held: the transaction holds a
    /// pool connection for its whole life, so no other connection, monitor
    /// call or network wait happens inside it. A pool of one connection
    /// works, and the lock is held only for the row reads and writes.
    pub(super) async fn hold_member_for_removal(
        &self,
        service_id: i32,
        member: &service_members::Model,
        source: impl Into<QuorumSource<'_>>,
    ) -> Result<HeldRemoval, ExternalServiceError> {
        let source = source.into();
        // The fresh read, made before the transaction opens.
        let confirmed = match source {
            QuorumSource::Given(_) => None,
            QuorumSource::Confirm(earlier) => {
                let service = self.get_service(service_id).await?;
                let members = service_members::Entity::find()
                    .filter(service_members::Column::ServiceId.eq(service_id))
                    .all(self.db.as_ref())
                    .await?;
                let read = || self.read_removal_quorum(&service, member, &members);
                Some(confirm_quorum(service_id, member.id, earlier, &members, read).await?)
            }
        };
        let txn = self.db.begin().await?;
        let held: Result<HeldRemoval, ExternalServiceError> = async {
            let service = external_services::Entity::find_by_id(service_id)
                .lock_exclusive()
                .one(&txn)
                .await?
                .ok_or(ExternalServiceError::ServiceNotFound { id: service_id })?;
            if cluster_claim_is_held(
                &service.status,
                cluster_claim_refreshed_at(&service),
                Utc::now(),
            ) {
                return Err(ExternalServiceError::ClusterBusy {
                    service_id,
                    action: "remove a member from",
                });
            }
            // An in-place restore, a Retry or the first provisioning is
            // replacing the members, or creating them: the container name may
            // be another member's by the time this removal deletes it. The
            // teardown claim writes this status under the same lock, from
            // whichever process runs the restore.
            if service.status == "creating" {
                return Err(ExternalServiceError::ClusterNotSettled {
                    service_id,
                    action: "remove a member from",
                    status: service.status,
                    remedy: "Wait until its members are created or restored, then retry",
                });
            }
            let members = service_members::Entity::find()
                .filter(service_members::Column::ServiceId.eq(service_id))
                .all(&txn)
                .await?;
            // Gone since this request read it: another removal finished it,
            // and its container name may already be a new member's.
            let status_before = members
                .iter()
                .find(|m| m.id == member.id)
                .map(|m| m.status.clone())
                .ok_or(ExternalServiceError::ClusterMemberNotFound {
                    service_id,
                    member_id: member.id,
                })?;
            let already_admitted = status_before == MEMBER_REMOVING_STATUS;
            // The decision comes from the monitor read taken right before
            // the lock, not from the one the request made before: a peer
            // may have died or come back meanwhile (see `confirm_quorum`).
            // The rows it is applied to are the ones read under the lock.
            let (quorum, fresh_standing, monitor_readable) = match (&confirmed, source) {
                (Some(read), _) => (&read.quorum, Some(read.standing), Some(read.readable)),
                (None, QuorumSource::Given(quorum)) => (quorum, None, None),
                (None, QuorumSource::Confirm(earlier)) => (earlier, None, None),
            };
            if fresh_standing.is_some_and(|standing| standing.live_primary) {
                return Err(ExternalServiceError::ParameterValidationFailed {
                    service_id,
                    reason: format!(
                        "Cannot remove member {}: the failover monitor now reports it as the \
                         primary. Trigger a failover first, then remove it once it has been \
                         demoted to a replica or has gone offline.",
                        member.id
                    ),
                });
            }
            let data_members = protecting_data_members(&members, member.id, quorum);
            let lost_and_replaced = quorum.lost_replacement.as_deref().is_some_and(|primary| {
                members.iter().any(|m| {
                    m.id != member.id
                        && !is_role_monitor(&m.role)
                        && m.status != MEMBER_REMOVING_STATUS
                        && monitor_names(m).iter().any(|name| name == primary)
                })
            });
            let protects_nothing = lost_and_replaced || quorum.member_out_of_quorum;
            if !already_admitted && member_removal_breaks_quorum(data_members, protects_nothing) {
                return Err(ExternalServiceError::ParameterValidationFailed {
                    service_id,
                    reason: format!(
                        "Refusing to remove member: cluster has only {data_members} data \
                         member(s) that still protect it, not already being removed (lost \
                         members and members the monitor no longer lists do not count); \
                         removing this one would drop the cluster below the 2-member quorum \
                         required for HA. Add a replica first, then remove."
                    ),
                });
            }
            // A stale claim's holder may only have stalled, with this
            // member in a list it read before. Replacing the token fences
            // it: its next refresh, made before it acts on any member,
            // finds the claim gone. Stale recovery still finishes or
            // returns the claim.
            if matches!(
                service.status.as_str(),
                "stopping" | "starting" | MEMBER_RESTART_CLAIM_STATUS
            ) {
                external_services::Entity::update_many()
                    .col_expr(
                        external_services::Column::ClaimToken,
                        sea_orm::sea_query::Expr::value(Some(uuid::Uuid::new_v4())),
                    )
                    .filter(external_services::Column::Id.eq(service_id))
                    .exec(&txn)
                    .await?;
            }
            // Whole microseconds, as the column stores it.
            let marked_at = Utc::now().trunc_subsecs(6);
            service_members::Entity::update_many()
                .col_expr(
                    service_members::Column::Status,
                    sea_orm::sea_query::Expr::value(MEMBER_REMOVING_STATUS),
                )
                .col_expr(
                    service_members::Column::UpdatedAt,
                    sea_orm::sea_query::Expr::value(marked_at),
                )
                .filter(service_members::Column::Id.eq(member.id))
                .exec(&txn)
                .await?;
            Ok(HeldRemoval {
                standing: fresh_standing,
                monitor_readable,
                already_admitted,
                status_before,
                marked_at,
            })
        }
        .await;
        match held {
            Ok(held) => {
                txn.commit().await?;
                Ok(held)
            }
            Err(error) => Err(rollback_before_error(txn, error).await),
        }
    }

    /// Remove a single member from a running cluster.
    ///
    /// Safety guarantees (this function refuses to proceed unless they hold):
    ///   * The member must belong to the named service.
    ///   * The member must not be the `monitor` (singleton — would orphan
    ///     every data node).
    ///   * The member must not be the current `primary` (caller must
    ///     trigger a failover via pg_auto_failover first; we never
    ///     forcibly demote a writable primary).
    ///   * The failover monitor must answer, unless the member's node is
    ///     lost: only the monitor knows which member is the primary.
    ///   * The remaining data members (excluding the monitor) must still
    ///     have at least 2 entries — anything fewer drops below quorum
    ///     and the cluster loses HA.
    ///
    /// Steps:
    ///   1. Drop the member from the monitor (`pg_autoctl drop node`). One
    ///      left registered is asked to take part in failovers and never
    ///      answers, which deadlocks them.
    ///   2. Remove the container and its data volume (local Docker or
    ///      remote agent), only once the monitor is known to have dropped
    ///      the member. Until then its data stays, and the member stays
    ///      `removing`: remove it again to finish.
    ///   3. Delete the `service_members` row.
    ///   4. Drop the Tier-2 DNS A record for the member (best-effort).
    ///   5. Reconciler will refresh role records on its next tick.
    pub async fn remove_cluster_member(
        &self,
        service_id: i32,
        member_id: i32,
    ) -> Result<ClusterMemberRemoval, ExternalServiceError> {
        self.remove_cluster_member_scoped(service_id, member_id, None)
            .await
    }

    /// [`Self::remove_cluster_member`]. With `only_on_lost_node`, the
    /// removal of a node gone for good retiring its members (F-node-8): the
    /// member is removed only while it is on that node and the node is lost
    /// by a fresh read taken right before the member's monitor drop and row
    /// deletion. A node that came back keeps its member, which is refused
    /// with [`ExternalServiceError::DataSafetyRefusal`] and left untouched.
    ///
    /// Runs on a task of its own, to its end, also when the caller goes away: a
    /// request whose client disconnects is dropped where it waits. Between the
    /// member's mark and a refusal's take-back that would leave it `removing`,
    /// and it would be deleted later without anyone asking again.
    pub(super) async fn remove_cluster_member_scoped(
        &self,
        service_id: i32,
        member_id: i32,
        only_on_lost_node: Option<i32>,
    ) -> Result<ClusterMemberRemoval, ExternalServiceError> {
        let manager = self.clone();
        let removal = async move {
            manager
                .remove_cluster_member_to_its_end(service_id, member_id, only_on_lost_node)
                .await
        };
        match tokio::spawn(tracing::Instrument::in_current_span(removal)).await {
            Ok(removed) => removed,
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            // Only when the runtime is shutting down.
            Err(error) => Err(ExternalServiceError::InternalError {
                reason: format!(
                    "The removal of member {member_id} of cluster service {service_id} was cut \
                     off, because the server is shutting down: {error}"
                ),
            }),
        }
    }

    /// [`Self::remove_cluster_member_scoped`], which runs it.
    async fn remove_cluster_member_to_its_end(
        &self,
        service_id: i32,
        member_id: i32,
        only_on_lost_node: Option<i32>,
    ) -> Result<ClusterMemberRemoval, ExternalServiceError> {
        info!(service_id, member_id, "Removing cluster member");

        let service = self.get_service(service_id).await?;

        if service.topology != "cluster" {
            return Err(ExternalServiceError::ParameterValidationFailed {
                service_id,
                reason: "remove_cluster_member is only valid for cluster topology services"
                    .to_string(),
            });
        }

        let member = service_members::Entity::find_by_id(member_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(ExternalServiceError::ClusterMemberNotFound {
                service_id,
                member_id,
            })?;

        if member.service_id != service_id {
            return Err(ExternalServiceError::ParameterValidationFailed {
                service_id,
                reason: format!(
                    "Member {} does not belong to service {} (it belongs to service {})",
                    member_id, service_id, member.service_id
                ),
            });
        }

        if is_role_monitor(&member.role) {
            return Err(ExternalServiceError::ParameterValidationFailed {
                service_id,
                reason: "Cannot remove the monitor — it is required for cluster operation"
                    .to_string(),
            });
        }
        // A member still `creating` has a provisioning task that has not yet
        // recorded its container. Deleting the row now would let that task
        // create the container afterwards, untracked by anything (#1385).
        // The task reaches `running` or `failed` on its own, and a control
        // plane restart moves an abandoned `creating` row to `failed`, so
        // this never blocks removal for good.
        if member.status == "creating" {
            return Err(ExternalServiceError::ClusterMemberProvisioning {
                service_id,
                action: "remove a member from",
                container_name: member.container_name.clone(),
                status: format!(
                    "creating, step '{}'",
                    member.provisioning_step.as_deref().unwrap_or("unknown")
                ),
            });
        }
        // One removal of a member at a time, to its end, and none beside a
        // Retry of its cluster. Either could otherwise still be deleting by
        // container name once a new member has taken the name.
        let _removing = MemberRemovalClaim::try_new(
            &self.cluster_work,
            service_id,
            RemovalOf::Member(member_id),
        )
        .map_err(|conflict| conflict.refusing_removal(&member))?;
        // Block removal of whichever node pg_auto_failover *currently*
        // calls primary, regardless of what `service_members.role` says
        // (which is now always `replica` for data members — see the
        // initialize_cluster comment). A former primary on a lost node that
        // the monitor has replaced is not blocked (see
        // `primary_member_from_health`), nor one on a lost node that the
        // monitor still waits on, with no other writer yet (F-ha-11): its
        // removal is what lets the others elect one. If the monitor is
        // unreachable, the stored role still refuses a `primary`, and the
        // hold below refuses any member whose node is not lost.
        let health = self.cluster_health(&service).await;
        // The members' nodes that are offline, judged now, not by the
        // members' `unreachable` marks, which lag a returning node by up to
        // one health tick. Nothing on such a node can be reached, so the
        // member's container is recorded as orphaned instead.
        let all_members = service_members::Entity::find()
            .filter(service_members::Column::ServiceId.eq(service_id))
            .all(self.db.as_ref())
            .await?;
        let standings = self.cluster_standings(&all_members, &health).await?;
        // The target's own standing from its node read now, after the
        // others': one row decides both whether it is lost and whether its
        // container can be reached, so a worker recovering meanwhile is
        // contacted and its member judged as it is now.
        let (lost_node, node_failed_over) = self.member_node_state(&member).await?;
        let standing = super::lost_members::standing_of(&member, node_failed_over, &health);
        if standing.live_primary {
            return Err(ExternalServiceError::ParameterValidationFailed {
                service_id,
                reason: "Cannot remove the current primary. \
                         Trigger a failover first (pg_autoctl perform failover) \
                         so a replica is promoted, then remove this node once it has \
                         been demoted to a replica or has gone offline."
                    .to_string(),
            });
        }

        // Retiring a removed node's members (F-node-8) acts only while the
        // member is still on that node and the node is lost by the fresh
        // read just above, taken right before the removal is admitted: a
        // worker that came back keeps its member, untouched. Once admitted,
        // a removal finishes even if the node returns meanwhile; its node
        // is read again before the container step, so a returning node's
        // container is removed rather than left running without a row.
        if let Some(retiring_node) = only_on_lost_node {
            if member.node_id != Some(retiring_node) || lost_node.is_none() {
                return Err(ExternalServiceError::DataSafetyRefusal {
                    service_id,
                    name: service.name.clone(),
                    reason: format!(
                        "member '{}' (id {member_id}) was kept: node {retiring_node} is \
                         reachable again, or not yet marked lost, so its members are not \
                         retired. Remove the node normally once it is drained, or retry the \
                         forced removal if the host is really gone",
                        member.container_name
                    ),
                });
            }
        }
        // A lost member protects nothing, so it may go with one data member
        // left once the monitor confirms another member is the primary, or
        // once the monitor answered at all: dropping its registration is
        // then what lets the remaining members elect one (F-ha-11). With
        // the monitor unreadable the stored role (`replica` for every data
        // member) cannot tell, and the lost member may be the last primary.
        // Members that protect nothing (lost, or no longer listed by the
        // monitor) do not count for the others either. The hold checks all
        // of it under the lock, against the rows as they are then.
        let quorum = removal_quorum(&member, standing, &standings, &all_members, &health);

        // Mark the member as being removed, unless a Stop, Start or member
        // restart holds the cluster: the health monitor's restart re-reads
        // each member's row under its claim and starts only `exited` ones,
        // so a container this removal fails to delete is never started
        // again by name after its row is gone. The quorum check runs under
        // the same lock, so concurrent removals cannot both pass it.
        // The hold confirms the quorum and the member's own standing from a
        // monitor read taken under its lock; what follows acts on that.
        let held = self
            .hold_member_for_removal(service_id, &member, QuorumSource::Confirm(&quorum))
            .await?;
        let standing = held.standing.unwrap_or(standing);
        // Whether the monitor answered, as the locked read found it.
        let monitor_readable = held
            .monitor_readable
            .unwrap_or(health.monitor_error.is_none());

        self.carry_out_removal(&service, &member, &held, standing.lost, monitor_readable)
            .await
    }

    /// Remove `member`, admitted by [`Self::hold_member_for_removal`], to the
    /// end: its registration, then its container and data, then its row.
    /// `lost` and `monitor_readable` as the hold found them.
    pub(super) async fn carry_out_removal(
        &self,
        service: &external_services::Model,
        member: &service_members::Model,
        held: &HeldRemoval,
        lost: bool,
        monitor_readable: bool,
    ) -> Result<ClusterMemberRemoval, ExternalServiceError> {
        let (service_id, member_id) = (service.id, member.id);
        let (removal, container) = self
            .clear_admitted_member(service, member, held, lost, monitor_readable)
            .await?;

        // 3. Delete the service_members row, unless its container is still
        //    there on a worker that refused or did not answer: that keeps
        //    the member as being removed, for a retry. A container on a lost
        //    node is recorded on its own (`orphaned_service_containers`) in
        //    the same transaction as the row's delete, and removed when the
        //    node comes back (`remove_orphaned_containers_on_recovered_nodes`):
        //    the member is finished, so the dead node can be deleted.
        let incomplete = match &container {
            MemberContainer::Gone
            | MemberContainer::VolumeLeft(_)
            | MemberContainer::NoLocalDaemon => {
                service_members::Entity::delete_by_id(member_id)
                    .exec(self.db.as_ref())
                    .await?;
                None
            }
            MemberContainer::Orphaned => {
                let container_id = member.container_id.as_deref();
                self.delete_member_recording_its_container(member, container_id)
                    .await?;
                None
            }
            MemberContainer::VolumesNotReported => {
                let gone = Some(temps_service_protocol::removal::GONE_CONTAINER_ID);
                self.delete_member_recording_its_container(member, gone)
                    .await?;
                None
            }
            MemberContainer::Kept(reason) => Some(reason.clone()),
        };

        // 4. Drop the Tier-2 DNS record (best-effort — same policy as
        //    delete_service: a stuck DNS plane shouldn't block removal).
        if let Err(e) = self
            .dns_registry
            .delete_by_owner(
                temps_dns::InternalOwnerKind::ServiceMember,
                member_id as i64,
            )
            .await
        {
            warn!(
                service_id,
                member_id,
                error = %e,
                "Failed to drop DNS records for removed cluster member"
            );
        }

        if let Some(reason) = incomplete {
            return Err(ExternalServiceError::ClusterMemberRemovalIncomplete {
                service_id,
                member_id,
                container_name: member.container_name.clone(),
                reason,
            });
        }
        info!(
            service_id,
            member_id,
            role = %member.role,
            ordinal = member.ordinal,
            orphaned = removal.orphaned_container.is_some(),
            "Cluster member removed; reconciler will refresh role records on next tick"
        );
        self.warn_linked_apps_holding_member_addresses(service_id, "member removed")
            .await;

        Ok(removal)
    }

    /// The steps of [`Self::carry_out_removal`] that act on the member under
    /// its name: its registration, then its container and data. `Err` when its
    /// row must stay.
    ///
    /// They end [`MEMBER_REMOVAL_LIMIT`] after the member was marked, wherever
    /// they are then: whoever finds a mark older than that knows its removal
    /// does nothing under the name any more ([`removal_may_still_run`]). A
    /// removal ended here stays `removing`, and is finished by a retry like any
    /// other. What follows goes by the member's id and is never cut short, nor is
    /// giving a member back the status it had when its removal was refused.
    async fn clear_admitted_member(
        &self,
        service: &external_services::Model,
        member: &service_members::Model,
        held: &HeldRemoval,
        lost: bool,
        monitor_readable: bool,
    ) -> Result<(ClusterMemberRemoval, MemberContainer), ExternalServiceError> {
        let out_of_time = || ExternalServiceError::ClusterMemberRemovalIncomplete {
            service_id: service.id,
            member_id: member.id,
            container_name: member.container_name.clone(),
            reason: format!(
                "it did not end within {} seconds",
                MEMBER_REMOVAL_LIMIT.num_seconds()
            ),
        };
        let left = (held.marked_at + MEMBER_REMOVAL_LIMIT - Utc::now())
            .to_std()
            .map_err(|_| out_of_time())?;
        let clearing = self.drop_and_clear_member(service, member, held, lost, monitor_readable);
        match tokio::time::timeout(left, clearing).await {
            Ok(Ok(cleared)) => Ok(cleared),
            Ok(Err(RemovalStopped::NothingChanged(refused))) => {
                self.release_refused_removal(member, held, &refused).await?;
                Err(refused)
            }
            Ok(Err(RemovalStopped::StaysMarked(error))) => Err(error),
            Err(_) => Err(out_of_time()),
        }
    }

    /// [`Self::clear_admitted_member`], without its limit.
    async fn drop_and_clear_member(
        &self,
        service: &external_services::Model,
        member: &service_members::Model,
        held: &HeldRemoval,
        lost: bool,
        monitor_readable: bool,
    ) -> Result<(ClusterMemberRemoval, MemberContainer), RemovalStopped> {
        let (service_id, member_id) = (service.id, member.id);
        // 1. Drop the node from pg_auto_failover *first*. If we delete the
        //    container before this, pg_autoctl on the monitor will treat
        //    the node as unreachable but still expect it to participate
        //    in quorum (e.g. report_lsn during a later failover), wedging
        //    the FSM. It is also what allows the data to be deleted: a
        //    member the monitor may still list keeps its data, whatever
        //    went wrong (see `removal_drop`).
        //
        // The pg_autoctl node name is the docker container name (set in
        // `PostgresClusterService::container_params`), so the monitor's
        // identifier matches what `service_members.container_name` holds
        // exactly. Older clusters that registered as `node-{ordinal}`
        // need the legacy name for backwards compatibility — try the
        // container name first, fall back to `node-N`.
        // A lost member cannot confirm a drop, which a plain drop waits
        // for and then leaves it listed: it is dropped with `--force`.
        let first_mode = if lost {
            MonitorDrop::Force
        } else {
            MonitorDrop::Graceful
        };
        let first_drop = self
            .drop_admitted_member(service, member, first_mode, held)
            .await?;

        // 2. The member's data goes only once the monitor is known to have
        //    dropped it. Its node is read again, whatever the earlier read
        //    found: the hold and a graceful drop may have waited a while,
        //    and a node back meanwhile has its container removed rather
        //    than recorded as orphaned, while one lost meanwhile is not
        //    contacted.
        let (lost_node, _) = self.member_node_state(member).await?;
        let dropped = match first_drop {
            Ok(dropped) => Ok(dropped),
            Err(failure) => {
                let steps = MemberDrop::of_member(self, service, member);
                let force = match first_mode {
                    MonitorDrop::Graceful if monitor_readable => ForcedDrop::allowed(&lost_node),
                    _ => ForcedDrop::Never,
                };
                confirm_failed_drop(&steps, force, failure).await
            }
        };
        let on_lost_node = lost_node.is_some();
        let volume_left = |container: &MemberContainer| ClusterMemberRemoval {
            kept_volume: match container {
                MemberContainer::VolumeLeft(volume) => Some(volume.clone()),
                _ => None,
            },
            ..Default::default()
        };
        let (mut removal, container) = match (&dropped, lost_node) {
            (_, Some(lost)) => {
                let name = MemberName::from(member);
                match self.others_name_on_same_node(name).await {
                    // It has none there to come back for.
                    Ok(Some(_)) => {
                        let container = name
                            .volume_without_container()
                            .map_or(MemberContainer::Gone, MemberContainer::VolumeLeft);
                        (volume_left(&container), container)
                    }
                    Ok(None) => self.leave_container_on_lost_node(member, lost),
                    Err(error) => (
                        ClusterMemberRemoval::default(),
                        MemberContainer::Kept(error.to_string()),
                    ),
                }
            }
            (Ok(dropped), None) => {
                let container = self.remove_member_container(member, dropped).await;
                (volume_left(&container), container)
            }
            (Err(_), None) if member.node_id.is_none() && self.docker.get().is_none() => (
                ClusterMemberRemoval::default(),
                MemberContainer::NoLocalDaemon,
            ),
            (Err(failure), None) => (
                ClusterMemberRemoval::default(),
                MemberContainer::Kept(failure.to_string()),
            ),
        };

        // While a monitor that answered still lists the member, its row
        // stays (`removing`) so a retried removal finishes the drop: deleting
        // it would leave a registration Temps no longer tracks, which the
        // other members may wait on in a failover. With the monitor down
        // from the start and the container out of reach, only the row goes:
        // the container's data waits for the monitor's answer
        // (`remove_orphaned_container`).
        // Whether this retries an admitted removal comes from the row read
        // under the lock: two requests may both have read the member before
        // either marked it.
        if let Some(reason) = removal_not_confirmed(
            &dropped,
            on_lost_node,
            monitor_readable,
            held.already_admitted,
        ) {
            warn!(
                service_id,
                member_id,
                container = %member.container_name,
                reason = %reason,
                "The pg_auto_failover monitor has not confirmed dropping the member; keeping \
                 its data, and the member as being removed, so a retry can finish"
            );
            return Err(ExternalServiceError::ClusterMemberRemovalIncomplete {
                service_id,
                member_id,
                container_name: member.container_name.clone(),
                reason: format!(
                    "the failover monitor has not confirmed that it dropped the member, so its \
                     data was not deleted ({reason})"
                ),
            }
            .into());
        }
        if let Err(failure) = &dropped {
            warn!(
                service_id,
                member_id,
                container = %member.container_name,
                error = %failure,
                "Failed to drop node from pg_auto_failover monitor, which could not be read; \
                 the cluster may need a manual `pg_autoctl drop node --force` after cleanup"
            );
        }
        removal.monitor_drop_error = dropped.as_ref().err().map(ToString::to_string);
        Ok((removal, container))
    }

    /// Run `pg_autoctl drop node --name <node_name>` inside the cluster's
    /// monitor container, with `--force` for [`MonitorDrop::Force`] (a
    /// member that cannot confirm the drop: its container or host is gone).
    /// `Ok(())` when the node was dropped or the monitor does not list it;
    /// an error (monitor missing, exec failed, the drop refused) for the
    /// caller to log loudly. The monitor row is the source of truth for
    /// pg_auto_failover; leaving an orphan there blocks FSM transitions.
    pub(super) async fn drop_node_from_monitor(
        &self,
        service_id: i32,
        node_name: &str,
        mode: MonitorDrop,
    ) -> Result<(), ExternalServiceError> {
        self.drop_node_from_monitor_reporting(service_id, node_name, mode, None)
            .await
            .map(|_| ())
    }

    /// The id of container `name` on this server.
    pub(super) async fn local_container_id(
        &self,
        name: &str,
    ) -> Result<String, ExternalServiceError> {
        let failed = |reason: String| ExternalServiceError::InternalError { reason };
        self.require_docker()?
            .inspect_container(
                name,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
            .map_err(|e| failed(format!("Could not look up container '{name}': {e}")))?
            .id
            .ok_or_else(|| failed(format!("Docker gave no id for container '{name}'")))
    }

    /// [`Self::drop_node_from_monitor`], saying whether the monitor listed
    /// `node_name` at all. For the member of an `orphan`, refused once another
    /// member holds its name.
    ///
    /// The drop goes to the monitor's container as it was found right before, by
    /// its ID. On a worker it may arrive after the removal gave up on it, when a
    /// Retry has rebuilt the monitor under the same container name with a new
    /// member under the dropped one's: that one is never asked. Nor is the one a
    /// restore creates on this server, whose rows are looked up in between. Only
    /// a plain drop on this server goes by name: its command is started by this
    /// very call, or not at all.
    pub(super) async fn drop_node_from_monitor_reporting(
        &self,
        service_id: i32,
        node_name: &str,
        mode: MonitorDrop,
        orphan: Option<&orphaned_service_containers::Model>,
    ) -> Result<MonitorDropOutcome, ExternalServiceError> {
        let monitor = service_members::Entity::find()
            .filter(service_members::Column::ServiceId.eq(service_id))
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .find(|m| is_role_monitor(&m.role))
            .ok_or_else(|| ExternalServiceError::InternalError {
                reason: format!(
                    "Cluster service {} has no monitor member; cannot drop node {} from pg_auto_failover",
                    service_id, node_name
                ),
            })?;

        if let Some(node_id) = monitor.node_id {
            if let Some(lost) = self.lost_node(node_id).await? {
                return Err(ExternalServiceError::InternalError {
                    reason: format!(
                        "Cannot drop node {} from the pg_auto_failover monitor of service {}: \
                         the monitor runs on node '{}' (id {}), which is offline",
                        node_name, service_id, lost.node_name, node_id
                    ),
                });
            }
        }
        let operation = ServiceOperation::DropClusterNode {
            node_name: node_name.to_string(),
            force: mode == MonitorDrop::Force,
        };
        let ran = match (orphan, monitor.node_id) {
            (None, None) => {
                self.run_service_operation(None, &monitor.container_name, &operation)
                    .await
            }
            _ => {
                self.run_operation_in_the_container_found(
                    monitor.node_id,
                    &monitor.container_name,
                    &operation,
                    self.orphans_name_is_free(orphan),
                )
                .await
            }
        };
        let (exit_code, stdout, stderr) = ran.map_err(|error| match monitor.node_id {
            Some(node_id) if !error.answered_without_running() => {
                ExternalServiceError::InternalError {
                    reason: format!(
                        "Failed to drop node {node_name} via monitor on node {node_id}: {error}"
                    ),
                }
            }
            _ => error,
        })?;

        if exit_code != 0 {
            // Common benign cases: node already dropped, name not found.
            // pg_autoctl writes the actual reason to stderr.
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            let detail = detail.trim();
            if drop_output_says_absent(node_name, detail) {
                debug!(
                    service_id,
                    node_name, "pg_autoctl drop node reported the node was already absent"
                );
                return Ok(MonitorDropOutcome::Absent);
            }
            return Err(ExternalServiceError::InternalError {
                reason: format!(
                    "pg_autoctl drop node {} failed (exit {}): {}",
                    node_name, exit_code, detail
                ),
            });
        }

        info!(
            service_id,
            node_name,
            forced = mode == MonitorDrop::Force,
            "Dropped node from pg_auto_failover monitor"
        );
        Ok(MonitorDropOutcome::Dropped)
    }
}

/// How long removing a member's container on its worker may take. A
/// worker that stopped answering, not yet marked lost, would otherwise
/// hold the removal request for the HTTP client's full timeout.
pub(super) const MEMBER_CONTAINER_REMOVAL_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(30);

/// How long a removal may act on its member, counted from when it marked it.
/// Its steps are bounded each on their own and take less than this together.
const MEMBER_REMOVAL_LIMIT: chrono::Duration = chrono::Duration::minutes(4);

/// How long after a member was marked its removal may still run: its limit, and
/// a margin for a step Docker was asked for right before it and for clocks that
/// differ between processes.
pub(super) const MEMBER_REMOVAL_SETTLED_AFTER: chrono::Duration = chrono::Duration::minutes(5);

/// Whether a removal of `member` may still be running at `now`, in this process
/// or another. A member stays `removing` when its removal stopped part way, so
/// only a recent mark says that it may: a removal ends
/// [`MEMBER_REMOVAL_LIMIT`] after its mark.
pub(super) fn removal_may_still_run(
    member: &service_members::Model,
    now: chrono::DateTime<Utc>,
) -> bool {
    member.status == MEMBER_REMOVING_STATUS
        && now - member.updated_at < MEMBER_REMOVAL_SETTLED_AFTER
}

/// How long a removal's graceful monitor drop may take, under both of the
/// member's names. A graceful drop waits for the member to confirm, which a
/// member on a silent worker never does; the removal then keeps it as
/// being removed for a retry, or forces the drop once nothing can confirm.
pub(super) const MEMBER_GRACEFUL_DROP_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(20);

/// `fut`, or a timeout error naming `what` once `limit` has passed.
pub(super) async fn within<T, F>(
    limit: std::time::Duration,
    what: &str,
    fut: F,
) -> Result<T, MemberStepError>
where
    F: std::future::Future<Output = Result<T, MemberStepError>>,
{
    tokio::time::timeout(limit, fut).await.unwrap_or_else(|_| {
        Err(MemberStepError::TimedOut {
            step: what.to_string(),
            seconds: limit.as_secs(),
        })
    })
}

/// The container names a new member of cluster `service_id` must not take: a
/// removed member's container still has them on a lost node, or may have. A
/// record without a service may be this one's too: an in-place restore
/// released it, or it is from a deleted cluster of the same name.
async fn reserved_member_names<C: sea_orm::ConnectionTrait>(
    conn: &C,
    service_id: i32,
) -> Result<HashSet<String>, ExternalServiceError> {
    Ok(reserved_member_containers(conn, service_id)
        .await?
        .into_iter()
        .map(|(_, container_name)| container_name)
        .collect())
}

/// [`reserved_member_names`], each with the node its container is on.
pub(super) async fn reserved_member_containers<C: sea_orm::ConnectionTrait>(
    conn: &C,
    service_id: i32,
) -> Result<Vec<(i32, String)>, ExternalServiceError> {
    Ok(orphaned_service_containers::Entity::find()
        .filter(
            orphaned_service_containers::Column::ServiceId
                .eq(service_id)
                .or(orphaned_service_containers::Column::ServiceId.is_null()),
        )
        .all(conn)
        .await?
        .into_iter()
        .map(|orphan| (orphan.node_id, orphan.container_name))
        .collect())
}

/// The numbers of `members`, in their order, in a cluster built from scratch: 0
/// for the monitor, wherever it is listed, and for each data member the lowest
/// from 1 that no earlier one has and that is not `taken` on its node. The
/// monitor listens on the first port of the cluster's block, which would be the
/// port of data member 0.
pub(super) fn cluster_ordinals(
    members: &[ClusterMemberRequest],
    taken: impl Fn(Option<i32>, i32) -> bool,
) -> Vec<i32> {
    let mut used = HashSet::new();
    members
        .iter()
        .map(|member| {
            if is_role_monitor(&member.role) {
                return 0;
            }
            let ordinal = (1..)
                .find(|ordinal| !used.contains(ordinal) && !taken(member.node_id, *ordinal))
                .unwrap_or(i32::MAX);
            used.insert(ordinal);
            ordinal
        })
        .collect()
}

/// Refuse a monitor among `members` of cluster `service_name` on a node where the
/// container an earlier cluster left under its name, one of `reserved`, is still
/// to be removed. The monitor has one name whatever its number, so that is only
/// avoided on another node.
pub(super) fn refuse_reserved_monitor(
    service_id: i32,
    service_name: &str,
    members: &[ClusterMemberRequest],
    reserved: &[(i32, String)],
) -> Result<(), ExternalServiceError> {
    for (monitor, node_id) in planned_monitors(service_name, members) {
        let Some(node_id) = node_id else { continue };
        if reserved
            .iter()
            .any(|(node, container)| *node == node_id && *container == monitor)
        {
            return Err(monitor_still_reserved(service_id, &monitor, node_id));
        }
    }
    Ok(())
}

/// The error for a `monitor` of cluster `service_id` on `node_id`, where what an
/// earlier cluster left under its name is still to be removed.
pub(super) fn monitor_still_reserved(
    service_id: i32,
    monitor: &str,
    node_id: i32,
) -> ExternalServiceError {
    ExternalServiceError::ParameterValidationFailed {
        service_id,
        reason: format!(
            "the monitor cannot go to node {node_id}: container '{monitor}' of an earlier \
             cluster, or its data, is still to be removed there. That happens by itself \
             within minutes of the node being back with an up-to-date agent; until then \
             place the monitor on another node"
        ),
    }
}

/// Whether container `name`, of a cluster that is gone, is still to be removed
/// from `node_id`.
pub(super) async fn left_by_a_gone_cluster<C: sea_orm::ConnectionTrait>(
    conn: &C,
    node_id: i32,
    name: &str,
) -> Result<bool, ExternalServiceError> {
    let left = orphaned_service_containers::Entity::find()
        .filter(orphaned_service_containers::Column::ServiceId.is_null())
        .filter(orphaned_service_containers::Column::NodeId.eq(node_id))
        .filter(orphaned_service_containers::Column::ContainerName.eq(name))
        .one(conn)
        .await?;
    Ok(left.is_some())
}

/// For an error: which names `taken` by something else are left out, if any.
fn names_in_use(taken: &HashSet<PlannedContainer>) -> String {
    if taken.is_empty() {
        return String::new();
    }
    let mut names: Vec<&str> = taken.iter().map(|(name, _)| name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    format!(
        " A container or a data volume (`<name>_data`) that is already there has the name of {}; \
         remove it if nothing needs it",
        names.join(", ")
    )
}

/// The lowest ordinal (≥ 1; 0 is the monitor's) that no member holds and
/// whose container name, `name_of(ordinal)`, no pending orphaned-container
/// cleanup has reserved.
fn lowest_free_ordinal(
    used: &std::collections::BTreeSet<i32>,
    reserved_names: &HashSet<String>,
    name_of: impl Fn(i32) -> String,
) -> i32 {
    let mut ordinal: i32 = 1;
    while used.contains(&ordinal) || reserved_names.contains(&name_of(ordinal)) {
        ordinal += 1;
    }
    ordinal
}

/// One data member's row as the monitor last recorded it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MonitorView<'a> {
    pub reported_state: &'a str,
    /// 1 good, 0 failing, -1 not checked yet.
    pub health: i32,
    pub seconds_since_report: i64,
}

/// A keeper that has not reported for this long is not trusted to still be
/// in the state it last reported; the primary selection
/// (`healthy_writable_primary_nodename`) uses the same bound.
const KEEPER_SILENT_AFTER_SECS: i64 = 30;

/// The `live_state` the API reports for a data member (F-ui-4): `lost` on a
/// node Temps has given up (unless the monitor hears it serving writes), `unreachable` while the monitor's health checks
/// of it fail or its keeper has gone silent (a dead primary keeps reporting
/// `primary` there), otherwise the state the monitor last heard, and `None`
/// when the monitor does not list it (or could not be read).
pub(crate) fn live_member_state(
    node_lost: bool,
    monitor: Option<MonitorView<'_>>,
) -> Option<String> {
    // A member the monitor hears, healthy, is reported as what it is even
    // on a node marked lost: its worker's agent may only have stopped
    // reporting.
    let serving = monitor.as_ref().is_some_and(|row| {
        crate::services::cluster_state::monitor_vouches(row.health, row.seconds_since_report)
    });
    if crate::services::cluster_state::lost_with_its_node(node_lost, serving) {
        return Some(MEMBER_LIVE_STATE_LOST.to_string());
    }
    let row = monitor?;
    Some(
        if row.health == 0 || row.seconds_since_report >= KEEPER_SILENT_AFTER_SECS {
            MEMBER_LIVE_STATE_UNREACHABLE.to_string()
        } else {
            row.reported_state.to_string()
        },
    )
}

/// `live_state` of a member lost with its node.
pub const MEMBER_LIVE_STATE_LOST: &str = "lost";
/// `live_state` of a member the monitor's health checks cannot reach.
pub const MEMBER_LIVE_STATE_UNREACHABLE: &str = "unreachable";

/// Lets the metrics scraper reach HA clusters: `temps-metrics` cannot depend
/// on this crate, so the capability is injected at startup.
#[async_trait::async_trait]
impl temps_metrics::ClusterPrimaryConnector for ExternalServiceManager {
    async fn connect_cluster_primary(
        &self,
        service_id: i32,
    ) -> Result<temps_metrics::ClusterPrimaryConnection, temps_metrics::MetricsError> {
        self.connect_cluster_primary_client(service_id)
            .await
            .map(|(client, member)| temps_metrics::ClusterPrimaryConnection { client, member })
            .map_err(|e| temps_metrics::MetricsError::CollectorConnectionFailed {
                source_id: service_id,
                engine: "postgres".to_string(),
                reason: e.to_string(),
            })
    }
}

/// Waits between tries of a short, operator-triggered exec in a member
/// whose node answered [`ExternalServiceError::NodeBusy`]: 7.5 s in all.
pub(super) const MEMBER_EXEC_BUSY_BACKOFF: [std::time::Duration; 4] = [
    std::time::Duration::from_millis(500),
    std::time::Duration::from_secs(1),
    std::time::Duration::from_secs(2),
    std::time::Duration::from_secs(4),
];

/// Run `attempt`, and again after each wait of `backoff` while it answers
/// [`ExternalServiceError::NodeBusy`] (the node ran nothing). Any other
/// outcome is returned at once; `NodeBusy` once the waits are used up.
pub(super) async fn retry_node_busy<T, F, Fut>(
    backoff: &[std::time::Duration],
    mut attempt: F,
) -> Result<T, ExternalServiceError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, ExternalServiceError>>,
{
    let mut waits = backoff.iter();
    loop {
        match attempt().await {
            Err(ExternalServiceError::NodeBusy {
                node,
                route,
                detail,
            }) => match waits.next() {
                Some(wait) => {
                    warn!(
                        node = %node,
                        route = %route,
                        detail = %detail,
                        retry_in_ms = wait.as_millis() as u64,
                        "Node is busy and ran nothing; retrying"
                    );
                    tokio::time::sleep(*wait).await;
                }
                None => {
                    return Err(ExternalServiceError::NodeBusy {
                        node,
                        route,
                        detail,
                    })
                }
            },
            other => return other,
        }
    }
}

/// Every name the pg_auto_failover monitor may know `member` by: its
/// container name, and `node-{ordinal}`, which clusters created before
/// members were named after their containers registered.
pub(super) fn monitor_names(member: &service_members::Model) -> [String; 2] {
    [
        member.container_name.clone(),
        format!("node-{}", member.ordinal),
    ]
}

mod removal_drop;
mod removal_quorum;
mod step_error;
pub(super) use removal_drop::*;
pub(super) use removal_quorum::*;
pub(super) use step_error::MemberStepError;

#[cfg(test)]
mod tests;
