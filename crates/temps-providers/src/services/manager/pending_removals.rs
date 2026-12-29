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
//! A record carries Docker's ID of the container where Temps knew it, and the
//! node's agent compares it before it deletes anything: a container that has
//! the name by then, but not the ID, is left alone with its data volume, and
//! the record is closed, since the one it stands for is gone. An agent too old
//! to compare keeps the record waiting for its update (`member_container`).
//!
//! That holds too for a container that is gone while its agent could not say
//! whether the data volume is (`MemberContainer::VolumesNotReported`): the
//! record then stands for the volume alone.
//!
//! A recorded name also stays reserved until its container is removed: neither
//! `add_cluster_member` (`next_member_ordinal`) nor a cluster built from
//! scratch, a Retry included (`new_cluster_ordinals`), gives it to a new
//! member. That is all there is to go by for a record without an ID, and a
//! replacement, added or failed, never cancels the cleanup.
//!
//! An in-place restore removes the cluster the recorded member belonged to,
//! monitor and data, and builds another. The transaction that writes the new
//! members releases the service's records (`service_id` becomes `None`, as when
//! the service is deleted): no monitor is left to ask about them. A Retry that
//! leaves a worker it cannot clear writes such records itself (`retry_cleanup`),
//! the monitor's container among them.

use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::{
    ColumnTrait, Condition, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set,
    TransactionTrait,
};
use temps_entities::{nodes, orphaned_service_containers, service_members};
use temps_providers_postgres::cluster_membership::MonitorDrop;
use temps_service_protocol::removal::{ContainerRemoval, GONE_CONTAINER_ID};
use tracing::{info, warn};

use super::cluster_lifecycle::{MemberRemovalClaim, RemovalOf};
use super::cluster_members::{
    confirm_failed_drop, ordinal_in_name, DropSteps, ForcedDrop, MemberDrop, MemberStepError,
    MonitorListing,
};
use super::member_container::{known, RecordedRemoval};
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

/// The member rows that hold the name of recorded container `orphan`: under its
/// container name on its node, or, in the service it belonged to, on any node
/// under that name or the ordinal it ends in (the monitor's name for a member
/// of an older cluster, `node-N`, comes from the ordinal).
fn holds_the_name_of(orphan: &orphaned_service_containers::Model) -> Condition {
    let same_name = || service_members::Column::ContainerName.eq(orphan.container_name.clone());
    let holders = Condition::any().add(
        Condition::all()
            .add(service_members::Column::NodeId.eq(orphan.node_id))
            .add(same_name()),
    );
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

/// Drop a member whose row is already gone and whose node is back. The
/// monitor is read before anything is asked of it: the member runs again, so
/// one it still lists is dropped as any running standby is, and never while
/// it is the primary.
pub(super) async fn drop_orphan(steps: &impl DropSteps) -> Result<(), MemberStepError> {
    match steps.listing().await {
        MonitorListing::Absent => return Ok(()),
        MonitorListing::Unreadable(reason) => {
            return Err(MemberStepError::MonitorUnreadable { reason })
        }
        MonitorListing::Primary => return Err(MemberStepError::StillPrimary),
        MonitorListing::Standby { .. } => {}
    }
    match steps.drop_member(MonitorDrop::Graceful).await {
        Ok(_) => Ok(()),
        Err(failure) => {
            confirm_failed_drop(steps, ForcedDrop::OnceStopped, failure).await?;
            Ok(())
        }
    }
}

impl ExternalServiceManager {
    /// Delete removed `member`'s row and record its container, on a lost
    /// node, in one transaction: the member is finished, and its container
    /// is removed once the node comes back. `container_id` is Docker's ID of it,
    /// or [`GONE_CONTAINER_ID`] when only its data volume may be left.
    ///
    /// A container recorded before under the same name on that node is
    /// recorded afresh, with this member's ID even if that is not known. Two
    /// containers cannot have one name, so once Docker gave it to `member`'s,
    /// the earlier one was gone. Keeping its ID instead would find the name
    /// taken by "another" container, and close the record with `member`'s still
    /// running. Without an ID, whichever of the two has the name is removed:
    /// both belonged to removed members.
    pub(crate) async fn delete_member_recording_its_container(
        &self,
        member: &service_members::Model,
        container_id: Option<&str>,
    ) -> Result<(), ExternalServiceError> {
        let txn = self.db.begin().await?;
        Self::record_left_container(
            &txn,
            member.node_id,
            &member.container_name,
            container_id,
            Some(member.service_id),
        )
        .await?;
        service_members::Entity::delete_by_id(member.id)
            .exec(&txn)
            .await?;
        txn.commit().await?;
        Ok(())
    }

    /// Record that a member's container `container_name`, known as
    /// `container_id`, is left on worker `node_id`: see
    /// [`Self::delete_member_recording_its_container`]. `service_id` is the
    /// cluster whose monitor may still list it, if any. The record as stored, or
    /// `None` for a member on this host, which gets none.
    pub(super) async fn record_left_container<C: sea_orm::ConnectionTrait>(
        conn: &C,
        node_id: Option<i32>,
        container_name: &str,
        container_id: Option<&str>,
        service_id: Option<i32>,
    ) -> Result<Option<orphaned_service_containers::Model>, ExternalServiceError> {
        let Some(node_id) = node_id else {
            return Ok(None);
        };
        let record =
            orphaned_service_containers::Entity::insert(orphaned_service_containers::ActiveModel {
                node_id: Set(node_id),
                container_name: Set(container_name.to_string()),
                container_id: Set(container_id.map(str::to_string)),
                service_id: Set(service_id),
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
                    orphaned_service_containers::Column::ContainerId,
                    orphaned_service_containers::Column::ServiceId,
                    orphaned_service_containers::Column::Attempts,
                    orphaned_service_containers::Column::LastError,
                    orphaned_service_containers::Column::UpdatedAt,
                ])
                .to_owned(),
            )
            .exec_with_returning(conn)
            .await?;
        Ok(Some(record))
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
    /// The node's agent removes it only if it still is the recorded container,
    /// by Docker's ID. One that has the name since is left alone, and the
    /// record is closed: the container it stands for is gone.
    ///
    /// A record without an ID relies on its name alone, which is reserved while
    /// it exists: no new member is given it, so a container under that name on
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
    /// reach that one, which takes the old one's container name. Nor does one
    /// sent to a worker reach the monitor a Retry builds there later. The two
    /// never run on one cluster at once either ([`MemberRemovalClaim`]).
    ///
    /// The member may still be registered: with the monitor down, a removal
    /// on a lost node finishes without its answer. A node that is back has
    /// brought that member back too, perhaps as the primary by now. So the
    /// container and its data go only once the monitor is known not to list
    /// it (see [`Self::confirm_orphan_dropped`]).
    pub(crate) async fn remove_orphaned_container(
        &self,
        orphan: &orphaned_service_containers::Model,
    ) -> Result<(), MemberStepError> {
        let _cleaning_up = orphan
            .service_id
            .map(|service_id| {
                let what = RemovalOf::LeftContainer(orphan.id);
                MemberRemovalClaim::try_new(&self.cluster_work, service_id, what)
            })
            .transpose()?;
        self.orphans_name_is_free(Some(orphan)).await?;
        self.confirm_orphan_dropped(orphan)
            .await
            .map_err(|source| MemberStepError::DropNotConfirmed {
                container_name: orphan.container_name.clone(),
                source: Box::new(source),
            })?;
        self.orphans_name_is_free(Some(orphan)).await?;
        self.orphans_container_is_its_own(orphan).await?;
        let removed = super::cluster_members::within(
            super::cluster_members::MEMBER_CONTAINER_REMOVAL_TIMEOUT,
            "removing the orphaned container on its node",
            self.remove_recorded_container(orphan),
        )
        .await?;
        let removed = match removed {
            RecordedRemoval::Reported(removed) => removed,
            RecordedRemoval::VolumesNotReported => {
                self.record_container_gone(orphan).await?;
                return Err(MemberStepError::VolumesNotReported {
                    container_name: orphan.container_name.clone(),
                    node_id: orphan.node_id,
                });
            }
        };
        match removed {
            ContainerRemoval::Removed { volumes_left: None }
            | ContainerRemoval::Absent { volumes_left: None } => {}
            ContainerRemoval::Removed {
                volumes_left: Some(volumes),
            }
            | ContainerRemoval::Absent {
                volumes_left: Some(volumes),
            } => {
                if known(orphan.container_id.as_deref()).is_none() {
                    self.record_container_gone(orphan).await?;
                }
                return Err(MemberStepError::VolumesLeft {
                    container_name: orphan.container_name.clone(),
                    node_id: orphan.node_id,
                    volumes,
                });
            }
            ContainerRemoval::Replaced { container_id } => info!(
                node_id = orphan.node_id,
                container = %orphan.container_name,
                recorded = ?orphan.container_id,
                found = %container_id,
                "The orphaned container is gone and another one has its name; left that one alone"
            ),
        }
        Ok(self.close_record(orphan).await?)
    }

    /// Have the record of `orphan`, as it was read, stand for the data volume
    /// alone: its container was removed, so nothing is asked for by name again.
    pub(super) async fn record_container_gone(
        &self,
        orphan: &orphaned_service_containers::Model,
    ) -> Result<(), ExternalServiceError> {
        orphaned_service_containers::Entity::update_many()
            .col_expr(
                orphaned_service_containers::Column::ContainerId,
                Expr::value(GONE_CONTAINER_ID),
            )
            .filter(orphaned_service_containers::Column::Id.eq(orphan.id))
            .filter(orphaned_service_containers::Column::UpdatedAt.eq(orphan.updated_at))
            .exec(self.db.as_ref())
            .await?;
        Ok(())
    }

    /// Delete the record of `orphan`, only as it was read: one written afresh
    /// meanwhile stands for another container.
    pub(super) async fn close_record(
        &self,
        orphan: &orphaned_service_containers::Model,
    ) -> Result<(), ExternalServiceError> {
        orphaned_service_containers::Entity::delete_many()
            .filter(orphaned_service_containers::Column::Id.eq(orphan.id))
            .filter(orphaned_service_containers::Column::UpdatedAt.eq(orphan.updated_at))
            .exec(self.db.as_ref())
            .await?;
        Ok(())
    }

    /// `Err` while another service has the container of `orphan` on its node:
    /// what is there then is that service's.
    pub(crate) async fn orphans_container_is_its_own(
        &self,
        orphan: &orphaned_service_containers::Model,
    ) -> Result<(), ExternalServiceError> {
        let owner = self
            .owner_of_left_container(orphan.service_id, orphan.node_id, &orphan.container_name)
            .await?;
        match owner {
            None => Ok(()),
            Some(owner) => {
                info!(
                    node_id = orphan.node_id,
                    container = %orphan.container_name,
                    %owner,
                    "Keeping an orphaned container: its name is another service's"
                );
                Err(ExternalServiceError::InternalError {
                    reason: format!(
                        "the container name '{}' on node {} belongs to another service; nothing \
                         is removed there while it does",
                        orphan.container_name, orphan.node_id
                    ),
                })
            }
        }
    }

    /// `Err`, naming the member, while one holds the name of `orphan`, `Ok`
    /// without an orphan.
    pub(crate) async fn orphans_name_is_free(
        &self,
        orphan: Option<&orphaned_service_containers::Model>,
    ) -> Result<(), ExternalServiceError> {
        let Some(orphan) = orphan else {
            return Ok(());
        };
        let holder = service_members::Entity::find()
            .filter(holds_the_name_of(orphan))
            .one(self.db.as_ref())
            .await?;
        let Some(holder) = holder else {
            return Ok(());
        };
        Err(ExternalServiceError::InternalError {
            reason: format!(
                "member {} (status '{}') of service {} holds the name '{}'; the orphaned \
                 container on node {} is kept until that member is gone. If the cluster was \
                 restored since, nothing uses the container: remove it on that node by hand \
                 once its data is not needed",
                holder.id, holder.status, holder.service_id, orphan.container_name, orphan.node_id
            ),
        })
    }

    /// Whether the monitor no longer lists the member `orphan` belonged to,
    /// dropping it if it still does. It is usually gone already, dropped when
    /// it was removed. `Ok` too once the whole service was deleted, or its
    /// cluster replaced by an in-place restore, the monitor with it.
    async fn confirm_orphan_dropped(
        &self,
        orphan: &orphaned_service_containers::Model,
    ) -> Result<(), MemberStepError> {
        let Some(service_id) = orphan.service_id else {
            return Ok(());
        };
        let service = self.get_service(service_id).await?;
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
                        "Finished with a removed member's container on its node, now back"
                    );
                    outcome.containers_removed += 1;
                }
                Err(error) => {
                    let reason = error.to_string();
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
                        // One written afresh meanwhile has not been tried yet.
                        .filter(
                            orphaned_service_containers::Column::UpdatedAt.eq(orphan.updated_at),
                        )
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
            container_id: None,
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

    /// A clean-up that fails counts its try only on the record it read. One written
    /// afresh meanwhile, for a later container of that name, is due at once.
    #[tokio::test]
    async fn a_failed_clean_up_leaves_a_newer_record_alone() {
        let read = orphan(None);
        let since = read.updated_at;
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![read]])
                // The clean-up ends at its first read.
                .append_query_errors([sea_orm::DbErr::Custom("reset".to_string())])
                .append_query_results([Vec::<service_members::Model>::new()])
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 0,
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
            .find(|statement| {
                statement
                    .sql
                    .starts_with("UPDATE \"orphaned_service_containers\"")
            })
            .expect("the try is counted");
        let only = update.sql.split_once(" WHERE ").expect("a condition").1;
        assert!(
            only.contains("\"id\"") && only.contains("\"updated_at\""),
            "{only}"
        );
        let values = &update.values.as_ref().expect("values").0;
        assert_eq!(values.last(), Some(&sea_orm::Value::from(since)));
    }

    /// A cluster restored in place names its members from the start again. The
    /// name of a container left on a lost node is then a healthy member's on
    /// another one, and what the monitor lists under it is that member: nothing
    /// is asked of the monitor, and the container is kept.
    #[tokio::test]
    async fn a_name_a_restored_member_took_is_never_dropped() {
        let mut restored = service_member_model(9, 2, "replica");
        restored.container_name = "postgres-orders-2".to_string();
        restored.node_id = None;
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![restored]])
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db.clone());
        let reason = manager
            .remove_orphaned_container(&orphan(Some(7)))
            .await
            .expect_err("kept")
            .to_string();
        assert!(reason.contains("member 9"), "{reason}");
        assert!(reason.contains("on node 4 is kept"), "{reason}");
        drop(manager);
        let log = Arc::try_unwrap(db)
            .expect("database released")
            .into_transaction_log();
        assert_eq!(log.len(), 1, "only the holder was looked up: {log:?}");
    }

    /// A Retry can rebuild the cluster's monitor on a worker under the name it
    /// had. The clean-up, which would ask it to drop a member, does not start
    /// beside it, and a Retry does not start beside the clean-up.
    #[tokio::test]
    async fn a_clean_up_and_a_retry_never_run_on_one_cluster_at_once() {
        use crate::services::manager::cluster_lifecycle::{ClusterRetryClaim, ClusterWorkConflict};
        let manager = mock_service_manager(vec![]);
        let retry = ClusterRetryClaim::try_new(&manager.cluster_work, 7).unwrap();
        let error = manager
            .remove_orphaned_container(&orphan(Some(7)))
            .await
            .expect_err("refused before anything is read");
        assert!(
            matches!(
                error,
                MemberStepError::Busy(ClusterWorkConflict::RetryRunning { service_id: 7 })
            ),
            "{error:?}"
        );
        drop(retry);
        // It ends at its first read here, and leaves nothing behind it.
        let error = manager
            .remove_orphaned_container(&orphan(Some(7)))
            .await
            .expect_err("no database");
        assert!(matches!(error, MemberStepError::Service(_)), "{error:?}");
        ClusterRetryClaim::try_new(&manager.cluster_work, 7).expect("the clean-up ended");
    }

    /// The record and the member's deletion are one transaction, and the record
    /// carries Docker's ID of the container. An earlier record of the name gets
    /// this member's ID, known or not.
    #[tokio::test]
    async fn a_member_left_on_a_lost_node_is_recorded_with_its_containers_id() {
        for container_id in [Some("01d0"), None] {
            let mut member = service_member_model(8, 2, "replica");
            member.node_id = Some(4);
            member.container_id = container_id.map(str::to_string);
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
            manager
                .delete_member_recording_its_container(&member, member.container_id.as_deref())
                .await
                .expect("recorded");
            drop(manager);
            let log = Arc::try_unwrap(db)
                .expect("database released")
                .into_transaction_log();
            assert_eq!(log.len(), 1, "one transaction: {log:?}");
            let sql: Vec<String> = log[0]
                .statements()
                .iter()
                .map(ToString::to_string)
                .collect();
            let insert = sql
                .iter()
                .find(|sql| sql.starts_with("INSERT"))
                .expect("a record");
            let (new, on_conflict) = insert.split_once("ON CONFLICT").expect("an upsert");
            assert!(new.contains("\"container_id\""), "{insert}");
            assert_eq!(new.contains("'01d0'"), container_id.is_some(), "{insert}");
            assert!(
                on_conflict.contains(r#""container_id" = "excluded"."container_id""#),
                "{insert}"
            );
            assert!(sql.iter().any(|sql| sql.starts_with("DELETE")), "{sql:?}");
        }
    }

    /// Two members removed one after the other from one lost node, under one
    /// name: the one record is the later one's, known ID or not, and is due
    /// afresh. A clean-up still holding the earlier record deletes nothing, and
    /// another member's record is its own.
    #[tokio::test]
    async fn a_later_record_of_a_name_replaces_the_earlier_one() {
        use sea_orm::{ActiveModelTrait, ConnectionTrait};
        use temps_entities::external_services;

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
        db.execute_unprepared(
            "INSERT INTO nodes (id, name, token_hash, address, private_address, role, status, \
             labels, capacity) \
             VALUES (4, 'gone', 'h-gone', '127.0.0.9', '10.0.0.9', 'worker', 'offline', '{}', '{}')",
        )
        .await
        .expect("a node");
        let service = external_services::ActiveModel {
            name: Set("orders".to_string()),
            service_type: Set("postgres".to_string()),
            status: Set("running".to_string()),
            topology: Set("cluster".to_string()),
            ..Default::default()
        };
        let service = service.insert(db.as_ref()).await.expect("a service");
        let manager = mock_service_manager_with_db(db.clone());
        let remove = |ordinal: i32, container_id: Option<&'static str>| {
            let mut member = service_member_model(0, ordinal, "replica");
            member.service_id = service.id;
            member.node_id = Some(4);
            member.container_name = format!("postgres-orders-{ordinal}");
            member.container_id = container_id.map(str::to_string);
            let mut row = service_members::ActiveModel::from(member).reset_all();
            row.id = sea_orm::ActiveValue::NotSet;
            let manager = &manager;
            async move {
                let row = row.insert(manager.db.as_ref()).await.expect("a member");
                manager
                    .delete_member_recording_its_container(&row, row.container_id.as_deref())
                    .await
                    .expect("recorded");
            }
        };
        let records = || async {
            orphaned_service_containers::Entity::find()
                .order_by_asc(orphaned_service_containers::Column::ContainerName)
                .all(db.as_ref())
                .await
                .expect("records")
        };

        remove(2, Some("01d0")).await;
        remove(3, Some("0abc")).await;
        let earlier = records().await;
        for later_id in [Some("4e34"), None] {
            orphaned_service_containers::Entity::update_many()
                .col_expr(
                    orphaned_service_containers::Column::Attempts,
                    Expr::value(9),
                )
                .exec(db.as_ref())
                .await
                .expect("tried before");
            remove(2, later_id).await;
            let now = records().await;
            assert_eq!(now.len(), 2, "{now:?}");
            assert_eq!(now[0].container_id.as_deref(), later_id);
            assert_eq!((now[0].id, now[0].attempts), (earlier[0].id, 0));
            assert!(now[0].updated_at > earlier[0].updated_at);
            assert_eq!(now[1].container_id.as_deref(), Some("0abc"));
            assert_eq!(now[1].attempts, 9);
        }

        manager
            .close_record(&earlier[0])
            .await
            .expect("nothing to close");
        assert_eq!(records().await.len(), 2);
        let now = records().await;
        manager.close_record(&now[0]).await.expect("closed");
        let left = records().await;
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(left[0].container_name, "postgres-orders-3");
    }

    /// A record that cannot be written keeps the member: without either, its
    /// container would be left on the node with nothing to say so.
    #[tokio::test]
    async fn a_record_that_cannot_be_written_keeps_the_member() {
        let mut member = service_member_model(8, 2, "replica");
        member.node_id = Some(4);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([sea_orm::DbErr::Custom("reset".to_string())])
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db.clone());
        let error = manager
            .delete_member_recording_its_container(&member, member.container_id.as_deref())
            .await
            .expect_err("not recorded");
        assert!(error.to_string().contains("reset"), "{error}");
        drop(manager);
        let log = Arc::try_unwrap(db)
            .expect("database released")
            .into_transaction_log();
        let deleted = log
            .iter()
            .flat_map(|transaction| transaction.statements())
            .any(|statement| statement.sql.starts_with("DELETE"));
        assert!(!deleted, "{log:?}");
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
