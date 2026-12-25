// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Withdrawing what an account asked for when its access is ended.
//!
//! Ending every session of an account says its credentials may be in other
//! hands. What it asked for while they were must not run on an approval
//! given later, whichever of its credentials asked. Rotating an API key says
//! that of the secret it replaces.

use chrono::Utc;
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter};
use temps_core::ChangeRequesterKind;
use temps_entities::approval_requests;

use super::service::ApprovalStatus;

const WITHDRAWN: &str =
    "Withdrawn: every session of the account that asked was ended. Ask again if it is still wanted.";

const KEY_ROTATED: &str =
    "Withdrawn: the API key that asked was given a new secret. Ask again if it is still wanted.";

/// Withdraw every pending request `user_id` asked for. Run it in the
/// transaction that ends the account's sessions, so neither happens without
/// the other.
pub(crate) async fn withdraw_requests_of<C: ConnectionTrait>(
    conn: &C,
    user_id: i32,
) -> Result<u64, DbErr> {
    withdraw(
        conn,
        approval_requests::Column::RequestedBy.eq(user_id),
        WITHDRAWN,
    )
    .await
}

/// Withdraw every pending request made with the API key `api_key_id`, by a
/// plugin called with it too. Run it in the transaction that replaces the
/// key's secret: the row says only which key asked, and from then on that is
/// another secret, which other people may hold.
pub(crate) async fn withdraw_requests_of_key<C: ConnectionTrait>(
    conn: &C,
    api_key_id: i32,
) -> Result<u64, DbErr> {
    withdraw(
        conn,
        approval_requests::Column::RequesterCredentialId
            .eq(api_key_id)
            .and(approval_requests::Column::RequesterKind.is_in([
                ChangeRequesterKind::ApiKey.as_str(),
                ChangeRequesterKind::Unattended.as_str(),
            ])),
        KEY_ROTATED,
    )
    .await
}

/// The same for every account an identity provider signs in, whose sessions
/// were ended together: those linked to it and those that last signed in
/// there. A request does not record which sign-in it was made after.
pub(crate) async fn withdraw_requests_of_provider<C: ConnectionTrait>(
    conn: &C,
    provider_id: i32,
) -> Result<u64, DbErr> {
    use sea_orm::sea_query::Query;
    use temps_entities::users;
    let linked = Query::select()
        .column(users::Column::Id)
        .from(users::Entity)
        .cond_where(crate::oidc_service::provider_users(provider_id, None))
        .and_where(users::Column::DeletedAt.is_null())
        .to_owned();
    withdraw(
        conn,
        approval_requests::Column::RequestedBy.in_subquery(linked),
        WITHDRAWN,
    )
    .await
}

async fn withdraw<C: ConnectionTrait>(
    conn: &C,
    asked_by: sea_orm::sea_query::SimpleExpr,
    reason: &str,
) -> Result<u64, DbErr> {
    let withdrawn = approval_requests::Entity::update_many()
        .col_expr(
            approval_requests::Column::Status,
            Expr::value(ApprovalStatus::Cancelled.as_str()),
        )
        .col_expr(
            approval_requests::Column::FinishedAt,
            Expr::value(Utc::now()),
        )
        .col_expr(approval_requests::Column::Error, Expr::value(reason))
        .filter(approval_requests::Column::Status.eq(ApprovalStatus::Pending.as_str()))
        .filter(asked_by)
        .exec(conn)
        .await?
        .rows_affected;
    if withdrawn > 0 {
        tracing::info!(
            withdrawn,
            reason,
            "Withdrew approval requests whose requester's access was ended"
        );
    }
    Ok(withdrawn)
}
