// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Decide which existing deployment tokens are the ones deployments get
//! injected, after `m20261222_000001_deployment_tokens_auto_injected`
//! committed.
//!
//! One transaction per project, so a run holds row locks on the few tokens one
//! project's deploys minted, for one short statement. There is no cursor to
//! keep: a token still undecided is the work left, so a run that was cut off
//! is resumed by the next one, and a run after everything is decided only
//! reads. Nothing waits for this to finish, because the token service settles
//! a project itself before it uses the project's tokens.

use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, TransactionTrait};
use temps_entities::deployment_tokens::{
    projects_with_unsettled_injected_tokens, settle_injected_tokens,
};

/// Projects looked up at a time.
const PROJECTS_PER_PAGE: i64 = 500;

/// What one run did, for the caller's log line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InjectedTokenBackfillSummary {
    /// Projects settled by this run.
    pub projects: u64,
    /// Tokens decided by this run, whether or not they became the injected one.
    pub tokens: u64,
}

/// Settle every project whose injected token an older release minted. Safe to
/// run on every startup and next to a running server.
///
/// A project that fails (a row locked for too long, say) does not hold back
/// the ones after it: the first failure is returned once all were tried, so
/// the caller runs this again for what is left.
pub async fn settle_injected_deployment_tokens(
    db: &DatabaseConnection,
) -> Result<InjectedTokenBackfillSummary, DbErr> {
    let mut summary = InjectedTokenBackfillSummary::default();
    let mut first_failure = None;
    let mut after = 0;
    loop {
        let projects =
            projects_with_unsettled_injected_tokens(db, after, PROJECTS_PER_PAGE).await?;
        let Some(last) = projects.last() else {
            break;
        };
        after = *last;
        for project_id in projects {
            match settle_project(db, project_id).await {
                Ok(tokens) => {
                    summary.projects += 1;
                    summary.tokens += tokens;
                }
                Err(error) => {
                    tracing::warn!(
                        project_id,
                        error = %error,
                        "Could not settle which deployment token of the project is injected"
                    );
                    first_failure.get_or_insert(error);
                }
            }
        }
    }
    match first_failure {
        Some(error) => Err(error),
        None => Ok(summary),
    }
}

async fn settle_project(db: &DatabaseConnection, project_id: i32) -> Result<u64, DbErr> {
    let txn = db.begin().await?;
    txn.execute_unprepared("SET LOCAL lock_timeout='5s'; SET LOCAL statement_timeout='60s'")
        .await?;
    let tokens = settle_injected_tokens(&txn, project_id).await?;
    txn.commit().await?;
    Ok(tokens)
}
