// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Clearing the hosts of what a cluster's failed attempt left, before a Retry
//! builds it again.
//!
//! A member's row is what Temps knows its container by. It goes only once the
//! container is gone, or together with a record of it:
//!
//! - The Retry puts a member on the host the container is still on: it is
//!   refused, and every row stays with the ID of its container. Building anyway
//!   would fail on a taken name, or leave the old container running beside the
//!   new cluster. It would also forget the ID, and the next Retry would then
//!   remove whatever container has the name.
//! - The Retry leaves that worker, as it does with a lost one: the container is
//!   recorded in the transaction that deletes the rows, and removed once the
//!   worker answers (`pending_removals`).
//!
//! A worker whose agent is too old to say whether the data volume went with the
//! container does not stop a Retry. The name of a data member is recorded, and so
//! reserved, until an updated agent has cleared the volume.

use std::collections::HashSet;

use chrono::Utc;
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, TransactionTrait};
use temps_entities::{external_services, service_members};
use temps_service_protocol::removal::GONE_CONTAINER_ID;
use tracing::{debug, error, info, warn};

use super::cluster_members::MemberStepError;
use super::member_container::RemovedContainer;
use super::member_ownership::{planned_monitors, volume_to_keep, PlannedContainer};
use crate::services::{
    is_role_monitor, rollback_before_error, ClusterMemberRequest, ExternalServiceError,
    ExternalServiceManager,
};

/// A member of the failed attempt that left something on its host, or may have.
struct StillThere<'a> {
    member: &'a service_members::Model,
    /// Docker's ID of its container, or [`GONE_CONTAINER_ID`] when only the
    /// data volume is left.
    container_id: Option<&'a str>,
    reason: String,
}

impl StillThere<'_> {
    /// Whether one of `rebuilt` goes to the host this is on. A control plane
    /// member always counts: nothing would come back for its container.
    fn is_where_one_of(&self, rebuilt: &[ClusterMemberRequest]) -> bool {
        self.member
            .node_id
            .is_none_or(|node_id| rebuilt.iter().any(|m| m.node_id == Some(node_id)))
    }
}

impl ExternalServiceManager {
    /// Remove the containers and data volumes of `leftover`, the members of the
    /// failed attempt at cluster `service_id`, and then their rows, so that it
    /// can be built again as `rebuilt`. See the module docs for a container that
    /// stays, and [`Self::free_cluster_ordinals`] for the names `taken` by something
    /// else. On `Err` the rows are kept and the service is `failed` again, with
    /// the reason.
    pub(super) async fn clear_failed_attempt(
        &self,
        service_id: i32,
        leftover: &[service_members::Model],
        rebuilt: &[ClusterMemberRequest],
        taken: &HashSet<PlannedContainer>,
    ) -> Result<(), ExternalServiceError> {
        // Whose container is known to be gone.
        let mut gone = Vec::new();
        let mut in_the_way = Vec::new();
        let mut to_record = Vec::new();
        for member in leftover {
            let removed = self
                .remove_container_of_member(
                    member.node_id,
                    &member.container_name,
                    member.container_id.as_deref(),
                )
                .await;
            let mut still_there = StillThere {
                member,
                container_id: member.container_id.as_deref(),
                reason: String::new(),
            };
            match removed {
                Ok(RemovedContainer::Gone { volumes_left: None }) => {
                    gone.push(member.id);
                    continue;
                }
                Ok(RemovedContainer::Gone {
                    volumes_left: Some(volumes),
                }) => {
                    gone.push(member.id);
                    still_there.container_id = Some(GONE_CONTAINER_ID);
                    still_there.reason = format!(
                        "the data volume of '{}' could not be removed: {volumes}",
                        member.container_name
                    );
                }
                Ok(RemovedContainer::VolumesNotReported) => {
                    let monitor = is_role_monitor(&member.role);
                    warn!(
                        node_id = ?member.node_id,
                        name_reserved = !monitor,
                        "Retry cleanup: removed container '{}', but its node's agent is too old to \
                         report whether a data volume was left; update the agent",
                        member.container_name
                    );
                    gone.push(member.id);
                    // A data member takes another name while the record holds
                    // this one. The monitor has no other to take.
                    if !monitor {
                        still_there.container_id = Some(GONE_CONTAINER_ID);
                        to_record.push(still_there);
                    }
                    continue;
                }
                Ok(RemovedContainer::NoLocalDaemon) => {
                    debug!(
                        container_name = %member.container_name,
                        "Retry cleanup: no local Docker daemon in this process; nothing to remove locally"
                    );
                    continue;
                }
                Err(error) => {
                    // This member's container is gone. The name is in the way
                    // only of a member that is to have it.
                    let replaced = matches!(error, MemberStepError::Replaced { .. });
                    if replaced && !still_there.is_where_one_of(rebuilt) {
                        gone.push(member.id);
                        continue;
                    }
                    still_there.reason = format!(
                        "container '{}' could not be removed: {error}",
                        member.container_name
                    );
                }
            }
            warn!(
                service_id,
                node_id = ?member.node_id,
                "Retry cleanup: {}",
                still_there.reason
            );
            if still_there.is_where_one_of(rebuilt) {
                in_the_way.push(still_there.reason);
            } else {
                to_record.push(still_there);
            }
        }
        let cleared = if in_the_way.is_empty() {
            self.replace_leftover_members(service_id, &to_record, rebuilt, taken)
                .await
        } else {
            Err(ExternalServiceError::ParameterValidationFailed {
                service_id,
                reason: format!(
                    "the cluster was not built again, because a member would go where the failed \
                     attempt still has something: {}. Clear that, or bring the node back, and run \
                     Retry again",
                    in_the_way.join("; ")
                ),
            })
        };
        if let Err(error) = &cleared {
            self.remember_gone_containers(service_id, gone).await;
            self.mark_retry_failed(service_id, error).await;
        }
        cleared
    }

    /// [`Self::clear_failed_attempt`], but only of the members whose names are
    /// theirs: another service may have one (`member_ownership`). Nothing is
    /// removed while that cannot be told, nor if a volume would be lost track of.
    pub(super) async fn clear_own_failed_attempt(
        &self,
        service_id: i32,
        leftover: Vec<service_members::Model>,
        rebuilt: &[ClusterMemberRequest],
    ) -> Result<(), ExternalServiceError> {
        match self.plan_clean_up(service_id, leftover, rebuilt).await {
            Ok((own, taken)) => {
                self.clear_failed_attempt(service_id, &own, rebuilt, &taken)
                    .await
            }
            Err(error) => {
                self.mark_retry_failed(service_id, &error).await;
                Err(error)
            }
        }
    }

    /// Those of its `leftover` members that a claimed Retry of cluster
    /// `service_id` removes, and the names that something else has where the
    /// cluster is `rebuilt`. `Err` if it must not remove any: the cluster could
    /// not be rebuilt, or something would be lost track of, since the members'
    /// rows go with them.
    async fn plan_clean_up(
        &self,
        service_id: i32,
        mut leftover: Vec<service_members::Model>,
        rebuilt: &[ClusterMemberRequest],
    ) -> Result<(Vec<service_members::Model>, HashSet<PlannedContainer>), ExternalServiceError>
    {
        let not_rebuilt = |error: ExternalServiceError| match error {
            refused @ (ExternalServiceError::ServiceContainerNameConflict { .. }
            | ExternalServiceError::ParameterValidationFailed { .. }
            | ExternalServiceError::ClusterPortsUnavailable { .. }) => refused,
            error => ExternalServiceError::InternalError {
                reason: format!(
                    "{error}. The cluster was not rebuilt; retry it again, or delete it"
                ),
            },
        };
        let service = self.get_service(service_id).await?;
        // A data member takes another number instead.
        let monitor = planned_monitors(&service.name, rebuilt);
        self.refuse_names_on_shared_machines(&service, &monitor)
            .await
            .map_err(not_rebuilt)?;
        let remains = self
            .remains_by_member(service_id, &leftover)
            .await
            .map_err(not_rebuilt)?;
        if let Some(reason) = volume_to_keep(&leftover, &remains) {
            return Err(ExternalServiceError::ParameterValidationFailed {
                service_id,
                reason: format!(
                    "{reason}, so the cluster was not rebuilt and nothing was removed. Delete \
                     this cluster, which keeps that volume, and create it again with another name"
                ),
            });
        }
        leftover.retain_mut(|member| {
            remains
                .get(&member.id)
                .is_some_and(|remains| remains.is_all_of(member))
        });
        let own: Vec<PlannedContainer> = leftover
            .iter()
            .map(|member| (member.container_name.clone(), member.node_id))
            .collect();
        let (_, taken) = self
            .free_cluster_ordinals(service_id, &service.name, rebuilt, &own)
            .await
            .map_err(not_rebuilt)?;
        Ok((leftover, taken))
    }

    /// Delete the member rows of cluster `service_id` and record the containers
    /// `to_record`, in one transaction, once the names of `rebuilt` are known
    /// to be free beside those records.
    ///
    /// The records belong to no service, as an in-place restore's do: the
    /// cluster they were in is gone with its monitor, and the new monitor is
    /// not to be asked about them.
    async fn replace_leftover_members(
        &self,
        service_id: i32,
        to_record: &[StillThere<'_>],
        rebuilt: &[ClusterMemberRequest],
        taken: &HashSet<PlannedContainer>,
    ) -> Result<(), ExternalServiceError> {
        let service = self.get_service(service_id).await?;
        let txn = self.db.begin().await?;
        let replaced = async {
            for left in to_record {
                Self::record_left_container(
                    &txn,
                    left.member.node_id,
                    &left.member.container_name,
                    left.container_id,
                    None,
                )
                .await?;
            }
            service_members::Entity::delete_many()
                .filter(service_members::Column::ServiceId.eq(service_id))
                .exec(&txn)
                .await?;
            self.new_cluster_ordinals(&txn, service_id, &service.name, rebuilt, taken)
                .await
        }
        .await;
        if let Err(error) = replaced {
            return Err(rollback_before_error(txn, error).await);
        }
        txn.commit().await?;
        info!(
            service_id,
            recorded = to_record.len(),
            "Retry cleanup: removed the member records of the failed attempt"
        );
        Ok(())
    }

    /// Have members `gone`, whose rows a refused Retry keeps, stand for no
    /// container any more: another service may take their names before the next
    /// Retry, which would otherwise ask for those without an ID by name.
    async fn remember_gone_containers(&self, service_id: i32, gone: Vec<i32>) {
        if gone.is_empty() {
            return;
        }
        let marked = service_members::Entity::update_many()
            .col_expr(
                service_members::Column::ContainerId,
                Expr::value(GONE_CONTAINER_ID),
            )
            .filter(service_members::Column::Id.is_in(gone))
            .exec(self.db.as_ref())
            .await;
        if let Err(error) = marked {
            error!(service_id, %error, "Failed to record which containers a Retry removed");
        }
    }

    /// Put cluster `service_id` back to `failed`, with `reason`, after a Retry
    /// that ended without a cluster.
    pub(super) async fn mark_retry_failed(&self, service_id: i32, reason: &ExternalServiceError) {
        let marked = external_services::Entity::update_many()
            .col_expr(external_services::Column::Status, Expr::value("failed"))
            .col_expr(
                external_services::Column::ErrorMessage,
                Expr::value(Some(reason.to_string())),
            )
            .col_expr(
                external_services::Column::UpdatedAt,
                Expr::value(Utc::now()),
            )
            .filter(external_services::Column::Id.eq(service_id))
            .exec(self.db.as_ref())
            .await;
        if let Err(error) = marked {
            error!(
                "Failed to update service {} status to 'failed' after retry: {}",
                service_id, error
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_support::*;
    use crate::services::test_worker::{TestWorker, NO_ROUTE};
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
    use std::sync::Arc;
    use temps_entities::orphaned_service_containers;

    const REMOVED: (&str, &str) = (
        "200 OK",
        r#"{"success":true,"data":{"outcome":"removed"},"error":null}"#,
    );
    const VOLUME_LEFT: (&str, &str) = (
        "200 OK",
        r#"{"success":true,"data":{"outcome":"removed","volumes_left":"'postgres-orders-1_data' (in use)"},"error":null}"#,
    );
    const REPLACED: (&str, &str) = (
        "200 OK",
        r#"{"success":true,"data":{"outcome":"replaced","container_id":"4e34"},"error":null}"#,
    );
    const BROKEN: (&str, &str) = (
        "500 Internal Server Error",
        r#"{"success":false,"data":null,"error":"the daemon is restarting"}"#,
    );

    /// The failed attempt's data member `ordinal` on worker 3, in container
    /// `0{ordinal}d0`.
    fn left(ordinal: i32) -> service_members::Model {
        let mut member = service_member_model(100 + ordinal, ordinal, "replica");
        member.service_id = 7;
        member.node_id = Some(3);
        member.container_name = format!("postgres-orders-{ordinal}");
        member.container_id = Some(format!("0{ordinal}d0"));
        member
    }

    /// No other service has a name of the cluster.
    const NOBODY: Vec<external_services::Model> = Vec::new();

    fn on(role: &str, node_id: Option<i32>) -> ClusterMemberRequest {
        ClusterMemberRequest {
            role: role.to_string(),
            node_id,
        }
    }

    /// Clear members 1 and 2 of the failed attempt from worker 3, whose agent
    /// answers the removal of member 1 with `first` and removes member 2, for a
    /// cluster whose data members go to `rebuilt_on`, with `reserved` as the records
    /// there are by then. The result, and what was written.
    async fn clear(
        first: (&'static str, &'static str),
        rebuilt_on: Option<i32>,
        reserved: Vec<orphaned_service_containers::Model>,
    ) -> (Result<(), ExternalServiceError>, Vec<String>) {
        let worker = TestWorker::answering(move |path| {
            if path.contains("postgres-orders-1") {
                first
            } else {
                REMOVED
            }
        })
        .await;
        let mut mock = MockDatabase::new(DatabaseBackend::Postgres);
        for _ in 0..2 {
            mock = mock
                .append_query_results([vec![worker.node.clone()]])
                .append_query_results([vec![worker.settings.clone()]]);
        }
        if rebuilt_on.is_none() {
            let mut service = encrypted_service_model(7, serde_json::json!({}));
            service.name = "orders".to_string();
            mock = mock.append_query_results([vec![service]]);
        }
        // The record of a container that is left, if one is written.
        if reserved.iter().any(|record| record.id == RECORDED) {
            mock = mock.append_query_results([reserved.clone()]);
        }
        let done = MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        };
        let mock = mock
            .append_query_results([reserved])
            .append_query_results([NOBODY])
            .append_exec_results([done.clone(), done.clone(), done]);
        let db = Arc::new(mock.into_connection());
        let manager = mock_service_manager_with_db(db.clone());
        let rebuilt = [
            on("monitor", None),
            on("primary", rebuilt_on),
            on("replica", rebuilt_on),
        ];
        let result = manager
            .clear_failed_attempt(7, &[left(1), left(2)], &rebuilt, &HashSet::new())
            .await;
        drop(manager);
        let paths = worker.asked();
        assert_eq!(
            paths,
            [
                "/agent/services/postgres-orders-1/containers/01d0",
                "/agent/services/postgres-orders-2/containers/02d0"
            ]
        );
        let written = Arc::try_unwrap(db)
            .expect("database released")
            .into_transaction_log()
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(ToString::to_string)
            .filter(|sql| {
                ["INSERT", "UPDATE", "DELETE"]
                    .iter()
                    .any(|w| sql.starts_with(w))
            })
            .collect();
        (result, written)
    }

    const RECORDED: i32 = 5;

    fn record(id: i32, ordinal: i32) -> orphaned_service_containers::Model {
        orphaned_service_containers::Model {
            id,
            node_id: 3,
            container_name: format!("postgres-orders-{ordinal}"),
            container_id: None,
            service_id: None,
            attempts: 0,
            last_error: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    /// A container that is still there, or whose name another one has, stops a
    /// Retry that needs the worker. The rows stay, that one with the ID it had, so
    /// that the next Retry compares again. The one that was removed is not asked for
    /// under its name once more.
    #[tokio::test]
    async fn a_retry_never_forgets_a_container_that_is_in_its_way() {
        for (answer, reason) in [
            (REPLACED, "belongs to another container"),
            (BROKEN, "the daemon is restarting"),
            (VOLUME_LEFT, "'postgres-orders-1_data' (in use)"),
        ] {
            let (result, written) = clear(answer, Some(3), Vec::new()).await;
            let error = result.expect_err("refused").to_string();
            assert!(error.contains(reason), "{error}");
            let [gone, failed] = &written[..] else {
                panic!("only the two updates: {written:?}");
            };
            assert!(gone.contains(GONE_CONTAINER_ID), "{gone}");
            // Member 1's container is gone too when only its volume is left.
            let ids = if answer == VOLUME_LEFT {
                "IN (101, 102)"
            } else {
                "IN (102)"
            };
            assert!(gone.contains(ids), "{gone}");
            assert!(failed.contains(r#""external_services""#), "{failed}");
            assert!(failed.contains("'failed'") && failed.contains("Retry again"));
        }
    }

    /// A Retry that leaves the worker goes on. What it could not remove there is
    /// recorded with its ID, for no service, in the one transaction that deletes the
    /// rows.
    #[tokio::test]
    async fn a_retry_that_leaves_a_worker_records_what_stays_on_it() {
        for (answer, id) in [(BROKEN, "'01d0'"), (VOLUME_LEFT, GONE_CONTAINER_ID)] {
            let (result, written) = clear(answer, None, vec![record(RECORDED, 1)]).await;
            result.expect("cleared");
            let [recorded, deleted] = &written[..] else {
                panic!("a record and the rows: {written:?}");
            };
            assert!(recorded.starts_with("INSERT"), "{recorded}");
            let values = recorded.split_once("VALUES").expect("values").1;
            assert!(
                values.contains("'postgres-orders-1'") && values.contains(id),
                "{recorded}"
            );
            assert!(!values.contains("postgres-orders-2"), "{recorded}");
            assert!(values.contains("NULL"), "for no service: {recorded}");
            assert!(deleted.starts_with(r#"DELETE FROM "service_members""#));
        }
        // This member's container is gone, and the other one is not Temps' to
        // record.
        let (result, written) = clear(REPLACED, None, Vec::new()).await;
        result.expect("cleared");
        assert_eq!(written.len(), 1, "{written:?}");
        assert!(written[0].starts_with("DELETE"));
    }

    /// An older agent cannot say whether the volume went with the container. The
    /// Retry goes on, on the same worker, and does not give a data member's name to a
    /// new one. The next Retry does not ask for that container by name again.
    #[tokio::test]
    async fn a_retry_reserves_the_name_of_a_volume_that_may_be_left() {
        const UNCHECKED: (&str, &str) = (
            "200 OK",
            r#"{"success":true,"data":"removed","error":null}"#,
        );
        let mut monitor = left(0);
        monitor.role = "monitor".to_string();
        monitor.container_name = "postgres-orders-monitor".to_string();
        let mut asked_before = left(1);
        asked_before.container_id = Some(GONE_CONTAINER_ID.to_string());
        for (leftover, requests) in [
            (vec![monitor, left(1)], 4),
            // A refused Retry marked this one.
            (vec![asked_before], 1),
        ] {
            let worker = TestWorker::answering(|path| {
                if path.contains("/containers/") {
                    NO_ROUTE
                } else {
                    UNCHECKED
                }
            })
            .await;
            let mut service = encrypted_service_model(7, serde_json::json!({}));
            service.name = "orders".to_string();
            let mut mock = MockDatabase::new(DatabaseBackend::Postgres);
            for _ in &leftover {
                mock = mock
                    .append_query_results([vec![worker.node.clone()]])
                    .append_query_results([vec![worker.settings.clone()]]);
            }
            let mock = mock
                .append_query_results([vec![service]])
                .append_query_results([vec![record(RECORDED, 1)]])
                .append_query_results([vec![record(RECORDED, 1)]])
                .append_query_results([NOBODY])
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }]);
            let db = Arc::new(mock.into_connection());
            let manager = mock_service_manager_with_db(db.clone());
            manager
                .clear_failed_attempt(
                    7,
                    &leftover,
                    &[on("monitor", Some(3)), on("primary", Some(3))],
                    &HashSet::new(),
                )
                .await
                .expect("an older agent does not stop it");
            drop(manager);
            assert_eq!(worker.asked().len(), requests, "{:?}", worker.asked());
            let recorded: Vec<String> = Arc::try_unwrap(db)
                .expect("database released")
                .into_transaction_log()
                .iter()
                .flat_map(|transaction| transaction.statements())
                .map(ToString::to_string)
                .filter(|sql| sql.starts_with("INSERT"))
                .collect();
            assert_eq!(recorded.len(), 1, "not the monitor's: {recorded:?}");
            assert!(
                recorded[0].contains("'postgres-orders-1'")
                    && recorded[0].contains(GONE_CONTAINER_ID),
                "{recorded:?}"
            );
        }
    }

    /// The names the new cluster needs are counted beside the new records. When too
    /// few are left the rows stay, with the layout the next Retry builds from.
    #[tokio::test]
    async fn a_retry_out_of_names_is_failed_again() {
        let taken = (1..9).map(|ordinal| record(RECORDED, ordinal)).collect();
        let (result, written) = clear(BROKEN, None, taken).await;
        let error = result.expect_err("no names");
        assert!(
            matches!(error, ExternalServiceError::ClusterPortsUnavailable { .. }),
            "{error:?}"
        );
        let failed = written.last().expect("an update");
        assert!(
            failed.starts_with(r#"UPDATE "external_services""#) && failed.contains("'failed'"),
            "{written:?}"
        );
    }

    /// The rows and the records on a real database: a Retry away from a worker that
    /// does not answer, the names it then has, and the clean-up once the worker is
    /// back.
    #[tokio::test]
    async fn what_a_retry_leaves_is_removed_once_the_worker_is_back() {
        use sea_orm::{ActiveModelTrait, ConnectionTrait, IntoActiveModel, Set};
        use temps_entities::{nodes, settings};

        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("test database setup failed: {error}"),
        };
        let db = test_db.db.clone();
        let manager = mock_service_manager_with_db(db.clone());
        let install = |worker: &TestWorker| {
            let (node, settings) = (worker.node.clone(), worker.settings.clone());
            let db = db.clone();
            async move {
                db.execute_unprepared("DELETE FROM settings").await.unwrap();
                settings::Entity::insert(settings.into_active_model().reset_all())
                    .exec(db.as_ref())
                    .await
                    .expect("settings");
                let node = node.into_active_model().reset_all();
                match nodes::Entity::find_by_id(3).one(db.as_ref()).await.unwrap() {
                    Some(_) => node.update(db.as_ref()).await.expect("the node"),
                    None => node.insert(db.as_ref()).await.expect("the node"),
                };
            }
        };
        let silent = TestWorker::answering(|_| BROKEN).await;
        install(&silent).await;
        let service = external_services::ActiveModel {
            name: Set("orders".to_string()),
            service_type: Set("postgres".to_string()),
            status: Set("creating".to_string()),
            topology: Set("cluster".to_string()),
            ..Default::default()
        };
        let service = service.insert(db.as_ref()).await.expect("a service");
        let mut monitor = left(0);
        monitor.role = "monitor".to_string();
        monitor.container_name = "postgres-orders-monitor".to_string();
        let mut leftover = Vec::new();
        for mut member in [monitor, left(1)] {
            member.service_id = service.id;
            let mut row = member.into_active_model().reset_all();
            row.id = sea_orm::ActiveValue::NotSet;
            leftover.push(row.insert(db.as_ref()).await.expect("a member"));
        }
        let members = || async {
            service_members::Entity::find()
                .all(db.as_ref())
                .await
                .expect("members")
        };
        let records = || async {
            orphaned_service_containers::Entity::find()
                .all(db.as_ref())
                .await
                .expect("records")
        };

        // The same layout again: refused, with nothing forgotten.
        let same = [on("monitor", Some(3)), on("primary", Some(3))];
        manager
            .clear_failed_attempt(service.id, &leftover, &same, &HashSet::new())
            .await
            .expect_err("the worker does not answer");
        assert_eq!(members().await, leftover);
        assert!(records().await.is_empty());
        let refused = external_services::Entity::find_by_id(service.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("the service");
        assert_eq!(refused.status, "failed");
        assert!(refused.error_message.unwrap().contains("Retry again"));

        // Away from that worker.
        let elsewhere = [on("monitor", None), on("primary", None)];
        manager
            .clear_failed_attempt(service.id, &leftover, &elsewhere, &HashSet::new())
            .await
            .expect("cleared");
        assert!(members().await.is_empty());
        let left_there = records().await;
        let mut ids: Vec<_> = left_there
            .iter()
            .map(|record| (record.service_id, record.container_id.as_deref()))
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, [(None, Some("00d0")), (None, Some("01d0"))]);
        let ordinals = |members: [ClusterMemberRequest; 2]| {
            let (db, manager) = (db.clone(), manager.clone());
            async move {
                manager
                    .new_cluster_ordinals(
                        db.as_ref(),
                        service.id,
                        "orders",
                        &members,
                        &HashSet::new(),
                    )
                    .await
            }
        };
        assert_eq!(ordinals(elsewhere.clone()).await.unwrap(), [0, 2]);
        ordinals(same.clone())
            .await
            .expect_err("the old monitor is still on that worker");

        // Back, with an agent that can compare.
        let back = TestWorker::answering(|_| REMOVED).await;
        install(&back).await;
        for record in &left_there {
            manager
                .remove_orphaned_container(record)
                .await
                .expect("removed");
        }
        assert!(records().await.is_empty());
        assert_eq!(ordinals(same).await.unwrap(), [0, 1]);
    }

    /// A member whose container an earlier try removed is not asked for by name on
    /// an agent that cannot take an ID.
    #[tokio::test]
    async fn an_older_agent_is_not_asked_again_for_a_container_that_is_gone() {
        let worker = TestWorker::answering(|_| NO_ROUTE).await;
        let mock = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![worker.node.clone()]])
            .append_query_results([vec![worker.settings.clone()]]);
        let removed = mock_service_manager_with_db(Arc::new(mock.into_connection()))
            .remove_container_of_member(Some(3), "postgres-orders-1", Some(GONE_CONTAINER_ID))
            .await
            .expect("nothing left to remove");
        assert_eq!(removed, RemovedContainer::VolumesNotReported);
        assert_eq!(worker.asked().len(), 1, "{:?}", worker.asked());
    }

    /// A caller that hangs up while the worker is asked does not stop the Retry
    /// between the containers and their rows, nor before the rebuild.
    #[tokio::test]
    async fn a_retry_whose_caller_hangs_up_goes_on() {
        let worker = TestWorker::answering(|_| REMOVED).await;
        let mut service = encrypted_service_model(7, serde_json::json!({}));
        service.name = "orders".to_string();
        service.topology = "cluster".to_string();
        service.status = "failed".to_string();
        let no_records = Vec::<orphaned_service_containers::Model>::new;
        let done = MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        };
        let mock = MockDatabase::new(DatabaseBackend::Postgres)
            // The claim.
            .append_query_results([vec![service.clone()]])
            .append_query_results([Vec::<temps_entities::restore_runs::Model>::new()])
            .append_query_results([vec![left(1)]])
            .append_query_results([vec![worker.node.clone()]])
            .append_query_results([no_records()])
            .append_query_results([NOBODY])
            .append_query_results([vec![service.clone()]])
            // The clean-up.
            .append_query_results([vec![service.clone()]])
            .append_query_results([NOBODY])
            .append_query_results([no_records()])
            .append_query_results([NOBODY])
            .append_query_results([vec![worker.node.clone()]])
            .append_query_results([vec![worker.settings.clone()]])
            .append_query_results([vec![service]])
            .append_query_results([no_records()])
            .append_query_results([NOBODY])
            // The rebuild ends at its first read.
            .append_query_errors([sea_orm::DbErr::Custom("rebuild".to_string())])
            .append_exec_results([done.clone(), done]);
        let mut db = Arc::new(mock.into_connection());
        let manager = mock_service_manager_with_db(db.clone());
        tokio::select! {
            biased;
            () = async {
                while worker.asked().is_empty() {
                    tokio::task::yield_now().await;
                }
            } => {}
            ended = manager.retry_cluster(7, &[]) => panic!("before the worker was asked: {ended:?}"),
        }
        drop(manager);

        // The Retry holds the database until it has ended.
        let mut log = None;
        for _ in 0..500 {
            match Arc::try_unwrap(db) {
                Ok(released) => {
                    log = Some(released.into_transaction_log());
                    break;
                }
                Err(held) => db = held,
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let written: Vec<String> = log
            .expect("the Retry ends")
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(ToString::to_string)
            .filter(|sql| sql.starts_with("UPDATE") || sql.starts_with("DELETE"))
            .collect();
        let [.., deleted, failed] = &written[..] else {
            panic!("{written:?}");
        };
        assert!(
            deleted.starts_with(r#"DELETE FROM "service_members""#),
            "{written:?}"
        );
        assert!(
            failed.starts_with(r#"UPDATE "external_services""#) && failed.contains("rebuild"),
            "the rebuild was started, and its end recorded: {written:?}"
        );
    }
}
