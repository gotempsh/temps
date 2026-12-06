// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Saying which linked apps a member change leaves behind (F-ha-7).
//!
//! A project linked to a PostgreSQL HA cluster is given the cluster's stable
//! primary endpoint while every node that runs apps serves it, and the
//! members' addresses otherwise. The endpoint follows added and removed
//! members; a member list baked into a deployment does not. After adding a
//! member, removing one, then switching over, an app holding the old list
//! can be left with no writable host in it until it is redeployed.
//!
//! Temps does not redeploy those apps on its own: a redeploy restarts the
//! user's workload, which is theirs to schedule. After every member change
//! [`ExternalServiceManager::warn_linked_apps_holding_member_addresses`]
//! names them instead, with what to do. A deployment does not record the
//! variables it was given, so which kind an app holds is not known, only
//! what an app deployed now would get: while the endpoint is not served
//! everywhere, any linked app may hold member addresses (a warning); while
//! it is, only those deployed when it was not (an info line). Either way
//! every linked project is named, and only a redeploy replaces an old list.

/// The linked projects of a cluster after a member change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LinkedAfterMemberChange {
    /// Whether apps deployed now are given the stable primary endpoint.
    pub endpoint_served: bool,
    /// The slugs of the linked projects, sorted.
    pub projects: Vec<String>,
}

use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, RelationTrait};
use temps_entities::{project_services, projects};
use tracing::{debug, info, warn};

use crate::services::{ExternalServiceError, ExternalServiceManager};

impl ExternalServiceManager {
    /// The projects linked to cluster `service_id`, and whether apps
    /// deployed now are given its stable primary endpoint (served on every
    /// node that runs apps) rather than its members' addresses.
    pub(super) async fn linked_apps_after_member_change(
        &self,
        service_id: i32,
    ) -> Result<LinkedAfterMemberChange, ExternalServiceError> {
        let members = self.get_service_members(service_id).await?;
        let cluster_port = crate::externalsvc::postgres_role_reconciler::primary_endpoint_port(
            members.iter().map(|m| (m.role.as_str(), m.port)),
        );
        let endpoint_served = match cluster_port {
            Some(port) => {
                self.primary_endpoint_served_everywhere(&members, port)
                    .await
            }
            None => false,
        };
        let projects = projects::Entity::find()
            .select_only()
            .column(projects::Column::Slug)
            .join(
                sea_orm::JoinType::InnerJoin,
                project_services::Relation::Project.def().rev(),
            )
            .filter(project_services::Column::ServiceId.eq(service_id))
            .filter(projects::Column::IsDeleted.eq(false))
            .order_by_asc(projects::Column::Slug)
            .distinct()
            .into_tuple::<String>()
            .all(self.db.as_ref())
            .await?;
        Ok(LinkedAfterMemberChange {
            endpoint_served,
            projects,
        })
    }

    /// After a member of cluster `service_id` was added or removed (`change`),
    /// say which linked projects may keep the old member list until
    /// redeployed. Best effort: a failure to tell is logged, never returned.
    pub(super) async fn warn_linked_apps_holding_member_addresses(
        &self,
        service_id: i32,
        change: &'static str,
    ) {
        match self.linked_apps_after_member_change(service_id).await {
            Ok(linked) if linked.projects.is_empty() => debug!(
                service_id,
                change, "No project is linked to this cluster after the member change"
            ),
            Ok(LinkedAfterMemberChange {
                endpoint_served: false,
                projects,
            }) => warn!(
                service_id,
                change,
                projects = ?projects,
                "These linked projects may hold the cluster members' addresses rather than its \
                 stable primary endpoint, which is not served on every node that runs apps \
                 now; an app holding the old member list keeps it until it is redeployed, and \
                 after a switchover may find no writable member in it. Redeploy them now; to \
                 have apps follow later member changes, serve the endpoint on every node that \
                 runs apps, then redeploy them"
            ),
            Ok(LinkedAfterMemberChange {
                endpoint_served: true,
                projects,
            }) => info!(
                service_id,
                change,
                projects = ?projects,
                "Linked projects deployed while the cluster's stable primary endpoint was \
                 served on every node follow the member change; any of these deployed while \
                 it was not keep the old member list until they are redeployed"
            ),
            Err(error) => warn!(
                service_id,
                change,
                error = %error,
                "Could not tell which linked projects keep this cluster's old member list \
                 after the member change; redeploy the linked projects to give them the new one"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use sea_orm::{DatabaseBackend, MockDatabase, Value};

    use super::LinkedAfterMemberChange;
    use crate::services::test_support::*;

    fn members_with_monitor_port() -> Vec<temps_entities::service_members::Model> {
        let mut monitor = cluster_member(0, "monitor", "running");
        monitor.port = Some(6040);
        let mut members = vec![monitor];
        for ordinal in [1, 2] {
            let mut member = cluster_member(ordinal, "replica", "running");
            member.node_id = Some(3);
            members.push(member);
        }
        members
    }

    fn worker_rows(workers: &[i32]) -> Vec<BTreeMap<&'static str, Value>> {
        workers
            .iter()
            .map(|id| BTreeMap::from([("id", Value::Int(Some(*id)))]))
            .collect()
    }

    fn slug_rows(slugs: &[&str]) -> Vec<BTreeMap<&'static str, Value>> {
        slugs
            .iter()
            .map(|slug| BTreeMap::from([("slug", Value::from((*slug).to_string()))]))
            .collect()
    }

    /// A worker that does not serve the endpoint means the linked apps were
    /// given member addresses: they are named, in one query, as holding them.
    #[tokio::test]
    async fn apps_on_member_addresses_are_named_after_a_member_change() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![members_with_monitor_port()])
                .append_query_results(vec![worker_rows(&[3, 4])])
                .append_query_results(vec![slug_rows(&["billing", "shop"])])
                .into_connection(),
        );
        let Some(manager) = mock_manager(db.clone()) else {
            println!("Docker not available, skipping test");
            return;
        };
        manager.primary_endpoints.worker_serves(3, [6040]);

        let linked = manager.linked_apps_after_member_change(7).await.unwrap();
        assert_eq!(
            linked,
            LinkedAfterMemberChange {
                endpoint_served: false,
                projects: vec!["billing".to_string(), "shop".to_string()],
            }
        );

        drop(manager);
        let db = Arc::try_unwrap(db).expect("the manager held the only other handle");
        let log = db.into_transaction_log();
        assert_eq!(log.len(), 3, "members, workers, linked projects");
        let query = format!("{:?}", log[2]);
        assert!(query.contains("INNER JOIN"), "{query}");
        assert!(query.contains("service_id"), "{query}");
        assert!(
            query.contains("is_deleted"),
            "deleted projects are not named: {query}"
        );
    }

    /// With the endpoint served everywhere, apps deployed since follow the
    /// change; a deployment does not record what it was given, so the linked
    /// projects are still named, for those deployed before.
    #[tokio::test]
    async fn with_the_endpoint_served_the_linked_projects_are_still_named() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![members_with_monitor_port()])
                .append_query_results(vec![worker_rows(&[3])])
                .append_query_results(vec![slug_rows(&["shop"])])
                .into_connection(),
        );
        let Some(manager) = mock_manager(db.clone()) else {
            println!("Docker not available, skipping test");
            return;
        };
        manager.primary_endpoints.worker_serves(3, [6040]);

        let linked = manager.linked_apps_after_member_change(7).await.unwrap();
        assert_eq!(
            linked,
            LinkedAfterMemberChange {
                endpoint_served: true,
                projects: vec!["shop".to_string()],
            }
        );
    }

    /// A database error while loading the members is returned to the caller,
    /// which logs it and carries on.
    #[tokio::test]
    async fn a_database_error_is_reported_not_swallowed() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors(vec![sea_orm::DbErr::Custom("connection reset".to_string())])
                .into_connection(),
        );
        let Some(manager) = mock_manager(db) else {
            println!("Docker not available, skipping test");
            return;
        };
        let error = manager
            .linked_apps_after_member_change(7)
            .await
            .expect_err("the members could not be loaded");
        assert!(error.to_string().contains("connection reset"), "{error}");
        // The warning path swallows it and does not panic.
        manager
            .warn_linked_apps_holding_member_addresses(7, "added")
            .await;
    }
}
