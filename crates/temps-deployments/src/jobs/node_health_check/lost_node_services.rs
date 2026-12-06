// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Managed services on a failed-over node.
//!
//! When a node is failed over, its standalone services are marked
//! `unavailable` and its cluster members `unreachable`
//! ([`ExternalServiceManager::mark_services_on_lost_node`]), and an alarm
//! names each one and the node. Once the node sends heartbeats again they are
//! put back to `running`; a standalone service's alarm closes on its first
//! healthy probe after that, and stays open if it did not come back.
//!
//! - A standalone service raises `external_service_down` scoped to the
//!   service (and its first linked project, as the health monitor does), so
//!   it shows on the service and closes like any other down alarm.
//! - A cluster member raises a warning `node_failover` alarm for its node,
//!   pointing at the cluster's health for whether another member took over.
//!   The alarm closes with the node's outage, whether the node returns or is
//!   removed.

use std::sync::Arc;
use temps_entities::alarms;
use temps_monitoring::alarm_service::{AlarmService, AlarmSeverity, AlarmType, FireAlarmRequest};
use temps_providers::{ExternalServiceManager, ServiceOnLostNode, LOST_NODE_ALARM_REASON};

/// The alarms raised for the services in `lost` on the lost node
/// `node_id`: one per standalone service, and one per cluster naming every
/// member it has on the node. Alarms of one cluster's members would share a
/// cooldown scope (type, service and node), so separate ones would suppress
/// each other.
pub(super) fn lost_service_alarms(
    node_id: i32,
    node_name: &str,
    lost: &[ServiceOnLostNode],
) -> Vec<FireAlarmRequest> {
    let mut alarms = Vec::new();
    let mut clusters: Vec<(&ServiceOnLostNode, Vec<&ServiceOnLostNode>)> = Vec::new();
    for service in lost {
        if service.member_container.is_none() {
            alarms.push(standalone_alarm(node_id, node_name, service));
            continue;
        }
        match clusters
            .iter_mut()
            .find(|(cluster, _)| cluster.service_id == service.service_id)
        {
            Some((_, members)) => members.push(service),
            None => clusters.push((service, vec![service])),
        }
    }
    alarms.extend(
        clusters
            .into_iter()
            .map(|(cluster, members)| members_alarm(node_id, node_name, cluster, &members)),
    );
    alarms
}

fn standalone_alarm(
    node_id: i32,
    node_name: &str,
    service: &ServiceOnLostNode,
) -> FireAlarmRequest {
    FireAlarmRequest {
        project_id: service.project_id,
        environment_id: None,
        deployment_id: None,
        container_id: None,
        service_id: Some(service.service_id),
        alarm_type: AlarmType::ExternalServiceDown,
        severity: AlarmSeverity::Critical,
        title: format!(
            "Service '{}' unavailable: node '{}' is lost",
            service.service_name, node_name
        ),
        message: format!(
            "{} service '{}' (id {}) runs on node '{}' (id {}), which has sent no heartbeat past \
             the failover grace period. Its data cannot be reached, and deploys of the projects \
             linked to it fail with this reason until the node is back. If the node is gone for \
             good: restore the service from a backup onto another node, delete this service \
             together with its project links (unlink=true; the lost node is skipped, and its \
             container and any storage credentials it holds are recorded as orphaned), link the \
             projects to the restored service, then remove the node.",
            service.service_type, service.service_name, service.service_id, node_name, node_id
        ),
        metadata: Some(serde_json::json!({
            "service_id": service.service_id,
            "service_name": service.service_name,
            "service_type": service.service_type,
            "node_id": node_id,
            "node_name": node_name,
            "reason": LOST_NODE_ALARM_REASON,
        })),
    }
}

/// `'a', 'b'`: the containers of `members`, quoted.
fn quoted_containers(members: &[&ServiceOnLostNode]) -> String {
    members
        .iter()
        .filter_map(|member| member.member_container.as_deref())
        .map(|container| format!("'{container}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// What the operator can do about the lost members of one cluster. A data
/// member can be removed once the monitor confirms another primary; the
/// monitor itself is never removed, and while it is lost nothing confirms a
/// primary, so the way out is the node or a restore.
fn members_guidance(members: &[&ServiceOnLostNode]) -> String {
    let (monitor, data): (Vec<&ServiceOnLostNode>, Vec<&ServiceOnLostNode>) =
        members.iter().partition(|member| member.member_is_monitor);
    let mut guidance = String::from(
        "Check the cluster's health to see whether pg_auto_failover promoted another member and \
         the cluster is still serving.",
    );
    if !monitor.is_empty() {
        guidance.push_str(&format!(
            " The cluster's monitor {} is on this node: a monitor cannot be removed, and without \
             it no failover happens and no member can be removed, so bring the node back or \
             restore the cluster from a backup onto healthy nodes.",
            quoted_containers(&monitor)
        ));
    } else if !data.is_empty() {
        let pronoun = if data.len() == 1 {
            "it"
        } else {
            "each of them"
        };
        guidance.push_str(&format!(
            " If the node is gone for good, remove {pronoun} once the monitor confirms another \
             member as the primary, add replicas on healthy nodes, then remove the node."
        ));
    }
    guidance
}

fn members_alarm(
    node_id: i32,
    node_name: &str,
    cluster: &ServiceOnLostNode,
    members: &[&ServiceOnLostNode],
) -> FireAlarmRequest {
    let named = quoted_containers(members);
    let containers: Vec<&str> = members
        .iter()
        .filter_map(|member| member.member_container.as_deref())
        .collect();
    let (noun, verb) = if members.len() == 1 {
        ("member", "is")
    } else {
        ("members", "are")
    };
    FireAlarmRequest {
        project_id: None,
        environment_id: None,
        deployment_id: None,
        container_id: None,
        service_id: Some(cluster.service_id),
        alarm_type: AlarmType::NodeFailover,
        severity: AlarmSeverity::Warning,
        title: format!(
            "Cluster {noun} {named} of '{}' {verb} unreachable: node '{}' is lost",
            cluster.service_name, node_name
        ),
        message: format!(
            "Cluster {noun} {named} of cluster service '{}' (id {}) {verb} on node '{}' (id {}), \
             which has sent no heartbeat past the failover grace period, so they cannot be \
             reached. {}",
            cluster.service_name,
            cluster.service_id,
            node_name,
            node_id,
            members_guidance(members)
        ),
        metadata: Some(serde_json::json!({
            "node_id": node_id,
            "node_name": node_name,
            "service_name": cluster.service_name,
            "members": containers,
            "reason": LOST_NODE_ALARM_REASON,
        })),
    }
}

/// Whether `open` (open alarms that name a node) already holds `request`,
/// a lost-node alarm for `node_id`, so a retried failover pass raises each
/// one once. Only an alarm raised during this outage counts: one fired
/// before `outage_since` (the node's last heartbeat) belongs to an earlier
/// outage, which a recovery sweep may close at any moment, so this outage
/// raises its own.
pub(super) fn lost_service_alarm_is_open(
    open: &[alarms::Model],
    node_id: i32,
    outage_since: Option<chrono::DateTime<chrono::Utc>>,
    request: &FireAlarmRequest,
) -> bool {
    open.iter().any(|alarm| {
        let Some(metadata) = alarm.metadata.as_ref() else {
            return false;
        };
        outage_since.is_none_or(|since| alarm.fired_at > since)
            && alarm.alarm_type == request.alarm_type.as_str()
            && alarm.service_id == request.service_id
            && metadata.get("reason").and_then(|r| r.as_str()) == Some(LOST_NODE_ALARM_REASON)
            && metadata.get("node_id").and_then(|n| n.as_i64()) == Some(i64::from(node_id))
    })
}

/// Mark the managed services on the failed-over node `node_id` as lost and
/// raise each lost-node alarm that is not open yet. Returns `false` when
/// they could not be marked or an alarm could not be raised, so the node
/// stays unstamped and the next health tick retries. Marking returns the
/// rows already lost as well, so a retry raises exactly the alarms a failed
/// pass missed, and none twice.
pub(super) async fn mark_lost_node_services(
    node_id: i32,
    node_name: &str,
    observed_heartbeat: Option<chrono::DateTime<chrono::Utc>>,
    services: &ExternalServiceManager,
    alarm_service: Option<&Arc<AlarmService>>,
) -> bool {
    let lost = match services
        .mark_services_on_lost_node(node_id, node_name, observed_heartbeat)
        .await
    {
        Ok(lost) => lost,
        Err(e) => {
            tracing::error!(
                node_id,
                node_name,
                "Failover: failed to mark the managed services on the node as lost: {}",
                e
            );
            return false;
        }
    };
    match alarm_service {
        Some(alarm_service) => {
            raise_lost_service_alarms(node_id, node_name, observed_heartbeat, &lost, alarm_service)
                .await
        }
        None => true,
    }
}

/// Raise each alarm for the services in `lost` (on the lost node `node_id`,
/// silent since `outage_since`) that is not open yet for this outage.
/// `false` when one was not recorded, failed or suppressed, so the pass is
/// retried.
pub(super) async fn raise_lost_service_alarms(
    node_id: i32,
    node_name: &str,
    outage_since: Option<chrono::DateTime<chrono::Utc>>,
    lost: &[ServiceOnLostNode],
    alarm_service: &Arc<AlarmService>,
) -> bool {
    if lost.is_empty() {
        return true;
    }
    let mut open = Vec::new();
    for alarm_type in [AlarmType::ExternalServiceDown, AlarmType::NodeFailover] {
        match alarm_service.open_node_alarms(alarm_type).await {
            Ok(alarms) => open.extend(alarms),
            Err(e) => {
                tracing::error!(
                    node_id,
                    node_name,
                    alarm_type = alarm_type.as_str(),
                    "Failover: failed to read the open alarms of lost services; retrying next \
                     health check: {}",
                    e
                );
                return false;
            }
        }
    }
    let mut complete = true;
    for request in lost_service_alarms(node_id, node_name, lost)
        .into_iter()
        .filter(|request| !lost_service_alarm_is_open(&open, node_id, outage_since, request))
    {
        let service_id = request.service_id;
        tracing::warn!(
            node_id,
            node_name,
            service_id = ?service_id,
            title = %request.title,
            "Failover: managed service on the lost node can no longer be reached"
        );
        match alarm_service.fire_alarm(request).await {
            Ok(Some(_)) => {}
            // Suppressed by the cooldown or a silence of another alarm of the
            // same scope (an ordinary down alarm of the service, say): this
            // one was not recorded, so the pass is retried until it is.
            Ok(None) => {
                tracing::warn!(
                    node_id,
                    service_id = ?service_id,
                    "The lost-node service alarm was suppressed by another alarm's cooldown or \
                     silence; retrying next health check"
                );
                complete = false;
            }
            Err(e) => {
                tracing::error!(
                    node_id,
                    service_id = ?service_id,
                    "Failed to fire the lost-node service alarm; retrying next health check: {}",
                    e
                );
                complete = false;
            }
        }
    }
    complete
}

/// Mark the managed services on nodes that were failed over already, before
/// this process started: a version that did not mark them may have stamped
/// the node, and a stamped node is not failed over again, so its services
/// would keep their old state and raise no alarm. A stamped node an operator
/// drained since without it coming back counts too: draining changes its
/// status, not its stamp. Run once
/// per process, without moving any workload; marking returns the rows
/// already lost too, and only missing alarms are raised, so repeating it is
/// harmless. Returns `false` when a node could not be read or reconciled,
/// so the caller runs it again on the next tick.
pub async fn reconcile_failed_over_node_services(
    db: &sea_orm::DatabaseConnection,
    services: &ExternalServiceManager,
    alarm_service: Option<&Arc<AlarmService>>,
) -> bool {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let stamped = match temps_entities::nodes::Entity::find()
        .filter(temps_entities::nodes::Column::Status.is_in(["offline", "draining", "drained"]))
        .filter(temps_entities::nodes::Column::FailoverAt.is_not_null())
        .all(db)
        .await
    {
        Ok(nodes) => nodes,
        Err(e) => {
            tracing::error!(
                "Failed to list the failed-over nodes to reconcile their managed \
                 services; retrying next health check: {}",
                e
            );
            return false;
        }
    };
    let mut complete = true;
    for node in &stamped {
        complete &= mark_lost_node_services(
            node.id,
            &node.name,
            node.last_heartbeat,
            services,
            alarm_service,
        )
        .await;
    }
    complete
}

/// Mark the managed services on `drained` nodes that have stopped sending
/// heartbeats, each health tick. Such a node is never failed over (a drained
/// node is not moved to `offline`), so the failover pass never marks its
/// services, yet it is lost all the same ([`ExternalServiceManager`]'s lost-
/// node rule). Moves no workload. Marking returns the rows already lost
/// too, and only missing alarms are raised, so repeating it each tick is
/// harmless; it reads the silent drained nodes once per tick. Silence is
/// counted from `watching_since` at the earliest, as for the offline check:
/// after the control plane was down, a healthy node's stored heartbeat is
/// old until its next report, so nothing is marked until this process has
/// watched for the whole window. Returns how many nodes it could not mark or
/// alarm on, retried next tick.
pub async fn mark_services_on_silent_drained_nodes(
    db: &sea_orm::DatabaseConnection,
    services: &ExternalServiceManager,
    alarm_service: Option<&Arc<AlarmService>>,
    watching_since: chrono::DateTime<chrono::Utc>,
) -> usize {
    use sea_orm::{ColumnTrait, Condition, EntityTrait, QueryFilter};
    use temps_entities::nodes;
    let silent_since = chrono::Utc::now()
        - chrono::Duration::seconds(temps_providers::LOST_NODE_RECOVERY_HEARTBEAT_SECS);
    if watching_since >= silent_since {
        tracing::debug!(
            watching_since = %watching_since,
            "Within the heartbeat window of the control plane starting to watch; not marking \
             the services of any silent drained node yet"
        );
        return 0;
    }
    let silent = match nodes::Entity::find()
        .filter(nodes::Column::Status.eq("drained"))
        .filter(nodes::Column::FailoverAt.is_null())
        .filter(
            Condition::any()
                .add(nodes::Column::LastHeartbeat.is_null())
                .add(nodes::Column::LastHeartbeat.lt(silent_since)),
        )
        .all(db)
        .await
    {
        Ok(nodes) => nodes,
        Err(e) => {
            tracing::error!(
                "Failed to list the silent drained nodes to mark their managed services; \
                 retrying next health check: {}",
                e
            );
            return 1;
        }
    };
    let mut incomplete = 0;
    for node in &silent {
        if !mark_lost_node_services(
            node.id,
            &node.name,
            node.last_heartbeat,
            services,
            alarm_service,
        )
        .await
        {
            incomplete += 1;
        }
    }
    incomplete
}

/// Put the services and members a failover marked lost back to `running`
/// once their node sends heartbeats again. Their alarms are left to the
/// health monitor's next probe (see
/// [`ExternalServiceManager::restore_services_on_recovered_nodes`]); a
/// member's closes with its node's outage. Returns how many were restored.
pub async fn restore_services_on_recovered_nodes(services: &ExternalServiceManager) -> u64 {
    match services.restore_services_on_recovered_nodes().await {
        Ok(restored) => restored.total(),
        Err(e) => {
            tracing::error!(
                "Failed to restore the managed services of recovered nodes; retrying next health \
                 check: {}",
                e
            );
            0
        }
    }
}

/// Run `pass` every `every`, one pass at a time, on its own task: the
/// next tick waits for the pass in flight, so passes never overlap, and the
/// caller never waits on any of them.
pub fn spawn_serial_pass<F, Fut>(
    every: std::time::Duration,
    mut pass: F,
) -> tokio::task::JoinHandle<()>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(every);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            pass().await;
        }
    })
}

/// Finish what cluster member removals left on nodes that came back (see
/// [`ExternalServiceManager::finish_member_removals_on_recovered_nodes`]),
/// every `every`, on its own task ([`spawn_serial_pass`]): its steps take
/// bounded tens of seconds each, and the node health loop that detects
/// offline workers and fails them over never waits on them.
pub fn spawn_member_removal_cleanup(
    services: std::sync::Arc<ExternalServiceManager>,
    every: std::time::Duration,
) -> tokio::task::JoinHandle<()> {
    spawn_serial_pass(every, move || {
        let services = services.clone();
        async move {
            match services.finish_member_removals_on_recovered_nodes().await {
                Ok(outcome) => {
                    if outcome.finished + outcome.containers_removed > 0 {
                        tracing::info!(
                            finished = outcome.finished,
                            containers_removed = outcome.containers_removed,
                            "Finished cluster member removals on nodes that came back"
                        );
                    }
                }
                Err(e) => tracing::error!(
                    "Failed to look up the cluster member removals left on recovered nodes; \
                     retrying next pass: {}",
                    e
                ),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Greptile on #2306: the removal cleanup runs on its own task, so a
    /// slow pass never delays the caller (the node health loop that detects
    /// offline workers and fails them over), and passes never overlap.
    #[tokio::test(start_paused = true)]
    async fn a_slow_cleanup_pass_never_delays_the_caller_nor_overlaps() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::Duration;

        let running = Arc::new(AtomicUsize::new(0));
        let most_at_once = Arc::new(AtomicUsize::new(0));
        let passes = Arc::new(AtomicUsize::new(0));
        let (r, m, p) = (running.clone(), most_at_once.clone(), passes.clone());
        let task = spawn_serial_pass(Duration::from_secs(60), move || {
            let (r, m, p) = (r.clone(), m.clone(), p.clone());
            async move {
                let now = r.fetch_add(1, Ordering::SeqCst) + 1;
                m.fetch_max(now, Ordering::SeqCst);
                p.fetch_add(1, Ordering::SeqCst);
                // Far longer than the interval: five members at 20s and more.
                tokio::time::sleep(Duration::from_secs(300)).await;
                r.fetch_sub(1, Ordering::SeqCst);
            }
        });

        // The caller's detection passes, every 10s, run on time while the
        // cleanup is stuck in its first pass.
        let started = tokio::time::Instant::now();
        let mut detections = 0;
        for _ in 0..12 {
            tokio::time::sleep(Duration::from_secs(10)).await;
            detections += 1;
        }
        assert_eq!(detections, 12);
        assert_eq!(started.elapsed(), Duration::from_secs(120));
        assert_eq!(passes.load(Ordering::SeqCst), 1, "still in its first pass");

        tokio::time::sleep(Duration::from_secs(1_000)).await;
        assert!(passes.load(Ordering::SeqCst) > 1);
        assert_eq!(
            most_at_once.load(Ordering::SeqCst),
            1,
            "passes never overlap"
        );
        task.abort();
    }

    fn standalone() -> ServiceOnLostNode {
        ServiceOnLostNode {
            service_id: 11,
            service_name: "orders-db".to_string(),
            service_type: "postgres".to_string(),
            member_container: None,
            member_is_monitor: false,
            project_id: Some(3),
        }
    }

    fn member(service_id: i32, container: &str) -> ServiceOnLostNode {
        ServiceOnLostNode {
            service_id,
            service_name: format!("orders-ha-{service_id}"),
            service_type: "postgres".to_string(),
            member_container: Some(container.to_string()),
            member_is_monitor: false,
            project_id: None,
        }
    }

    /// F-node-5: the alarm names the service and the node, is scoped to the
    /// service, and says what to do.
    #[test]
    fn a_standalone_service_alarm_names_the_service_and_node() {
        let alarms = lost_service_alarms(4, "worker-4", &[standalone()]);
        let [alarm] = alarms.as_slice() else {
            panic!("one alarm: {alarms:?}");
        };
        assert_eq!(alarm.alarm_type, AlarmType::ExternalServiceDown);
        assert_eq!(alarm.severity, AlarmSeverity::Critical);
        assert_eq!(alarm.service_id, Some(11));
        assert_eq!(alarm.project_id, Some(3));
        assert!(alarm.title.contains("orders-db"), "{}", alarm.title);
        assert!(alarm.title.contains("worker-4"), "{}", alarm.title);
        assert!(alarm.message.contains("deploys"), "{}", alarm.message);
        assert!(
            alarm
                .message
                .contains("delete this service together with its project links"),
            "a storage service cannot be unlinked without its agent, so the delete takes the \
             links: {}",
            alarm.message
        );
    }

    /// A member's alarm is bound to its node, so it closes with the outage.
    #[test]
    fn a_cluster_member_alarm_is_a_node_alarm_that_closes_with_the_outage() {
        let alarms = lost_service_alarms(4, "worker-4", &[member(12, "orders-ha-2")]);
        let [alarm] = alarms.as_slice() else {
            panic!("one alarm: {alarms:?}");
        };
        assert_eq!(alarm.alarm_type, AlarmType::NodeFailover);
        assert_eq!(alarm.severity, AlarmSeverity::Warning);
        assert_eq!(alarm.project_id, None, "node alarms belong to no project");
        let metadata = alarm.metadata.as_ref().expect("metadata");
        assert_eq!(metadata["node_id"], 4);
        assert_eq!(metadata["members"], serde_json::json!(["orders-ha-2"]));
        assert!(alarm.title.contains("orders-ha-2"), "{}", alarm.title);
        assert!(
            !alarm.message.contains("keeps serving"),
            "the alarm cannot know the cluster still serves: {}",
            alarm.message
        );
        assert!(
            alarm.message.contains("cluster's health"),
            "{}",
            alarm.message
        );
    }

    /// Greptile and CodeRabbit on #2287: two members of one cluster on the
    /// lost node shared a cooldown scope, so the second member's alarm was
    /// suppressed. They get one alarm naming both; another cluster gets its
    /// own.
    #[test]
    fn members_of_one_cluster_share_one_alarm_naming_them_all() {
        let alarms = lost_service_alarms(
            4,
            "worker-4",
            &[
                member(12, "orders-ha-1"),
                standalone(),
                member(12, "orders-ha-2"),
                member(13, "billing-ha-1"),
            ],
        );
        assert_eq!(alarms.len(), 3, "{alarms:?}");
        let cluster = alarms
            .iter()
            .find(|a| a.service_id == Some(12))
            .expect("the cluster's alarm");
        assert_eq!(
            cluster.metadata.as_ref().expect("metadata")["members"],
            serde_json::json!(["orders-ha-1", "orders-ha-2"])
        );
        assert!(
            cluster.title.contains("'orders-ha-1', 'orders-ha-2'"),
            "{}",
            cluster.title
        );
        assert!(alarms.iter().any(|a| a.service_id == Some(13)));
        assert!(alarms.iter().any(|a| a.service_id == Some(11)));
    }

    /// CodeRabbit on #2287: Temps never removes a cluster's monitor, so an
    /// alarm naming a lost monitor must not tell the operator to remove it;
    /// data members alone are told when they can be removed.
    #[test]
    fn a_lost_monitor_is_not_offered_for_removal() {
        let mut monitor = member(12, "orders-ha-0");
        monitor.member_is_monitor = true;
        let alarms = lost_service_alarms(4, "worker-4", &[monitor, member(12, "orders-ha-1")]);
        let [alarm] = alarms.as_slice() else {
            panic!("one alarm: {alarms:?}");
        };
        assert!(
            alarm
                .message
                .contains("monitor 'orders-ha-0' is on this node")
                && alarm.message.contains("a monitor cannot be removed")
                && alarm.message.contains("restore the cluster from a backup"),
            "{}",
            alarm.message
        );
        assert!(!alarm.message.contains("remove each"), "{}", alarm.message);

        let alarms = lost_service_alarms(4, "worker-4", &[member(12, "orders-ha-1")]);
        let [alarm] = alarms.as_slice() else {
            panic!("one alarm: {alarms:?}");
        };
        assert!(
            alarm
                .message
                .contains("remove it once the monitor confirms another member as the primary"),
            "{}",
            alarm.message
        );
        assert!(
            !alarm.message.contains("cannot be removed"),
            "{}",
            alarm.message
        );
    }

    /// The restore waits for a heartbeat as recent as the one that keeps a
    /// node from counting as stale; the two windows must not drift apart.
    #[test]
    fn the_restore_heartbeat_window_is_the_node_staleness_window() {
        assert_eq!(
            temps_providers::LOST_NODE_RECOVERY_HEARTBEAT_SECS,
            crate::services::node_service::NODE_HEARTBEAT_STALE_SECS
        );
    }

    /// An open alarm, stored as `request` asked.
    fn open_alarm(request: &FireAlarmRequest) -> alarms::Model {
        let now = chrono::Utc::now();
        alarms::Model {
            id: 1,
            project_id: request.project_id,
            environment_id: None,
            deployment_id: None,
            container_id: None,
            service_id: request.service_id,
            alarm_type: request.alarm_type.as_str().to_string(),
            severity: request.severity.as_str().to_string(),
            status: "firing".to_string(),
            title: request.title.clone(),
            message: Some(request.message.clone()),
            metadata: request.metadata.clone(),
            fired_at: now,
            acknowledged_at: None,
            acknowledged_by: None,
            resolved_at: None,
            silenced_until: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// A retried pass skips the alarms a previous pass raised and raises
    /// the one it missed.
    #[test]
    fn only_a_missing_lost_service_alarm_is_raised_again() {
        let raised = lost_service_alarms(4, "worker-4", &[standalone(), member(12, "orders-ha-2")]);
        let missed = lost_service_alarms(4, "worker-4", &[member(13, "billing-ha-1")]);
        let open: Vec<alarms::Model> = raised.iter().map(open_alarm).collect();

        for request in &raised {
            assert!(
                lost_service_alarm_is_open(&open, 4, None, request),
                "{request:?}"
            );
        }
        assert!(
            !lost_service_alarm_is_open(&open, 4, None, &missed[0]),
            "another cluster still needs its alarm"
        );
        assert!(
            !lost_service_alarm_is_open(&open, 5, None, &raised[0]),
            "an alarm for another node's outage does not count"
        );
    }

    /// CodeRabbit on #2287: an alarm left open from an earlier outage of the
    /// node (fired before its last heartbeat) does not cover this one, so a
    /// recovery sweep closing it cannot leave this outage without an alarm.
    #[test]
    fn an_alarm_of_an_earlier_outage_does_not_cover_this_one() {
        let raised = lost_service_alarms(4, "worker-4", &[standalone()]);
        let open: Vec<alarms::Model> = raised.iter().map(open_alarm).collect();
        let fired = open[0].fired_at;
        assert!(
            !lost_service_alarm_is_open(
                &open,
                4,
                Some(fired + chrono::Duration::minutes(5)),
                &raised[0]
            ),
            "raised before the node's last heartbeat: an earlier outage"
        );
        assert!(
            lost_service_alarm_is_open(
                &open,
                4,
                Some(fired - chrono::Duration::minutes(5)),
                &raised[0]
            ),
            "raised after the node went silent: this outage"
        );
    }
}
