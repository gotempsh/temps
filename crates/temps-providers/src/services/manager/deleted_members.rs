// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Removing the containers of cluster members whose rows are deleted already.
//!
//! No row holds such a member's name any more. A data volume that is left would
//! be mounted by the next member that gets the name. So the container is
//! recorded first, when its cluster is deleted in the transaction that deletes
//! the rows. The record reserves the name, and goes only once the container and
//! its volume are gone. Whatever stops the removal before that, a failed
//! database write or a restart of this server included, leaves the rest of the
//! work on record for `pending_removals`.

use std::collections::HashMap;

use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QuerySelect};
use temps_core::retry::RetryConfig;
use temps_entities::{orphaned_service_containers, service_members};
use temps_service_protocol::removal::GONE_CONTAINER_ID;
use tracing::{debug, error, warn};

use super::member_container::{known, RemovedContainer};
use super::node_loss::{LostNode, OrphanedServiceContainer};
use crate::services::cluster_state::is_role_monitor;
use crate::services::{ExternalServiceError, ExternalServiceManager, ServiceDeletion};

/// The record of each deleted member's container, by member ID.
pub(super) type LeftContainers = HashMap<i32, orphaned_service_containers::Model>;

impl ExternalServiceManager {
    /// Look up the container ID of each of `members` that has none, before cluster
    /// `service_id` is deleted: the answer to its create was lost, and the
    /// container may run all the same. While the row holds the name it can still be
    /// told whose container that is. One that has no container keeps no ID.
    ///
    /// A worker that does not answer refuses the deletion, with nothing changed.
    /// One in `lost_nodes`, and this host, are not asked.
    pub(super) async fn identify_deleted_members(
        &self,
        service_id: i32,
        members: &mut [service_members::Model],
        lost_nodes: &HashMap<i32, LostNode>,
    ) -> Result<(), ExternalServiceError> {
        for member in members {
            let Some(node_id) = member.node_id else {
                continue;
            };
            if known(member.container_id.as_deref()).is_some() || lost_nodes.contains_key(&node_id)
            {
                continue;
            }
            let name = &member.container_name;
            let found = match self.get_remote_client(node_id).await {
                Ok(client) => client.service_status(name).await,
                Err(error) => Err(error),
            };
            let found = found.map_err(|error| ExternalServiceError::DeletionFailed {
                id: service_id,
                reason: format!(
                    "Nothing was deleted: container '{name}' could not be looked up on node \
                     {node_id}. Delete the service again once the node answers: {error}"
                ),
            })?;
            member.container_id = found.container_id;
        }
        Ok(())
    }

    /// The member rows of cluster `service_id` as they are now, locked until `conn`
    /// has deleted them, which its caller does next. One may have changed since
    /// `identified` was read: a create stored its container's ID, which counts, or
    /// a member was added or removed. One without an ID has the one that was
    /// looked up. If it was added since, nobody looked: it refuses the deletion,
    /// which finds it when it is sent again.
    ///
    /// A create that is still to store its ID waits for the lock, then finds no row
    /// and removes its own container.
    pub(super) async fn lock_deleted_members<C: sea_orm::ConnectionTrait>(
        conn: &C,
        service_id: i32,
        identified: Vec<service_members::Model>,
    ) -> Result<Vec<service_members::Model>, ExternalServiceError> {
        let mut looked_up: HashMap<i32, Option<String>> = identified
            .into_iter()
            .map(|member| (member.id, member.container_id))
            .collect();
        let mut members = service_members::Entity::find()
            .filter(service_members::Column::ServiceId.eq(service_id))
            .lock_exclusive()
            .all(conn)
            .await?;
        for member in &mut members {
            if known(member.container_id.as_deref()).is_some() {
                continue;
            }
            member.container_id = match looked_up.remove(&member.id) {
                Some(found) => found,
                None if member.node_id.is_none() => None,
                None => {
                    return Err(ExternalServiceError::DeletionFailed {
                        id: service_id,
                        reason: format!(
                            "Nothing was deleted: member '{}' was added meanwhile, and whether it \
                             has a container is not known. Delete the service again",
                            member.container_name
                        ),
                    })
                }
            };
        }
        Ok(members)
    }

    /// Store the ID of the container just created for `member` of a new cluster.
    /// If the cluster was deleted meanwhile no row holds the container's name: it
    /// is recorded instead, and the error has the caller remove it.
    pub(super) async fn store_created_container(
        &self,
        member: &service_members::Model,
        container_id: &str,
    ) -> Result<(), ExternalServiceError> {
        let stored = service_members::Entity::update_many()
            .col_expr(
                service_members::Column::ContainerId,
                Expr::value(container_id),
            )
            .filter(service_members::Column::Id.eq(member.id))
            .exec(self.db.as_ref())
            .await?;
        if stored.rows_affected > 0 {
            return Ok(());
        }
        let name = &member.container_name;
        self.record_container_without_a_row(member.node_id, name, container_id)
            .await?;
        Err(ExternalServiceError::InitializationFailed {
            id: member.service_id,
            reason: format!("the cluster was deleted while container '{name}' was being created"),
        })
    }

    /// Record the containers of `members`, whose rows `conn` deletes in the same
    /// transaction. One on a node in `lost_nodes` is only reported, as left
    /// there, and one on this host has no record.
    ///
    /// The record never leads to a removal by name: a member that has no container
    /// ([`Self::identify_deleted_members`]) gets [`GONE_CONTAINER_ID`], which stands
    /// for its volume alone.
    pub(super) async fn record_deleted_members<C: sea_orm::ConnectionTrait>(
        conn: &C,
        members: &[service_members::Model],
        lost_nodes: &HashMap<i32, LostNode>,
    ) -> Result<LeftContainers, ExternalServiceError> {
        let mut records = LeftContainers::new();
        for member in members {
            if member
                .node_id
                .is_some_and(|id| lost_nodes.contains_key(&id))
            {
                continue;
            }
            let record = Self::record_left_container(
                conn,
                member.node_id,
                &member.container_name,
                Some(known(member.container_id.as_deref()).unwrap_or(GONE_CONTAINER_ID)),
                None,
            )
            .await?;
            records.extend(record.map(|record| (member.id, record)));
        }
        Ok(records)
    }

    /// Remove the containers of `members`, all that were in deleted cluster
    /// `service_id`, each recorded in `records`. One on a node in `lost_nodes` is
    /// added to `deletion` as left there. Best effort: what could not be removed,
    /// each with the reason.
    pub(super) async fn remove_containers_of_deleted_members(
        &self,
        service_id: i32,
        members: &[service_members::Model],
        lost_nodes: &HashMap<i32, LostNode>,
        records: &LeftContainers,
        deletion: &mut ServiceDeletion,
    ) -> Vec<String> {
        let mut errors = Vec::new();

        for member in members {
            if let Some(node_id) = member.node_id {
                // An offline node's agent would only time out: record
                // the member's container as left on it instead.
                if let Some(lost) = lost_nodes.get(&node_id).cloned() {
                    warn!(
                        service_id,
                        member_id = member.id,
                        node_id,
                        node_name = %lost.node_name,
                        container = %member.container_name,
                        "Node is offline; not removing the cluster member's container, \
                         recording it as orphaned"
                    );
                    deletion.orphaned_containers.push(OrphanedServiceContainer {
                        node_id,
                        node_name: lost.node_name,
                        container_name: member.container_name.clone(),
                        legacy_container_name: None,
                    });
                    continue;
                }
            }
            let removed = self
                .remove_container_of_member(
                    member.node_id,
                    &member.container_name,
                    member.container_id.as_deref(),
                )
                .await;
            if let (Ok(removed), Some(record)) = (&removed, records.get(&member.id)) {
                let monitor = is_role_monitor(&member.role);
                self.settle_left_container(record, monitor, removed).await;
            }
            match removed {
                Ok(RemovedContainer::Gone { volumes_left: None }) => {}
                Ok(RemovedContainer::Gone {
                    volumes_left: Some(volumes),
                }) => warn!(
                    service_id,
                    node_id = ?member.node_id,
                    "Failed to remove the data volume of '{}': {}", member.container_name, volumes
                ),
                Ok(RemovedContainer::VolumesNotReported) => warn!(
                    service_id,
                    node_id = ?member.node_id,
                    "Removed container '{}', but its node's agent is too old to report \
                     whether a data volume was left; update the agent",
                    member.container_name
                ),
                // There is nothing local to clean up here: that's
                // expected (control-plane profile), not a failure.
                Ok(RemovedContainer::NoLocalDaemon) => debug!(
                    container_name = %member.container_name,
                    "No local Docker daemon in this process; skipping local cleanup for member"
                ),
                Err(e) => {
                    let msg = match member.node_id {
                        Some(node_id) => format!(
                            "Failed to remove remote container '{}' on node {}: {}",
                            member.container_name, node_id, e
                        ),
                        None => format!(
                            "Failed to remove local container '{}': {}",
                            member.container_name, e
                        ),
                    };
                    error!("{}", msg);
                    errors.push(msg);
                }
            }
        }
        errors
    }

    /// Record container `container_id` of a member whose row turned out to be
    /// deleted, before it is removed. Tried again for a moment: nothing else
    /// knows of the container.
    pub(super) async fn record_container_without_a_row(
        &self,
        node_id: Option<i32>,
        container_name: &str,
        container_id: &str,
    ) -> Result<Option<orphaned_service_containers::Model>, ExternalServiceError> {
        RetryConfig::default()
            .retry(|| {
                Self::record_left_container(
                    self.db.as_ref(),
                    node_id,
                    container_name,
                    Some(container_id),
                    None,
                )
            })
            .await
    }

    /// Settle `record` of a deleted member's container by what its removal left:
    /// it goes with the data volume, and otherwise stands for the volume alone. A
    /// write that fails leaves the record as it is, which `pending_removals` then
    /// settles.
    ///
    /// An agent too old to say is taken at its word for a `monitor`, whose name
    /// is fixed: reserving it would refuse a new cluster of the same name on that
    /// worker until the agent is updated.
    pub(super) async fn settle_left_container(
        &self,
        record: &orphaned_service_containers::Model,
        monitor: bool,
        removed: &RemovedContainer,
    ) {
        let settled = match removed {
            RemovedContainer::Gone { volumes_left: None } => self.close_record(record).await,
            RemovedContainer::VolumesNotReported if monitor => self.close_record(record).await,
            RemovedContainer::Gone {
                volumes_left: Some(_),
            }
            | RemovedContainer::VolumesNotReported => self.record_container_gone(record).await,
            RemovedContainer::NoLocalDaemon => Ok(()),
        };
        if let Err(error) = settled {
            warn!(
                node_id = record.node_id,
                container = %record.container_name,
                %error,
                "Could not update the record of a deleted cluster member's container; its clean-up \
                 is tried again later"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_support::*;
    use crate::services::test_worker::{TestWorker, NO_ROUTE};
    use chrono::Utc;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
    use std::sync::Arc;

    type Answer = (&'static str, &'static str);

    /// A worker's answers to the removal by ID and to the one by name.
    const REMOVED: [Answer; 2] = [
        (
            "200 OK",
            r#"{"success":true,"data":{"outcome":"removed"},"error":null}"#,
        ),
        NO_ROUTE,
    ];
    const VOLUME_LEFT: [Answer; 2] = [
        (
            "200 OK",
            r#"{"success":true,"data":{"outcome":"removed","volumes_left":"in use"},"error":null}"#,
        ),
        NO_ROUTE,
    ];
    const OLDER_AGENT: [Answer; 2] = [
        NO_ROUTE,
        (
            "200 OK",
            r#"{"success":true,"data":"removed","error":null}"#,
        ),
    ];
    const BROKEN: [Answer; 2] = [
        (
            "500 Internal Server Error",
            r#"{"success":false,"data":null,"error":"the daemon is restarting"}"#,
        ),
        NO_ROUTE,
    ];

    /// Member `ordinal` of cluster 7, `orders`, on worker 3.
    fn member(ordinal: i32, role: &str) -> service_members::Model {
        let mut member = service_member_model(100 + ordinal, ordinal, role);
        member.node_id = Some(3);
        member.container_name = match role {
            "monitor" => "postgres-orders-monitor".to_string(),
            _ => format!("postgres-orders-{ordinal}"),
        };
        member.container_id = Some(format!("0{ordinal}d0"));
        member
    }

    /// The record of `member`'s container.
    fn record_of(member: &service_members::Model) -> orphaned_service_containers::Model {
        orphaned_service_containers::Model {
            id: member.id + 400,
            node_id: 3,
            container_name: member.container_name.clone(),
            container_id: member.container_id.clone(),
            service_id: None,
            attempts: 0,
            last_error: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    /// What `db` was sent to write, once its manager is gone.
    fn written(db: Arc<sea_orm::DatabaseConnection>) -> Vec<String> {
        Arc::try_unwrap(db)
            .expect("database released")
            .into_transaction_log()
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(ToString::to_string)
            .filter(|sql| !sql.starts_with("SELECT"))
            .collect()
    }

    /// Remove the monitor (record 500) and data member 1 (record 501) of deleted
    /// cluster 7 from worker 3, which gives `answers`: what could not be removed,
    /// and what was written.
    async fn remove(answers: [Answer; 2]) -> (Vec<String>, Vec<String>) {
        let worker =
            TestWorker::answering(move |path| answers[usize::from(!path.contains("/containers/"))])
                .await;
        let members = [member(0, "monitor"), member(1, "replica")];
        let records = members
            .iter()
            .map(|member| (member.id, record_of(member)))
            .collect();
        let mut mock = MockDatabase::new(DatabaseBackend::Postgres);
        for _ in &members {
            mock = mock
                .append_query_results([vec![worker.node.clone()]])
                .append_query_results([vec![worker.settings.clone()]])
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }]);
        }
        let db = Arc::new(mock.into_connection());
        let manager = mock_service_manager_with_db(db.clone());
        let errors = manager
            .remove_containers_of_deleted_members(
                7,
                &members,
                &HashMap::new(),
                &records,
                &mut ServiceDeletion::default(),
            )
            .await;
        drop(manager);
        (errors, written(db))
    }

    /// The record of a container that is gone with its volume goes too. While a
    /// volume is left it stays, for the volume alone, and keeps the name from a new
    /// member. An older agent, which cannot say, reserves a data member's name and
    /// not the monitor's fixed one.
    #[tokio::test]
    async fn a_deleted_clusters_left_volume_reserves_its_name() {
        const CLOSED: &str = "DELETE FROM";
        const VOLUME_ONLY: &str = "UPDATE";
        for (answers, expected) in [
            (REMOVED, [CLOSED, CLOSED]),
            (VOLUME_LEFT, [VOLUME_ONLY, VOLUME_ONLY]),
            (OLDER_AGENT, [CLOSED, VOLUME_ONLY]),
        ] {
            let (errors, written) = remove(answers).await;
            assert!(errors.is_empty(), "{errors:?}");
            assert_eq!(written.len(), 2, "{written:?}");
            for ((sql, expected), record) in written.iter().zip(expected).zip([500, 501]) {
                assert!(
                    sql.starts_with(&format!(r#"{expected} "orphaned_service_containers""#)),
                    "{sql}"
                );
                assert!(sql.contains(&format!(r#""id" = {record}"#)), "{sql}");
                assert_eq!(sql.contains(GONE_CONTAINER_ID), expected == VOLUME_ONLY);
            }
        }
    }

    /// A container that could not be removed is reported, as before, for every
    /// member, and its record stays for the next try.
    #[tokio::test]
    async fn a_deleted_clusters_container_that_stays_is_reported() {
        let (errors, written) = remove(BROKEN).await;
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[1].contains("postgres-orders-1"), "{errors:?}");
        assert!(errors[1].contains("the daemon is restarting"), "{errors:?}");
        assert!(written.is_empty(), "{written:?}");
    }

    /// A member that has no container is recorded for its volume alone, so nothing
    /// is removed by name later. One on this host, and one on a lost
    /// node, have no record.
    #[tokio::test]
    async fn a_deleted_clusters_record_never_asks_by_name() {
        let known = member(1, "primary");
        let mut unknown = member(2, "replica");
        unknown.container_id = None;
        let mut here = member(3, "replica");
        here.node_id = None;
        let mut lost = member(4, "replica");
        lost.node_id = Some(4);
        let lost_nodes = HashMap::from([(
            4,
            LostNode {
                node_id: 4,
                node_name: "worker-4".to_string(),
            },
        )]);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![record_of(&known)], vec![record_of(&unknown)]])
                .into_connection(),
        );
        let records = ExternalServiceManager::record_deleted_members(
            db.as_ref(),
            &[known, unknown, here, lost],
            &lost_nodes,
        )
        .await
        .expect("recorded");
        let mut recorded: Vec<_> = records.into_keys().collect();
        recorded.sort_unstable();
        assert_eq!(recorded, [101, 102]);
        let written = written(db);
        assert_eq!(written.len(), 2, "{written:?}");
        assert!(written[0].contains("'01d0'"), "{written:?}");
        assert!(
            written[1].contains("'postgres-orders-2'") && written[1].contains(GONE_CONTAINER_ID),
            "{written:?}"
        );
    }

    /// A member without a container ID may have a container: its worker is asked
    /// before the row goes. One that does not answer refuses the deletion.
    #[tokio::test]
    async fn a_deleted_clusters_unknown_container_is_looked_up() {
        const FOUND: Answer = (
            "200 OK",
            r#"{"success":true,"data":{"container_name":"postgres-orders-2","container_id":"02d0","running":true,"health":null},"error":null}"#,
        );
        const NONE: Answer = (
            "200 OK",
            r#"{"success":true,"data":{"container_name":"postgres-orders-2","container_id":null,"running":false,"health":null},"error":null}"#,
        );
        for (answer, expected) in [
            (FOUND, Some(Some("02d0"))),
            (NONE, Some(None)),
            (BROKEN[0], None),
        ] {
            let worker = TestWorker::answering(move |_| answer).await;
            let mock = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![worker.node.clone()]])
                .append_query_results([vec![worker.settings.clone()]]);
            let manager = mock_service_manager_with_db(Arc::new(mock.into_connection()));
            let mut here = member(3, "replica");
            (here.node_id, here.container_id) = (None, None);
            let mut lost = member(4, "replica");
            (lost.node_id, lost.container_id) = (Some(4), None);
            // As a create that reported no ID stored it.
            let mut unknown = member(2, "replica");
            unknown.container_id = Some(String::new());
            let mut members = [member(1, "primary"), here, lost, unknown];
            let lost_nodes = HashMap::from([(
                4,
                LostNode {
                    node_id: 4,
                    node_name: "worker-4".to_string(),
                },
            )]);
            let result = manager
                .identify_deleted_members(7, &mut members, &lost_nodes)
                .await;
            assert_eq!(
                worker.asked(),
                ["/agent/services/postgres-orders-2/status"],
                "only the member without an ID"
            );
            assert_eq!(members[0].container_id.as_deref(), Some("01d0"));
            match expected {
                Some(id) => {
                    result.expect("an answer");
                    assert_eq!(members[3].container_id.as_deref(), id);
                }
                None => {
                    let error = result.expect_err("no answer").to_string();
                    assert!(error.contains("'postgres-orders-2'"), "{error}");
                    assert!(error.contains("Nothing was deleted"), "{error}");
                }
            }
        }
    }

    /// The rows as they are when they are deleted: an ID stored since counts, the
    /// one looked up otherwise. A member on a worker that was added since, and has
    /// no ID, refuses the deletion.
    #[tokio::test]
    async fn a_deleted_clusters_members_are_the_ones_it_has_by_then() {
        let without_id = |ordinal: i32| {
            let mut member = member(ordinal, "replica");
            member.container_id = None;
            member
        };
        let mut here = without_id(6);
        here.node_id = None;
        let identified = vec![member(1, "primary"), member(2, "replica"), without_id(3)];
        let stored_since = member(3, "replica");
        let now = [without_id(2), stored_since, member(5, "replica"), here];
        for (added, expected) in [
            (None, Some(["02d0", "03d0", "05d0", ""])),
            (Some(without_id(4)), None),
        ] {
            let rows: Vec<_> = now.iter().cloned().chain(added).collect();
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([rows])
                .into_connection();
            let result =
                ExternalServiceManager::lock_deleted_members(&db, 7, identified.clone()).await;
            let sql = db.into_transaction_log()[0].statements()[0].to_string();
            assert!(sql.ends_with("FOR UPDATE"), "{sql}");
            match expected {
                Some(ids) => {
                    let members = result.expect("every member is known");
                    let found: Vec<_> = members
                        .iter()
                        .map(|member| member.container_id.as_deref().unwrap_or_default())
                        .collect();
                    assert_eq!(found, ids);
                }
                None => {
                    let error = result.expect_err("added since").to_string();
                    assert!(error.contains("'postgres-orders-4'"), "{error}");
                    assert!(error.contains("Nothing was deleted"), "{error}");
                }
            }
        }
    }

    /// A container created for a cluster that was deleted meanwhile is recorded, and
    /// its create fails, which removes it.
    #[tokio::test]
    async fn a_container_created_for_a_deleted_cluster_is_recorded() {
        for rows in [1, 0] {
            let created = member(1, "primary");
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_exec_results([MockExecResult {
                        last_insert_id: 0,
                        rows_affected: rows,
                    }])
                    .append_query_results([vec![record_of(&created)]])
                    .into_connection(),
            );
            let manager = mock_service_manager_with_db(db.clone());
            let result = manager.store_created_container(&created, "01d0").await;
            drop(manager);
            let written = written(db);
            if rows == 1 {
                result.expect("stored");
                assert_eq!(written.len(), 1, "{written:?}");
                continue;
            }
            let error = result.expect_err("no row").to_string();
            assert!(error.contains("'postgres-orders-1'"), "{error}");
            assert_eq!(written.len(), 2, "{written:?}");
            assert!(
                written[1].starts_with(r#"INSERT INTO "orphaned_service_containers""#)
                    && written[1].contains("'01d0'"),
                "{written:?}"
            );
        }
    }

    /// The whole deletion on a real database. The rows go only together with the
    /// records, and before the worker is asked to remove anything. What it leaves
    /// keeps its name until a later pass has cleared it, also where Temps did not
    /// know the container's ID.
    #[tokio::test]
    async fn a_deleted_clusters_rows_go_only_with_their_records() {
        use crate::services::ClusterMemberRequest;
        use sea_orm::{ActiveModelTrait, ConnectionTrait, IntoActiveModel, Set};
        use temps_entities::{external_services, nodes, settings};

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
        // Removes the monitor, leaves the volume of member 1 and all of member 2.
        // Once it answers it finds member 1's container, and none for member 2 yet.
        let answers = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let up = answers.clone();
        let worker = TestWorker::answering(move |path| {
            if path.ends_with("/status") && up.load(std::sync::atomic::Ordering::SeqCst) {
                let answer = if path.contains("postgres-orders-1/") {
                    r#"{"success":true,"data":{"container_name":"postgres-orders-1","container_id":"01d0","running":true,"health":null},"error":null}"#
                } else {
                    r#"{"success":true,"data":{"container_name":"postgres-orders-2","container_id":null,"running":false,"health":null},"error":null}"#
                };
                ("200 OK", answer)
            } else if path.contains("postgres-orders-1/") {
                VOLUME_LEFT[0]
            } else if path.contains("postgres-orders-2/") {
                BROKEN[0]
            } else {
                REMOVED[0]
            }
        })
        .await;
        db.execute_unprepared("DELETE FROM settings").await.unwrap();
        settings::Entity::insert(worker.settings.clone().into_active_model().reset_all())
            .exec(db.as_ref())
            .await
            .expect("settings");
        nodes::Entity::insert(worker.node.clone().into_active_model().reset_all())
            .exec(db.as_ref())
            .await
            .expect("the node");
        let config = manager
            .encryption_service
            .encrypt_string(r#"{"database":"app","username":"app"}"#)
            .expect("encrypted");
        let service = external_services::ActiveModel {
            name: Set("orders".to_string()),
            service_type: Set("postgres".to_string()),
            status: Set("running".to_string()),
            topology: Set("cluster".to_string()),
            config: Set(Some(config)),
            ..Default::default()
        };
        let service = service.insert(db.as_ref()).await.expect("a service");
        for mut member in [
            member(0, "monitor"),
            member(1, "primary"),
            member(2, "replica"),
        ] {
            member.service_id = service.id;
            let mut row = member.into_active_model().reset_all();
            row.id = sea_orm::ActiveValue::NotSet;
            if row.role.as_ref() != "monitor" {
                row.container_id = Set(None);
            }
            row.insert(db.as_ref()).await.expect("a member");
        }
        let records = || async {
            let mut records = orphaned_service_containers::Entity::find()
                .all(db.as_ref())
                .await
                .expect("records");
            records.sort_by(|a, b| a.container_name.cmp(&b.container_name));
            records
        };

        // The create of member 2 stores its container's ID after the look-up, while
        // the deletion is under way.
        db.execute_unprepared(
            "CREATE FUNCTION store_id() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
             UPDATE service_members SET container_id = '02d0' \
             WHERE container_name = 'postgres-orders-2'; RETURN NULL; END $$; \
             CREATE TRIGGER store_id BEFORE DELETE ON project_services \
             FOR EACH STATEMENT EXECUTE FUNCTION store_id()",
        )
        .await
        .unwrap();

        // The worker cannot say whether member 1 has a container.
        let kept = || async {
            let members = service_members::Entity::find()
                .all(db.as_ref())
                .await
                .expect("members");
            assert_eq!(members.len(), 3);
        };
        let look_up = "/agent/services/postgres-orders-1/status";
        let and_the_other = "/agent/services/postgres-orders-2/status";
        let error = manager
            .delete_service(service.id)
            .await
            .expect_err("no answer");
        assert!(error.to_string().contains("postgres-orders-1"), "{error}");
        assert_eq!(worker.asked(), [look_up]);
        kept().await;
        answers.store(true, std::sync::atomic::Ordering::SeqCst);

        // The records cannot be written: nothing is deleted, and nothing removed.
        db.execute_unprepared(
            "ALTER TABLE orphaned_service_containers ADD CONSTRAINT no_records CHECK (false)",
        )
        .await
        .unwrap();
        manager
            .delete_service(service.id)
            .await
            .expect_err("no records");
        assert_eq!(worker.asked(), [look_up, look_up, and_the_other]);
        kept().await;
        db.execute_unprepared("ALTER TABLE orphaned_service_containers DROP CONSTRAINT no_records")
            .await
            .unwrap();

        let error = manager
            .delete_service(service.id)
            .await
            .expect_err("member 2 stays");
        assert!(error.to_string().contains("postgres-orders-2"), "{error}");
        let mut removals = worker.asked().split_off(5);
        removals.sort_unstable();
        assert_eq!(
            removals,
            [
                "/agent/services/postgres-orders-1/containers/01d0",
                "/agent/services/postgres-orders-2/containers/02d0",
                "/agent/services/postgres-orders-monitor/containers/00d0",
            ]
        );
        let deleted = external_services::Entity::find_by_id(service.id)
            .one(db.as_ref())
            .await
            .unwrap();
        assert!(deleted.is_none(), "{deleted:?}");
        let left = records().await;
        let names: Vec<_> = left
            .iter()
            .map(|record| {
                (
                    record.container_name.as_str(),
                    record.container_id.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            names,
            [
                ("postgres-orders-1", Some(GONE_CONTAINER_ID)),
                ("postgres-orders-2", Some("02d0")),
            ]
        );
        let ordinals = || async {
            let on_worker = |role: &str| ClusterMemberRequest {
                role: role.to_string(),
                node_id: Some(3),
            };
            manager
                .new_cluster_ordinals(
                    db.as_ref(),
                    service.id + 1,
                    "orders",
                    &[on_worker("monitor"), on_worker("primary")],
                    &std::collections::HashSet::new(),
                )
                .await
                .expect("names")
        };
        assert_eq!(ordinals().await, [0, 3]);

        // Later, with the worker's daemon up again.
        let back = TestWorker::answering(|_| REMOVED[0]).await;
        db.execute_unprepared("DELETE FROM settings").await.unwrap();
        settings::Entity::insert(back.settings.clone().into_active_model().reset_all())
            .exec(db.as_ref())
            .await
            .expect("settings");
        let node = back.node.clone().into_active_model().reset_all();
        node.update(db.as_ref()).await.expect("the node");
        for record in &left {
            manager
                .remove_orphaned_container(record)
                .await
                .expect("removed");
        }
        assert!(records().await.is_empty());
        assert_eq!(ordinals().await, [0, 1]);
    }
}
