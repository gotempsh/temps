// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The record of every webhook Temps registered, or may have registered, at a
//! Git provider. Each change of state is one conditional UPDATE, so a save, a
//! failed save and the background worker cannot act on the same webhook twice.

use super::providers::{HookProvider, HookRepository};
use chrono::{DateTime, Duration, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, Set,
};
use temps_entities::git_webhook_registrations as rows;
use temps_entities::git_webhook_registrations::WebhookState;
use temps_entities::projects;

pub(in crate::services::project) type Registration = rows::Model;

/// How long a staged webhook waits for its save before the worker treats the
/// save as lost and removes the webhook. Far longer than any save takes.
pub(super) const STAGED_FOR: Duration = Duration::minutes(15);

/// How long whoever marks a webhook for removal, or claims it, has to delete
/// it before the worker tries.
pub(super) const REMOVAL_LEASE: Duration = Duration::minutes(5);

impl HookProvider {
    /// The ID of this provider's webhook in the project's own columns.
    pub(super) fn recorded_hook_id(self, project: &projects::Model) -> Option<String> {
        match self {
            Self::GitHub => project.github_webhook_id.map(|id| id.to_string()),
            Self::GitLab => project.gitlab_webhook_id.map(|id| id.to_string()),
            Self::Bitbucket => project.bitbucket_webhook_hook_id.clone(),
            // Only its signing token was ever stored.
            Self::Gitea => None,
        }
    }
}

/// Record a webhook that is about to be created.
pub(super) async fn stage<C: ConnectionTrait>(
    conn: &C,
    project_id: i32,
    connection_id: i32,
    provider: HookProvider,
    repository: HookRepository<'_>,
    url_marker: &str,
) -> Result<Registration, DbErr> {
    let now = Utc::now();
    rows::ActiveModel {
        project_id: Set(project_id),
        connection_id: Set(Some(connection_id)),
        provider_type: Set(provider.as_str().to_string()),
        repo_owner: Set(repository.owner.to_string()),
        repo_name: Set(repository.name.to_string()),
        url_marker: Set(Some(url_marker.to_string())),
        hook_id: Set(None),
        state: Set(WebhookState::Staged),
        attempts: Set(0),
        next_attempt_at: Set(now + STAGED_FOR),
        last_error: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(conn)
    .await
}

/// Record the ID the provider gave a staged webhook.
pub(super) async fn record_hook_id<C: ConnectionTrait>(
    conn: &C,
    id: i64,
    hook_id: &str,
) -> Result<(), DbErr> {
    rows::Entity::update_many()
        .col_expr(rows::Column::HookId, Expr::value(hook_id))
        .col_expr(rows::Column::UpdatedAt, Expr::value(Utc::now()))
        .filter(rows::Column::Id.eq(id))
        .exec(conn)
        .await
        .map(|_| ())
}

/// Make a staged webhook the one its project uses. `false` when it is no
/// longer staged: it was given up and is being removed.
pub(super) async fn activate<C: ConnectionTrait>(
    conn: &C,
    id: i64,
    hook_id: &str,
) -> Result<bool, DbErr> {
    let updated = rows::Entity::update_many()
        .col_expr(rows::Column::State, Expr::value(WebhookState::Active))
        .col_expr(rows::Column::HookId, Expr::value(hook_id))
        .col_expr(rows::Column::UpdatedAt, Expr::value(Utc::now()))
        .filter(rows::Column::Id.eq(id))
        .filter(rows::Column::State.eq(WebhookState::Staged))
        .exec(conn)
        .await?;
    Ok(updated.rows_affected == 1)
}

/// Give up a staged webhook. `None` when it is no longer staged, which means
/// its save did commit (or the worker already took it) and it must not be
/// removed here.
pub(super) async fn give_up_staged<C: ConnectionTrait>(
    conn: &C,
    id: i64,
) -> Result<Option<Registration>, DbErr> {
    let given_up = to_removing(conn, rows::Column::Id.eq(id), WebhookState::Staged).await?;
    Ok(given_up.into_iter().next())
}

/// Mark every webhook `project` uses for removal and return them. `project` is
/// the locked row, still holding the repository they are on.
///
/// A webhook registered before this record existed is known only from the
/// project's own columns and gets its row here.
pub(super) async fn retire_all<C: ConnectionTrait>(
    conn: &C,
    project: &projects::Model,
) -> Result<Vec<Registration>, DbErr> {
    let mut retired = to_removing(
        conn,
        rows::Column::ProjectId.eq(project.id),
        WebhookState::Active,
    )
    .await?;
    for provider in HookProvider::ALL {
        let Some(hook_id) = provider.recorded_hook_id(project) else {
            continue;
        };
        if retired.iter().any(|row| {
            row.provider_type == provider.as_str()
                && row.hook_id.as_deref() == Some(hook_id.as_str())
        }) {
            continue;
        }
        let now = Utc::now();
        retired.push(
            rows::ActiveModel {
                project_id: Set(project.id),
                connection_id: Set(project.git_provider_connection_id),
                provider_type: Set(provider.as_str().to_string()),
                repo_owner: Set(project.repo_owner.clone()),
                repo_name: Set(project.repo_name.clone()),
                url_marker: Set(None),
                hook_id: Set(Some(hook_id)),
                state: Set(WebhookState::Removing),
                attempts: Set(0),
                next_attempt_at: Set(now + REMOVAL_LEASE),
                last_error: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(conn)
            .await?,
        );
    }
    Ok(retired)
}

async fn to_removing<C: ConnectionTrait>(
    conn: &C,
    which: sea_orm::sea_query::SimpleExpr,
    from: WebhookState,
) -> Result<Vec<Registration>, DbErr> {
    let now = Utc::now();
    rows::Entity::update_many()
        .col_expr(rows::Column::State, Expr::value(WebhookState::Removing))
        .col_expr(
            rows::Column::NextAttemptAt,
            Expr::value(now + REMOVAL_LEASE),
        )
        .col_expr(rows::Column::UpdatedAt, Expr::value(now))
        .filter(which)
        .filter(rows::Column::State.eq(from))
        .exec_with_returning(conn)
        .await
}

/// Take the webhook due for removal longest, staged ones whose save never
/// finished included, and reserve it for [`REMOVAL_LEASE`].
pub(super) async fn claim_due<C: ConnectionTrait>(conn: &C) -> Result<Option<Registration>, DbErr> {
    use sea_orm::FromQueryResult;
    let now = Utc::now();
    rows::Model::find_by_statement(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "UPDATE git_webhook_registrations \
         SET state = 'removing', next_attempt_at = $1, updated_at = $2 \
         WHERE id IN ( \
             SELECT id FROM git_webhook_registrations \
             WHERE state IN ('staged', 'removing') AND next_attempt_at <= $2 \
             ORDER BY next_attempt_at, id \
             LIMIT 1 FOR UPDATE SKIP LOCKED) \
         RETURNING *",
        [(now + REMOVAL_LEASE).into(), now.into()],
    ))
    .one(conn)
    .await
}

/// Drop the record of a webhook that no longer exists.
pub(super) async fn forget<C: ConnectionTrait>(conn: &C, id: i64) -> Result<(), DbErr> {
    rows::Entity::delete_many()
        .filter(rows::Column::Id.eq(id))
        .filter(rows::Column::State.is_in([WebhookState::Staged, WebhookState::Removing]))
        .exec(conn)
        .await
        .map(|_| ())
}

/// Record that the removal of `claimed` has to be tried again, or was given up.
/// Does nothing once its lease ended and somebody else claimed it: their result
/// is the newer one.
pub(super) async fn record_attempt<C: ConnectionTrait>(
    conn: &C,
    claimed: &Registration,
    state: WebhookState,
    attempts: i32,
    next_attempt_at: DateTime<Utc>,
    last_error: Option<&str>,
    reported_at: Option<DateTime<Utc>>,
) -> Result<(), DbErr> {
    rows::Entity::update_many()
        .col_expr(rows::Column::State, Expr::value(state))
        .col_expr(rows::Column::Attempts, Expr::value(attempts))
        .col_expr(rows::Column::NextAttemptAt, Expr::value(next_attempt_at))
        .col_expr(
            rows::Column::LastError,
            Expr::value(last_error.map(str::to_string)),
        )
        .col_expr(rows::Column::ReportedAt, Expr::value(reported_at))
        .col_expr(rows::Column::UpdatedAt, Expr::value(Utc::now()))
        .filter(rows::Column::Id.eq(claimed.id))
        .filter(rows::Column::NextAttemptAt.eq(claimed.next_attempt_at))
        .filter(rows::Column::State.eq(WebhookState::Removing))
        .exec(conn)
        .await
        .map(|_| ())
}
