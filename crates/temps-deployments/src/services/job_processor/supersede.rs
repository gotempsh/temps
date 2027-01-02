// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The write that cancels a deployment a newer one supersedes.

use sea_orm::{
    sea_query::Expr, ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait,
    QueryFilter, QueryOrder, QuerySelect,
};
use temps_entities::deployments;
use tracing::info;

/// States a newer deployment for the same environment supersedes. Read by
/// the query that finds the deployments and again by the write that cancels
/// each of them.
pub(crate) const SUPERSEDABLE_STATES: [&str; 4] = ["pending", "running", "deploying", "built"];

/// The latest deployment of the environment that is under way and was made
/// after `deployment_id`: one that any other new deployment would cancel.
pub(crate) async fn newer_under_way<C: ConnectionTrait>(
    conn: &C,
    environment_id: i32,
    deployment_id: i32,
) -> Result<Option<i32>, DbErr> {
    deployments::Entity::find()
        .select_only()
        .column(deployments::Column::Id)
        .filter(deployments::Column::EnvironmentId.eq(environment_id))
        .filter(deployments::Column::Id.gt(deployment_id))
        .filter(deployments::Column::State.is_in(SUPERSEDABLE_STATES))
        .order_by_desc(deployments::Column::Id)
        .limit(1)
        .into_tuple()
        .one(conn)
        .await
}

/// Cancel `deployment_id` as superseded if it is still in flight, and say
/// whether it was.
///
/// The caller read the deployment as in flight a moment ago; it may have
/// ended since. The state is checked by the same `UPDATE` that changes it:
/// this write waits for a failure (or a completion) another connection is
/// committing on the row, and then leaves it alone. A deployment that
/// failed keeps `failed` and its reason, and the caller, told `false`,
/// announces no cancellation for it.
pub(super) async fn cancel_if_in_flight(
    transaction: &DatabaseTransaction,
    deployment_id: i32,
) -> Result<bool, DbErr> {
    let now = chrono::Utc::now();
    let cancelled = deployments::Entity::update_many()
        .col_expr(deployments::Column::State, Expr::value("cancelled"))
        .col_expr(
            deployments::Column::CancelledReason,
            Expr::value(Some(
                "Superseded by a newer deployment for this environment".to_string(),
            )),
        )
        .col_expr(deployments::Column::FinishedAt, Expr::value(Some(now)))
        .col_expr(deployments::Column::UpdatedAt, Expr::value(now))
        .filter(deployments::Column::Id.eq(deployment_id))
        .filter(deployments::Column::State.is_in(SUPERSEDABLE_STATES))
        .exec(transaction)
        .await?
        .rows_affected
        > 0;
    if !cancelled {
        info!(
            deployment_id,
            "Deployment ended before a newer one could supersede it; its state was kept and no cancellation is announced"
        );
    }
    Ok(cancelled)
}
