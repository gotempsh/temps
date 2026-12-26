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
    ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set, TransactionTrait,
};
use temps_entities::{nodes, orphaned_service_containers, service_members};
use temps_providers_postgres::cluster_membership::MonitorDrop;
use tracing::{info, warn};

use super::cluster_members::{
    confirm_failed_drop, DropSteps, ForcedDrop, MemberDrop, MonitorListing,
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
        MonitorListing::Standby => {}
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
    /// The member may still be registered: with the monitor down, a removal
    /// on a lost node finishes without its answer. A node that is back has
    /// brought that member back too, perhaps as the primary by now. So the
    /// container and its data go only once the monitor is known not to list
    /// it (see [`Self::confirm_orphan_dropped`]).
    pub(crate) async fn remove_orphaned_container(
        &self,
        orphan: &orphaned_service_containers::Model,
    ) -> Result<(), String> {
        if let Some(holder) = service_members::Entity::find()
            .filter(service_members::Column::NodeId.eq(orphan.node_id))
            .filter(service_members::Column::ContainerName.eq(orphan.container_name.clone()))
            .one(self.db.as_ref())
            .await
            .map_err(|e| e.to_string())?
        {
            return Err(format!(
                "member {} (status '{}') holds the name '{}' on node {}; the orphaned container \
                 is kept until that member is gone",
                holder.id, holder.status, orphan.container_name, orphan.node_id
            ));
        }
        self.confirm_orphan_dropped(orphan)
            .await
            .map_err(|reason| {
                format!(
                    "the failover monitor has not confirmed that it dropped '{}', so its container \
                     and data are kept: {reason}",
                    orphan.container_name
                )
            })?;
        super::cluster_members::within(
            super::cluster_members::MEMBER_CONTAINER_REMOVAL_TIMEOUT,
            "removing the orphaned container on its node",
            async {
                self.get_remote_client(orphan.node_id)
                    .await
                    .map_err(|e| e.to_string())?
                    .remove_service(&orphan.container_name)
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
                    outcome.still_pending.push((member.id, error.to_string()));
                }
            }
        }
        Ok(outcome)
    }
}
