// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The node API's [`LostNodeMembers`] over the managed services crate
//! (F-node-8): removing a node gone for good retires its cluster members
//! through [`temps_providers::ExternalServiceManager`].

use std::sync::Arc;

use temps_nodes::services::hosted_services::{
    LostNodeMembers, MemberRetirementError, RetiredMember,
};
use temps_providers::{ExternalServiceManager, RetiredClusterMember};

/// [`LostNodeMembers`] backed by the external service manager.
pub struct ManagedLostNodeMembers {
    services: Arc<ExternalServiceManager>,
}

impl ManagedLostNodeMembers {
    pub fn new(services: Arc<ExternalServiceManager>) -> Self {
        Self { services }
    }
}

fn retired_member(retired: RetiredClusterMember) -> RetiredMember {
    RetiredMember {
        service_id: retired.service_id,
        service_name: retired.service_name,
        member: retired.container_name,
        monitor_drop_error: retired.monitor_drop_error,
    }
}

#[async_trait::async_trait]
impl LostNodeMembers for ManagedLostNodeMembers {
    async fn retire_members_on_lost_node(
        &self,
        node_id: i32,
    ) -> Result<Vec<RetiredMember>, MemberRetirementError> {
        self.services
            .retire_members_on_lost_node(node_id)
            .await
            .map(|retired| retired.into_iter().map(retired_member).collect())
            .map_err(|stopped| MemberRetirementError {
                node_id,
                reason: stopped.to_string(),
                member_kept: stopped.member_kept(),
                retired: stopped.retired.into_iter().map(retired_member).collect(),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_retired_member_keeps_its_service_and_monitor_answer() {
        let member = retired_member(RetiredClusterMember {
            service_id: 7,
            service_name: "orders".to_string(),
            member_id: 8,
            container_name: "orders-node-2".to_string(),
            monitor_drop_error: Some("monitor unreachable".to_string()),
        });
        assert_eq!(
            member,
            RetiredMember {
                service_id: 7,
                service_name: "orders".to_string(),
                member: "orders-node-2".to_string(),
                monitor_drop_error: Some("monitor unreachable".to_string()),
            }
        );
    }
}
