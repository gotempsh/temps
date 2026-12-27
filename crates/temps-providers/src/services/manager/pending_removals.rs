// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Finishing what cluster member removals left behind (F-ha-15).
//!
//! A removal that cannot reach the member's container on a lost node
//! finishes the member anyway (its row goes, so the dead node can be
//! deleted) and records the container in `orphaned_service_containers`,
//! keyed by node and container name. A removal whose worker refused or did
//! not answer keeps the member as `removing` and answers 409 for a retry.
//!
//! [`ExternalServiceManager::finish_member_removals_on_recovered_nodes`]
//! runs both down once the node heartbeats again: it removes the recorded
//! containers (and their data volumes), once the cluster's monitor is known
//! not to list their member any more, and retries the kept removals, so a
//! node that comes back does not keep running a member Temps no longer
//! tracks. Deleting the node drops its records instead. The node health
//! loop runs it as its own task, never inline with failover detection.
//!
//! A recorded name stays reserved until its container is removed:
//! `add_cluster_member` never gives it to a new member
//! (`next_member_ordinal`), so a container under that name on that node is
//! always the removed member's, and a replacement, added or failed, never
//! cancels the cleanup.

use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::{
    ColumnTrait, Condition, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set,
    TransactionTrait,
};
use temps_entities::{nodes, orphaned_service_containers, service_members};
use temps_providers_postgres::cluster_membership::MonitorDrop;
use tracing::{info, warn};

use super::cluster_members::{
    confirm_failed_drop, ordinal_in_name, DropSteps, ForcedDrop, MemberDrop, MonitorListing,
};
use super::node_loss::{LOST_NODE_RECOVERY_HEARTBEAT_SECS, NODE_STATUS_OFFLINE};
use crate::services::{ExternalServiceError, ExternalServiceManager, MEMBER_REMOVING_STATUS};

/// How long a kept removal or a recorded container waits before it is
/// tried again. A removal in flight marks its member when it holds it
/// (`updated_at`), so it is never raced, and a try that fails waits as
/// long again.
pub const PENDING_REMOVAL_RETRY_AFTER_SECS: i64 = 120;

/// How many kept removals, and how many recorded containers, one pass
/// tries; each is bounded on its own, so a pass stays bounded too.
pub const PENDING_REMOVALS_PER_PASS: u64 = 5;

/// What one pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FinishedMemberRemovals {
    /// Kept removals finished: the member's container and row are gone.
    pub finished: u64,
    /// Recorded containers removed from nodes that came back.
    pub containers_removed: u64,
    /// What is still left, as `(member or record id, why)`; tried later.
    pub still_pending: Vec<(i32, String)>,
}

/// The nodes that are back: not offline, no failover stamp, and a
/// heartbeat within [`LOST_NODE_RECOVERY_HEARTBEAT_SECS`] of `now`.
fn recovered_nodes(now: DateTime<Utc>) -> sea_orm::sea_query::SelectStatement {
    sea_orm::sea_query::Query::select()
        .column(nodes::Column::Id)
        .from(nodes::Entity)
        .and_where(nodes::Column::Status.ne(NODE_STATUS_OFFLINE))
        .and_where(nodes::Column::FailoverAt.is_null())
        .and_where(
            nodes::Column::LastHeartbeat
                .gte(now - chrono::Duration::seconds(LOST_NODE_RECOVERY_HEARTBEAT_SECS)),
        )
        .to_owned()
}

/// The member rows that hold the container name of `orphan` on its node: what a
/// removal by that name there would reach.
fn holds_its_container_name(orphan: &orphaned_service_containers::Model) -> Condition {
    Condition::all()
        .add(service_members::Column::NodeId.eq(orphan.node_id))
        .add(service_members::Column::ContainerName.eq(orphan.container_name.clone()))
}

/// The member rows that hold the name of recorded container `orphan`: under its
/// container name on its node, or, in the service it belonged to, on any node
/// under that name or the ordinal it ends in (the monitor's name for a member
/// of an older cluster, `node-N`, comes from the ordinal).
fn holds_the_name_of(orphan: &orphaned_service_containers::Model) -> Condition {
    let same_name = || service_members::Column::ContainerName.eq(orphan.container_name.clone());
    let holders = Condition::any().add(holds_its_container_name(orphan));
    let Some(service_id) = orphan.service_id else {
        return holders;
    };
    let mut known_by_it = Condition::any().add(same_name());
    if let Some(ordinal) = ordinal_in_name(&orphan.container_name) {
        known_by_it = known_by_it.add(service_members::Column::Ordinal.eq(ordinal));
    }
    holders.add(
        Condition::all()
            .add(service_members::Column::ServiceId.eq(service_id))
            .add(known_by_it),
    )
}

/// The monitor of service `service_id`, if it was built after `orphan` was
/// recorded. Only building the whole cluster writes a monitor's row, and an
/// in-place restore or a retry removes the previous cluster first, so the
/// monitor the recorded member was registered with is gone.
fn monitor_built_since(
    service_id: i32,
    orphan: &orphaned_service_containers::Model,
) -> sea_orm::Select<service_members::Entity> {
    service_members::Entity::find()
        .filter(service_members::Column::ServiceId.eq(service_id))
        .filter(service_members::Column::Role.eq("monitor"))
        .filter(service_members::Column::CreatedAt.gt(orphan.created_at))
}

/// Drop a member whose row is already gone and whose node is back. The
/// monitor is read before anything is asked of it: the member runs again, so
/// one it still lists is dropped as any running standby is, and never while
/// it is the primary.
pub(super) async fn drop_orphan(steps: &impl DropSteps) -> Result<(), String> {
    match steps.listing().await {
        MonitorListing::Absent => return Ok(()),
        MonitorListing::Unreadable(reason) => return Err(reason),
        MonitorListing::Primary => {
            return Err(
                "the monitor reports it as the primary: trigger a failover first".to_string(),
            )
        }
        MonitorListing::Standby { .. } => {}
    }
    match steps.drop_member(MonitorDrop::Graceful).await {
        Ok(_) => Ok(()),
        Err(failure) => confirm_failed_drop(steps, ForcedDrop::OnceStopped, failure)
            .await
            .map(|_| ())
            .map_err(|failure| failure.to_string()),
    }
}

impl ExternalServiceManager {
    /// Delete removed `member`'s row and record its container, on a lost
    /// node, in one transaction: the member is finished, and its container
    /// is removed once the node comes back. A container recorded before
    /// under the same name on that node is recorded afresh.
    pub(crate) async fn delete_member_recording_its_container(
        &self,
        member: &service_members::Model,
    ) -> Result<(), ExternalServiceError> {
        let Some(node_id) = member.node_id else {
            service_members::Entity::delete_by_id(member.id)
                .exec(self.db.as_ref())
                .await?;
            return Ok(());
        };
        let txn = self.db.begin().await?;
        orphaned_service_containers::Entity::insert(orphaned_service_containers::ActiveModel {
            node_id: Set(node_id),
            container_name: Set(member.container_name.clone()),
            service_id: Set(Some(member.service_id)),
            attempts: Set(0),
            last_error: Set(None),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        })
        .on_conflict(
            OnConflict::columns([
                orphaned_service_containers::Column::NodeId,
                orphaned_service_containers::Column::ContainerName,
            ])
            .update_columns([
                orphaned_service_containers::Column::ServiceId,
                orphaned_service_containers::Column::Attempts,
                orphaned_service_containers::Column::LastError,
                // What [`monitor_built_since`] compares with: this member's
                // cluster may have been built after the earlier record.
                orphaned_service_containers::Column::CreatedAt,
                orphaned_service_containers::Column::UpdatedAt,
            ])
            .to_owned(),
        )
        .exec(&txn)
        .await?;
        service_members::Entity::delete_by_id(member.id)
            .exec(&txn)
            .await?;
        txn.commit().await?;
        Ok(())
    }

    /// The data members kept as being removed whose node is back, untouched
    /// for [`PENDING_REMOVAL_RETRY_AFTER_SECS`], oldest first, at most
    /// [`PENDING_REMOVALS_PER_PASS`].
    pub(crate) async fn pending_member_removals(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<service_members::Model>, ExternalServiceError> {
        Ok(service_members::Entity::find()
            .filter(service_members::Column::Status.eq(MEMBER_REMOVING_STATUS))
            .filter(service_members::Column::NodeId.in_subquery(recovered_nodes(now)))
            .filter(
                service_members::Column::UpdatedAt
                    .lt(now - chrono::Duration::seconds(PENDING_REMOVAL_RETRY_AFTER_SECS)),
            )
            .order_by_asc(service_members::Column::UpdatedAt)
            .limit(PENDING_REMOVALS_PER_PASS)
            .all(self.db.as_ref())
            .await?)
    }

    /// The recorded containers on nodes that are back, untried for
    /// [`PENDING_REMOVAL_RETRY_AFTER_SECS`], oldest first, at most
    /// [`PENDING_REMOVALS_PER_PASS`].
    pub(crate) async fn pending_orphaned_containers(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<orphaned_service_containers::Model>, ExternalServiceError> {
        Ok(orphaned_service_containers::Entity::find()
            .filter(orphaned_service_containers::Column::NodeId.in_subquery(recovered_nodes(now)))
            .filter(
                orphaned_service_containers::Column::UpdatedAt
                    .lt(now - chrono::Duration::seconds(PENDING_REMOVAL_RETRY_AFTER_SECS)),
            )
            .order_by_asc(orphaned_service_containers::Column::UpdatedAt)
            .limit(PENDING_REMOVALS_PER_PASS)
            .all(self.db.as_ref())
            .await?)
    }

    /// Remove recorded container `orphan` from its node, now back.
    ///
    /// While the record exists its name is reserved: `add_cluster_member`
    /// never gives it to a new member, so a container under that name on
    /// that node is the removed member's. A member row holding the name
    /// anyway proves nothing about who owns the container: the record is
    /// kept, with the reason, and nothing is removed. A name match never
    /// cancels the cleanup.
    ///
    /// Nor is anything asked of the monitor while a member of the same service
    /// holds the name on another node, or would be known to the monitor by it: a
    /// cluster restored in place takes its names again from the start. What the
    /// monitor lists under the name is then that member, and dropping it would
    /// take a healthy one out of its cluster. The restore may publish those rows
    /// at any time, so they are looked up again before each drop, stop and
    /// removal. A drop also goes to the monitor's container as it was found
    /// before that look-up, by its id: the restore publishes its rows before it
    /// creates its own monitor, so a drop sent while the name was free cannot
    /// reach that one, which takes the old one's container name.
    ///
    /// The member may still be registered: with the monitor down, a removal
    /// on a lost node finishes without its answer. A node that is back has
    /// brought that member back too, perhaps as the primary by now. So the
    /// container and its data go only once the monitor is known not to list
    /// it (see [`Self::confirm_orphan_dropped`]).
    ///
    /// A cluster built again since the record has another monitor, which never
    /// had this member: nothing is asked of it, whatever it lists under the
    /// name. Only a member that holds the container name on this same node keeps
    /// the container then.
    pub(crate) async fn remove_orphaned_container(
        &self,
        orphan: &orphaned_service_containers::Model,
    ) -> Result<(), String> {
        let unheld = |holders: Condition| async move {
            self.name_is_unheld(orphan, holders)
                .await
                .map_err(|e| e.to_string())
        };
        if self.cluster_built_since(orphan).await? {
            unheld(holds_its_container_name(orphan)).await?;
        } else {
            unheld(holds_the_name_of(orphan)).await?;
            self.confirm_orphan_dropped(orphan)
                .await
                .map_err(|reason| {
                    format!(
                        "the failover monitor has not confirmed that it dropped '{}', so its \
                         container and data are kept: {reason}",
                        orphan.container_name
                    )
                })?;
            unheld(holds_the_name_of(orphan)).await?;
        }
        super::cluster_members::within(
            super::cluster_members::MEMBER_CONTAINER_REMOVAL_TIMEOUT,
            "removing the orphaned container on its node",
            async {
                self.get_remote_client(orphan.node_id)
                    .await
                    .map_err(|e| e.to_string())?
                    .remove_service_and_data(&orphan.container_name)
                    .await
                    .map_err(|e| e.to_string())
            },
        )
        .await?;
        orphaned_service_containers::Entity::delete_by_id(orphan.id)
            .exec(self.db.as_ref())
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// `Err`, naming the member, while one holds the name of `orphan`, `Ok`
    /// without an orphan.
    pub(crate) async fn orphans_name_is_free(
        &self,
        orphan: Option<&orphaned_service_containers::Model>,
    ) -> Result<(), ExternalServiceError> {
        match orphan {
            Some(orphan) => self.name_is_unheld(orphan, holds_the_name_of(orphan)).await,
            None => Ok(()),
        }
    }

    /// Whether the cluster `orphan` belonged to was built again since it was
    /// recorded (see [`monitor_built_since`]).
    async fn cluster_built_since(
        &self,
        orphan: &orphaned_service_containers::Model,
    ) -> Result<bool, String> {
        let Some(service_id) = orphan.service_id else {
            return Ok(false);
        };
        monitor_built_since(service_id, orphan)
            .one(self.db.as_ref())
            .await
            .map(|monitor| monitor.is_some())
            .map_err(|e| {
                format!("could not read whether cluster {service_id} was built again: {e}")
            })
    }

    /// `Err`, naming the member, while one of `holders` keeps `orphan` from
    /// being removed.
    async fn name_is_unheld(
        &self,
        orphan: &orphaned_service_containers::Model,
        holders: Condition,
    ) -> Result<(), ExternalServiceError> {
        let holder = service_members::Entity::find()
            .filter(holders)
            .one(self.db.as_ref())
            .await?;
        match holder {
            None => Ok(()),
            Some(holder) => Err(ExternalServiceError::InternalError {
                reason: format!(
                    "member {} (status '{}') of service {} holds the name '{}'; the orphaned \
                     container on node {} is kept until that member is gone",
                    holder.id,
                    holder.status,
                    holder.service_id,
                    orphan.container_name,
                    orphan.node_id
                ),
            }),
        }
    }

    /// Whether the monitor no longer lists the member `orphan` belonged to,
    /// dropping it if it still does. It is usually gone already, dropped when
    /// it was removed. `Ok` too once the whole service was deleted, its
    /// monitor with it.
    async fn confirm_orphan_dropped(
        &self,
        orphan: &orphaned_service_containers::Model,
    ) -> Result<(), String> {
        let Some(service_id) = orphan.service_id else {
            return Ok(());
        };
        let service = self
            .get_service(service_id)
            .await
            .map_err(|e| e.to_string())?;
        drop_orphan(&MemberDrop::of_orphan(self, &service, orphan)).await
    }

    /// Put kept removal `member` behind the others after a try that failed. A
    /// removal turned away before it held the member (its monitor is down) left
    /// `updated_at` as it was, and the oldest go first: a few of those would
    /// take every place in every pass, and a removal on a healthy cluster would
    /// never get its turn. A row changed since this pass read it was held by
    /// this try or another request, and is left alone.
    async fn wait_before_retrying_removal(
        &self,
        member: &service_members::Model,
    ) -> Result<(), ExternalServiceError> {
        service_members::Entity::update_many()
            .col_expr(service_members::Column::UpdatedAt, Expr::value(Utc::now()))
            .filter(service_members::Column::Id.eq(member.id))
            .filter(service_members::Column::Status.eq(MEMBER_REMOVING_STATUS))
            .filter(service_members::Column::UpdatedAt.eq(member.updated_at))
            .exec(self.db.as_ref())
            .await?;
        Ok(())
    }

    /// Finish what removals left behind on nodes that are back (see the
    /// module docs). Each step is the operator's own removal finishing: it
    /// was admitted when they asked for it.
    pub async fn finish_member_removals_on_recovered_nodes(
        &self,
    ) -> Result<FinishedMemberRemovals, ExternalServiceError> {
        let mut outcome = FinishedMemberRemovals::default();
        let now = Utc::now();
        for orphan in self.pending_orphaned_containers(now).await? {
            match self.remove_orphaned_container(&orphan).await {
                Ok(()) => {
                    info!(
                        node_id = orphan.node_id,
                        container = %orphan.container_name,
                        service_id = ?orphan.service_id,
                        "Removed a removed member's container from its node, now back"
                    );
                    outcome.containers_removed += 1;
                }
                Err(reason) => {
                    warn!(
                        node_id = orphan.node_id,
                        container = %orphan.container_name,
                        error = %reason,
                        "Could not remove an orphaned container from its node; retrying later"
                    );
                    orphaned_service_containers::Entity::update_many()
                        .col_expr(
                            orphaned_service_containers::Column::Attempts,
                            Expr::col(orphaned_service_containers::Column::Attempts).add(1),
                        )
                        .col_expr(
                            orphaned_service_containers::Column::LastError,
                            Expr::value(Some(reason.clone())),
                        )
                        .col_expr(
                            orphaned_service_containers::Column::UpdatedAt,
                            Expr::value(Utc::now()),
                        )
                        .filter(orphaned_service_containers::Column::Id.eq(orphan.id))
                        .exec(self.db.as_ref())
                        .await?;
                    outcome.still_pending.push((orphan.id, reason));
                }
            }
        }
        for member in self.pending_member_removals(now).await? {
            match self
                .remove_cluster_member(member.service_id, member.id)
                .await
            {
                Ok(_) => {
                    info!(
                        service_id = member.service_id,
                        member_id = member.id,
                        container = %member.container_name,
                        "Finished removing a cluster member once its node came back"
                    );
                    outcome.finished += 1;
                }
                Err(error) => {
                    warn!(
                        service_id = member.service_id,
                        member_id = member.id,
                        container = %member.container_name,
                        error = %error,
                        "Could not finish removing a cluster member whose node came back; \
                         retrying later"
                    );
                    self.wait_before_retrying_removal(&member).await?;
                    outcome.still_pending.push((member.id, error.to_string()));
                }
            }
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_support::*;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult, QueryTrait};
    use std::sync::Arc;

    fn orphan(service_id: Option<i32>) -> orphaned_service_containers::Model {
        orphaned_service_containers::Model {
            id: 5,
            node_id: 4,
            container_name: "postgres-orders-2".to_string(),
            service_id,
            attempts: 0,
            last_error: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    /// A kept removal turned away before it held its member (the monitor is
    /// down) goes behind the others, or a few of them would be the only ones
    /// ever tried. Only the row as this pass read it: one held meanwhile, by
    /// this try or another request, keeps its mark.
    #[tokio::test]
    async fn a_removal_that_cannot_start_lets_the_others_have_their_turn() {
        let mut stuck = service_member_model(8, 3, "replica");
        stuck.status = MEMBER_REMOVING_STATUS.to_string();
        let since = stuck.updated_at;
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<orphaned_service_containers::Model>::new()])
                .append_query_results([vec![stuck]])
                // The removal ends at its first read.
                .append_query_errors([sea_orm::DbErr::Custom("reset".to_string())])
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db.clone());
        let outcome = manager
            .finish_member_removals_on_recovered_nodes()
            .await
            .expect("the pass runs");
        assert_eq!(outcome.still_pending.len(), 1, "{outcome:?}");
        drop(manager);

        let log = Arc::try_unwrap(db)
            .expect("database released")
            .into_transaction_log();
        let update = log
            .iter()
            .flat_map(|transaction| transaction.statements())
            .find(|statement| statement.sql.starts_with("UPDATE \"service_members\""))
            .expect("put behind the others");
        let (set, only) = update.sql.split_once(" WHERE ").expect("a condition");
        assert!(set.contains("\"updated_at\"") && !set.contains("\"status\""));
        for column in ["\"id\"", "\"status\"", "\"updated_at\""] {
            assert!(only.contains(column), "{only}");
        }
        let values = &update.values.as_ref().expect("values").0;
        assert_eq!(values.last(), Some(&sea_orm::Value::from(since)));
    }

    /// The name of a container left on a lost node is a healthy member's on
    /// another one, in a cluster not known to have been built again: what the
    /// monitor lists under it is that member. Nothing is asked of the monitor,
    /// and the container is kept.
    #[tokio::test]
    async fn a_name_another_member_took_is_never_dropped() {
        let mut restored = service_member_model(9, 2, "replica");
        restored.container_name = "postgres-orders-2".to_string();
        restored.node_id = None;
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![], vec![restored]])
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db.clone());
        let reason = manager
            .remove_orphaned_container(&orphan(Some(7)))
            .await
            .expect_err("kept");
        assert!(reason.contains("member 9"), "{reason}");
        assert!(reason.contains("on node 4 is kept"), "{reason}");
        drop(manager);
        let log = Arc::try_unwrap(db)
            .expect("database released")
            .into_transaction_log();
        assert_eq!(
            log.len(),
            2,
            "only the new monitor and the holder were looked up: {log:?}"
        );
    }

    /// Built again since, a cluster has a new monitor that never had the
    /// recorded member. One that holds the container name on that same node
    /// still keeps the container: a removal there would reach it.
    #[tokio::test]
    async fn a_member_on_the_same_node_keeps_the_container_of_a_cluster_built_again() {
        let mut holder = service_member_model(9, 2, "replica");
        holder.container_name = "postgres-orders-2".to_string();
        holder.node_id = Some(4);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![service_member_model(8, 0, "monitor")], vec![holder]])
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db.clone());
        let reason = manager
            .remove_orphaned_container(&orphan(Some(7)))
            .await
            .expect_err("kept");
        assert!(reason.contains("member 9"), "{reason}");
        drop(manager);
        let log = Arc::try_unwrap(db)
            .expect("database released")
            .into_transaction_log();
        assert_eq!(log.len(), 2, "nothing else was read: {log:?}");
        let holders = &log[1].statements()[0].sql;
        assert!(
            holders.contains("\"node_id\" = $1") && !holders.contains(" OR "),
            "{holders}"
        );
    }

    #[test]
    fn only_a_monitor_newer_than_the_record_shows_a_cluster_built_again() {
        let sql = monitor_built_since(7, &orphan(Some(7)))
            .build(DatabaseBackend::Postgres)
            .to_string();
        for condition in [
            r#""service_members"."service_id" = 7"#,
            r#""service_members"."role" = 'monitor'"#,
            r#""service_members"."created_at" > "#,
        ] {
            assert!(sql.contains(condition), "{sql}");
        }
        assert!(!sql.contains(" OR "), "{sql}");
    }

    /// A container recorded again under the same name dates from now: with the
    /// earlier date, the monitor of the cluster it was just removed from would
    /// pass for one built since.
    #[tokio::test]
    async fn a_container_recorded_again_dates_from_its_last_removal() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![orphan(Some(7))]])
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db.clone());
        let mut member = service_member_model(8, 2, "replica");
        member.node_id = Some(4);
        manager
            .delete_member_recording_its_container(&member)
            .await
            .expect("recorded");
        drop(manager);
        let log = Arc::try_unwrap(db)
            .expect("database released")
            .into_transaction_log();
        assert!(
            log.iter()
                .flat_map(|transaction| transaction.statements())
                .any(|statement| statement
                    .sql
                    .contains(r#""created_at" = "excluded"."created_at""#)),
            "{log:?}"
        );
    }

    #[test]
    fn the_holder_of_a_name_is_looked_for_across_its_service() {
        let sql = |orphan: &orphaned_service_containers::Model| {
            let sql = service_members::Entity::find()
                .filter(holds_the_name_of(orphan))
                .build(DatabaseBackend::Postgres)
                .to_string();
            sql.split_once(" WHERE ")
                .expect("a condition")
                .1
                .replace("\"service_members\".", "")
        };
        let on_its_node = r#"("node_id" = 4 AND "container_name" = 'postgres-orders-2')"#;
        assert_eq!(
            sql(&orphan(Some(7))),
            format!(
                r#"{on_its_node} OR ("service_id" = 7 AND ("container_name" = 'postgres-orders-2' OR "ordinal" = 2))"#
            )
        );
        // Its service is gone, its monitor with it.
        let alone = sql(&orphan(None));
        assert_eq!(alone, on_its_node.trim_matches(['(', ')']));
    }
}
