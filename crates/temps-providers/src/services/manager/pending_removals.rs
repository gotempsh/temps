// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Finishing cluster member removals that had to stop short (F-ha-15).
//!
//! A removal keeps its member as `removing` when the member's container is
//! still there: on a lost node, which nothing can reach (the removal
//! succeeds and reports the container as orphaned), or on a worker that
//! refused or did not answer (the removal answers 409 for a retry). The
//! member is out of the cluster either way. Once its node heartbeats
//! again, the node health check retries the removal, which removes the
//! container and its data volume and then the row, so a node that comes
//! back does not keep running a member Temps no longer tracks.

use chrono::{DateTime, Utc};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect};
use temps_entities::{nodes, service_members};
use tracing::{info, warn};

use super::node_loss::{LOST_NODE_RECOVERY_HEARTBEAT_SECS, NODE_STATUS_OFFLINE};
use crate::services::{ExternalServiceError, ExternalServiceManager, MEMBER_REMOVING_STATUS};

/// How long a member kept as being removed waits before it is retried. A
/// removal in flight marks its member when it holds it (`updated_at`), so
/// it is never raced, and a retry that fails waits as long again.
pub const PENDING_REMOVAL_RETRY_AFTER_SECS: i64 = 120;

/// How many kept removals one pass retries; each is bounded on its own, so
/// a pass stays bounded too.
pub const PENDING_REMOVALS_PER_PASS: u64 = 5;

/// What one pass over the kept removals did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FinishedMemberRemovals {
    /// Removals finished: the member's container and row are gone.
    pub finished: u64,
    /// Removals still short, by member id, with why; retried later.
    pub still_pending: Vec<(i32, String)>,
}

impl ExternalServiceManager {
    /// The data members kept as being removed whose node is back (not
    /// offline, no failover stamp, a heartbeat within
    /// [`LOST_NODE_RECOVERY_HEARTBEAT_SECS`]), untouched for
    /// [`PENDING_REMOVAL_RETRY_AFTER_SECS`], oldest first, at most
    /// [`PENDING_REMOVALS_PER_PASS`].
    pub(crate) async fn pending_member_removals(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<service_members::Model>, ExternalServiceError> {
        let recovered_nodes = sea_orm::sea_query::Query::select()
            .column(nodes::Column::Id)
            .from(nodes::Entity)
            .and_where(nodes::Column::Status.ne(NODE_STATUS_OFFLINE))
            .and_where(nodes::Column::FailoverAt.is_null())
            .and_where(
                nodes::Column::LastHeartbeat
                    .gte(now - chrono::Duration::seconds(LOST_NODE_RECOVERY_HEARTBEAT_SECS)),
            )
            .to_owned();
        Ok(service_members::Entity::find()
            .filter(service_members::Column::Status.eq(MEMBER_REMOVING_STATUS))
            .filter(service_members::Column::NodeId.in_subquery(recovered_nodes))
            .filter(
                service_members::Column::UpdatedAt
                    .lt(now - chrono::Duration::seconds(PENDING_REMOVAL_RETRY_AFTER_SECS)),
            )
            .order_by_asc(service_members::Column::UpdatedAt)
            .limit(PENDING_REMOVALS_PER_PASS)
            .all(self.db.as_ref())
            .await?)
    }

    /// Retry the removals kept short whose node is back (see the module
    /// docs). Each retry is the operator's own removal finishing: it was
    /// admitted when they asked for it.
    pub async fn finish_member_removals_on_recovered_nodes(
        &self,
    ) -> Result<FinishedMemberRemovals, ExternalServiceError> {
        let mut outcome = FinishedMemberRemovals::default();
        for member in self.pending_member_removals(Utc::now()).await? {
            match self
                .remove_cluster_member(member.service_id, member.id)
                .await
            {
                Ok(removal) if removal.orphaned_container.is_none() => {
                    info!(
                        service_id = member.service_id,
                        member_id = member.id,
                        container = %member.container_name,
                        "Finished removing a cluster member once its node came back"
                    );
                    outcome.finished += 1;
                }
                Ok(_) => outcome.still_pending.push((
                    member.id,
                    "its node is lost again; its container is still there".to_string(),
                )),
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
