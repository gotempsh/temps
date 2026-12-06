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
use temps_providers::{ExternalServiceManager, ServiceOnLostNode};

/// The alarm raised for `service` on the lost node `node_id`.
pub(super) fn lost_service_alarm(
    node_id: i32,
    node_name: &str,
    service: &ServiceOnLostNode,
) -> FireAlarmRequest {
    match &service.member_container {
        None => FireAlarmRequest {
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
                "{} service '{}' (id {}) runs on node '{}' (id {}), which has sent no heartbeat \
                 past the failover grace period. Its data cannot be reached, and deploys of the \
                 projects linked to it fail with this reason until the node is back. If the node \
                 is gone for good: restore the service from a backup onto another node, unlink \
                 this service from its projects and link them to the new one, then delete this \
                 service (the lost node is skipped and its container recorded as orphaned) and \
                 remove the node.",
                service.service_type, service.service_name, service.service_id, node_name, node_id
            ),
            metadata: Some(serde_json::json!({
                "service_name": service.service_name,
                "service_type": service.service_type,
                "node_id": node_id,
                "node_name": node_name,
                "reason": "node_lost",
            })),
        },
        Some(container) => FireAlarmRequest {
            project_id: None,
            environment_id: None,
            deployment_id: None,
            container_id: None,
            service_id: Some(service.service_id),
            alarm_type: AlarmType::NodeFailover,
            severity: AlarmSeverity::Warning,
            title: format!(
                "Cluster member '{}' of '{}' is unreachable: node '{}' is lost",
                container, service.service_name, node_name
            ),
            message: format!(
                "Member '{}' of cluster service '{}' (id {}) runs on node '{}' (id {}), which has \
                 sent no heartbeat past the failover grace period, so the member is unreachable. \
                 Check the cluster's health to see whether pg_auto_failover promoted another \
                 member and the cluster is still serving. If the node is gone for good, remove \
                 the member (allowed once the monitor reports another primary), add a replica on \
                 a healthy node, then remove the node.",
                container, service.service_name, service.service_id, node_name, node_id
            ),
            metadata: Some(serde_json::json!({
                "node_id": node_id,
                "node_name": node_name,
                "service_name": service.service_name,
                "member": container,
                "reason": "node_lost",
            })),
        },
    }
}

/// Whether `open` (open alarms that name a node) already holds the alarm
/// [`lost_service_alarm`] raises for `service` on `node_id`, so a retried
/// failover pass raises each one once.
pub(super) fn lost_service_alarm_is_open(
    open: &[alarms::Model],
    node_id: i32,
    service: &ServiceOnLostNode,
) -> bool {
    open.iter().any(|alarm| {
        let Some(metadata) = alarm.metadata.as_ref() else {
            return false;
        };
        alarm.service_id == Some(service.service_id)
            && metadata.get("reason").and_then(|r| r.as_str()) == Some("node_lost")
            && metadata.get("node_id").and_then(|n| n.as_i64()) == Some(i64::from(node_id))
            && metadata.get("member").and_then(|m| m.as_str())
                == service.member_container.as_deref()
    })
}

/// Mark the managed services on the failed-over node `node_id` as lost and
/// alarm for each one that has no open lost-node alarm yet. Returns `false`
/// when they could not be marked or an alarm could not be raised, so the
/// node stays unstamped and the next health tick retries. Marking returns
/// the rows already lost as well, so a retry raises exactly the alarms a
/// failed pass missed, and none twice.
pub(super) async fn mark_lost_node_services(
    node_id: i32,
    node_name: &str,
    services: &ExternalServiceManager,
    alarm_service: Option<&Arc<AlarmService>>,
) -> bool {
    let lost = match services
        .mark_services_on_lost_node(node_id, node_name)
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
    let Some(alarm_service) = alarm_service else {
        return true;
    };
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
    for service in lost
        .iter()
        .filter(|service| !lost_service_alarm_is_open(&open, node_id, service))
    {
        tracing::warn!(
            node_id,
            node_name,
            service_id = service.service_id,
            service_name = %service.service_name,
            member = ?service.member_container,
            "Failover: managed service on the lost node can no longer be reached"
        );
        if let Err(e) = alarm_service
            .fire_alarm(lost_service_alarm(node_id, node_name, service))
            .await
        {
            tracing::error!(
                node_id,
                service_id = service.service_id,
                member = ?service.member_container,
                "Failed to fire the lost-node service alarm; retrying next health check: {}",
                e
            );
            complete = false;
        }
    }
    complete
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

#[cfg(test)]
mod tests {
    use super::*;

    fn standalone() -> ServiceOnLostNode {
        ServiceOnLostNode {
            service_id: 11,
            service_name: "orders-db".to_string(),
            service_type: "postgres".to_string(),
            member_container: None,
            project_id: Some(3),
        }
    }

    /// F-node-5: the alarm names the service and the node, is scoped to the
    /// service, and says what to do.
    #[test]
    fn a_standalone_service_alarm_names_the_service_and_node() {
        let alarm = lost_service_alarm(4, "worker-4", &standalone());
        assert_eq!(alarm.alarm_type, AlarmType::ExternalServiceDown);
        assert_eq!(alarm.severity, AlarmSeverity::Critical);
        assert_eq!(alarm.service_id, Some(11));
        assert_eq!(alarm.project_id, Some(3));
        assert!(alarm.title.contains("orders-db"), "{}", alarm.title);
        assert!(alarm.title.contains("worker-4"), "{}", alarm.title);
        assert!(alarm.message.contains("deploys"), "{}", alarm.message);
        assert!(
            alarm.message.contains("delete this service"),
            "{}",
            alarm.message
        );
        assert!(
            alarm.message.contains("unlink this service"),
            "a linked service cannot be deleted before it is unlinked: {}",
            alarm.message
        );
    }

    /// A member's alarm is bound to its node, so it closes with the outage.
    #[test]
    fn a_cluster_member_alarm_is_a_node_alarm_that_closes_with_the_outage() {
        let member = ServiceOnLostNode {
            member_container: Some("orders-ha-2".to_string()),
            project_id: None,
            ..standalone()
        };
        let alarm = lost_service_alarm(4, "worker-4", &member);
        assert_eq!(alarm.alarm_type, AlarmType::NodeFailover);
        assert_eq!(alarm.severity, AlarmSeverity::Warning);
        assert_eq!(alarm.project_id, None, "node alarms belong to no project");
        let metadata = alarm.metadata.expect("metadata");
        assert_eq!(metadata["node_id"], 4);
        assert_eq!(metadata["member"], "orders-ha-2");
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

    /// The restore waits for a heartbeat as recent as the one that keeps a
    /// node from counting as stale; the two windows must not drift apart.
    #[test]
    fn the_restore_heartbeat_window_is_the_node_staleness_window() {
        assert_eq!(
            temps_providers::LOST_NODE_RECOVERY_HEARTBEAT_SECS,
            crate::services::node_service::NODE_HEARTBEAT_STALE_SECS
        );
    }

    /// An open alarm, stored as [`lost_service_alarm`] builds it.
    fn open_alarm(node_id: i32, service: &ServiceOnLostNode) -> alarms::Model {
        let request = lost_service_alarm(node_id, "worker-4", service);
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
            title: request.title,
            message: Some(request.message),
            metadata: request.metadata,
            fired_at: now,
            acknowledged_at: None,
            acknowledged_by: None,
            resolved_at: None,
            silenced_until: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// A retried pass skips the services whose alarm a previous pass raised
    /// and raises the one it missed.
    #[test]
    fn only_a_missing_lost_service_alarm_is_raised_again() {
        let member = ServiceOnLostNode {
            member_container: Some("orders-ha-2".to_string()),
            project_id: None,
            ..standalone()
        };
        let other_member = ServiceOnLostNode {
            member_container: Some("orders-ha-3".to_string()),
            ..member.clone()
        };
        let open = vec![open_alarm(4, &standalone()), open_alarm(4, &member)];

        assert!(lost_service_alarm_is_open(&open, 4, &standalone()));
        assert!(lost_service_alarm_is_open(&open, 4, &member));
        assert!(
            !lost_service_alarm_is_open(&open, 4, &other_member),
            "another member of the same cluster still needs its alarm"
        );
        assert!(
            !lost_service_alarm_is_open(&open, 5, &standalone()),
            "an alarm for another node's outage does not count"
        );
    }
}
