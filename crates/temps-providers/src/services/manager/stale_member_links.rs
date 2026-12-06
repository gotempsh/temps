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
//! names them in a warning instead, with what to do.

use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, RelationTrait};
use temps_entities::{project_services, projects};
use tracing::{debug, warn};

use crate::services::{ExternalServiceError, ExternalServiceManager};

impl ExternalServiceManager {
    /// The slugs of the projects linked to cluster `service_id` that were
    /// given its members' addresses rather than its stable primary endpoint,
    /// because the endpoint is not served on every node that runs apps now.
    /// Empty when it is.
    pub(super) async fn linked_apps_holding_member_addresses(
        &self,
        service_id: i32,
    ) -> Result<Vec<String>, ExternalServiceError> {
        let members = self.get_service_members(service_id).await?;
        let cluster_port = crate::externalsvc::postgres_role_reconciler::primary_endpoint_port(
            members.iter().map(|m| (m.role.as_str(), m.port)),
        );
        if let Some(port) = cluster_port {
            if self
                .primary_endpoint_served_everywhere(&members, port)
                .await
            {
                return Ok(Vec::new());
            }
        }
        let slugs = projects::Entity::find()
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
        Ok(slugs)
    }

    /// After a member of cluster `service_id` was added or removed (`change`),
    /// warn which linked projects keep the old member list until redeployed.
    /// Best effort: a failure to tell is logged, never returned.
    pub(super) async fn warn_linked_apps_holding_member_addresses(
        &self,
        service_id: i32,
        change: &'static str,
    ) {
        match self.linked_apps_holding_member_addresses(service_id).await {
            Ok(projects) if projects.is_empty() => debug!(
                service_id,
                change,
                "No linked app holds this cluster's member addresses after the member change"
            ),
            Ok(projects) => warn!(
                service_id,
                change,
                projects = ?projects,
                "These linked projects were given the cluster members' addresses, not its \
                 stable primary endpoint, and keep the old member list until they are \
                 redeployed: after a switchover they may find no writable member in it. \
                 Redeploy them now, or serve the endpoint on every node that runs apps"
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
    /// given member addresses: they are named, in one query.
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

        let projects = manager
            .linked_apps_holding_member_addresses(7)
            .await
            .unwrap();
        assert_eq!(projects, vec!["billing", "shop"]);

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

    /// With the endpoint served everywhere the apps follow member changes on
    /// their own: nobody is named and the links are not even read.
    #[tokio::test]
    async fn apps_on_the_endpoint_are_not_named() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![members_with_monitor_port()])
                .append_query_results(vec![worker_rows(&[3])])
                .into_connection(),
        );
        let Some(manager) = mock_manager(db.clone()) else {
            println!("Docker not available, skipping test");
            return;
        };
        manager.primary_endpoints.worker_serves(3, [6040]);

        let projects = manager
            .linked_apps_holding_member_addresses(7)
            .await
            .unwrap();
        assert!(projects.is_empty());

        drop(manager);
        let db = Arc::try_unwrap(db).expect("the manager held the only other handle");
        assert_eq!(db.into_transaction_log().len(), 2);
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
            .linked_apps_holding_member_addresses(7)
            .await
            .expect_err("the members could not be loaded");
        assert!(error.to_string().contains("connection reset"), "{error}");
        // The warning path swallows it and does not panic.
        manager
            .warn_linked_apps_holding_member_addresses(7, "added")
            .await;
    }
}
