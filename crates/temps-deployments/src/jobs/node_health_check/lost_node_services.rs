// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Managed services on a failed-over node.
//!
//! When a node is failed over, its standalone services are marked
//! `unavailable` and its cluster members `unreachable`
//! ([`ExternalServiceManager::mark_services_on_lost_node`]), and an alarm
//! names each one and the node. Once the node sends heartbeats again they are
//! put back to `running` and the service alarms close.
//!
//! - A standalone service raises `external_service_down` scoped to the
//!   service (and its first linked project, as the health monitor does), so
//!   it shows on the service and closes like any other down alarm.
//! - A cluster member raises a warning `node_failover` alarm for its node:
//!   the cluster itself keeps serving from its promoted standby, and the
//!   alarm closes with the node's outage, whether the node returns or is
//!   removed.

use std::sync::Arc;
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
                 is gone for good: restore the service from a backup onto another node and link \
                 the projects to it, then delete this service (the lost node is skipped and its \
                 container recorded as orphaned) and remove the node.",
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
                 sent no heartbeat past the failover grace period. The cluster keeps serving from \
                 the primary pg_auto_failover elects, with one standby fewer. If the node is gone \
                 for good, remove the member (allowed once the monitor reports another primary), \
                 add a replica on a healthy node, then remove the node.",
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

/// Mark the managed services on the failed-over node `node_id` as lost and
/// alarm for each. Returns `false` when they could not be marked, so the
/// node stays unstamped and the next health tick retries; marking is
/// idempotent and only rows that changed raise an alarm.
pub(super) async fn mark_lost_node_services(
    node_id: i32,
    node_name: &str,
    services: &ExternalServiceManager,
    alarm_service: Option<&Arc<AlarmService>>,
) -> bool {
    let affected = match services
        .mark_services_on_lost_node(node_id, node_name)
        .await
    {
        Ok(affected) => affected,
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
    for service in &affected {
        tracing::warn!(
            node_id,
            node_name,
            service_id = service.service_id,
            service_name = %service.service_name,
            member = ?service.member_container,
            "Failover: managed service on the lost node can no longer be reached"
        );
        if let Some(alarm_service) = alarm_service {
            if let Err(e) = alarm_service
                .fire_alarm(lost_service_alarm(node_id, node_name, service))
                .await
            {
                tracing::error!(
                    node_id,
                    service_id = service.service_id,
                    "Failed to fire the lost-node service alarm: {}",
                    e
                );
            }
        }
    }
    true
}

/// Put the services and members a failover marked lost back to `running`
/// once their node sends heartbeats again, and close the standalone
/// services' alarms (a member's closes with its node's outage). Returns how
/// many were restored.
pub async fn restore_services_on_recovered_nodes(
    services: &ExternalServiceManager,
    alarm_service: Option<&Arc<AlarmService>>,
) -> usize {
    let restored = match services.restore_services_on_recovered_nodes().await {
        Ok(restored) => restored,
        Err(e) => {
            tracing::error!(
                "Failed to restore the managed services of recovered nodes; retrying next health \
                 check: {}",
                e
            );
            return 0;
        }
    };
    if let Some(alarm_service) = alarm_service {
        for service in restored.iter().filter(|s| s.member_container.is_none()) {
            if let Err(e) = alarm_service
                .resolve_alarms_by_scope(
                    service.project_id,
                    None,
                    None,
                    None,
                    Some(service.service_id),
                    AlarmType::ExternalServiceDown,
                )
                .await
            {
                tracing::error!(
                    service_id = service.service_id,
                    "Failed to close the lost-node alarm of a restored service: {}",
                    e
                );
            }
        }
    }
    restored.len()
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
    }
}
