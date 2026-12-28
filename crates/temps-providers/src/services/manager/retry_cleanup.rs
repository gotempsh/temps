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

use chrono::Utc;
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, TransactionTrait};
use temps_entities::{external_services, service_members};
use temps_service_protocol::removal::GONE_CONTAINER_ID;
use tracing::{debug, error, info, warn};

use super::cluster_members::MemberStepError;
use super::member_container::RemovedContainer;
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
    /// stays. On `Err` the rows are kept and the service is `failed` again, with
    /// the reason.
    pub(super) async fn clear_failed_attempt(
        &self,
        service_id: i32,
        leftover: &[service_members::Model],
        rebuilt: &[ClusterMemberRequest],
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
            self.replace_leftover_members(service_id, &to_record, rebuilt)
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
            Self::new_cluster_ordinals(&txn, service_id, &service.name, rebuilt).await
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
mod tests;
