// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What became of the deployments an image source asked for (ADR-140 D15).
//!
//! Read from the deployments themselves, whose trigger context names the
//! source. Nothing copies it to the source, so it is never behind and there
//! is nothing to repair after a crash.

use sea_orm::{ActiveEnum, DatabaseBackend, DatabaseConnection, FromQueryResult, Statement};
use temps_entities::environment_image_sources as sources;
use temps_entities::types::JobStatus;

use crate::error::ImageAutomationError;

/// A deployment a source asked for.
#[derive(Debug, Clone, PartialEq, Eq, FromQueryResult)]
pub struct SourceDeployment {
    pub deployment_id: i32,
    pub state: String,
    pub tag: Option<String>,
    pub digest: Option<String>,
    outcome: String,
    /// The attempt it was asked for by (ADR-140 D10).
    attempt: Option<String>,
}

/// The deployment of a source's last request, and its newest ones that went
/// live and that failed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceHistory {
    /// `None` while the last request has no deployment yet: the newest one
    /// is then an earlier request's, perhaps of the same image.
    pub last_deployment: Option<SourceDeployment>,
    pub last_deployed: Option<SourceDeployment>,
    pub last_failed: Option<SourceDeployment>,
}

/// The newest deployment of each outcome. A paused one is live and not
/// running. One that was superseded after it went live is `stopped`, and so is
/// one that failed and was torn down: the job that takes a deployment live
/// tells the first, and any job that failed tells the second.
const HISTORY_SQL: &str = r#"
WITH of_source AS (
    SELECT d.id AS deployment_id,
           d.state,
           d.context_vars->>'image_tag' AS tag,
           d.context_vars->>'image_digest' AS digest,
           CASE
               WHEN d.state IN ('completed', 'deployed', 'paused') THEN 'deployed'
               WHEN d.state = 'stopped' AND EXISTS (
                   SELECT 1 FROM deployment_jobs job
                   WHERE job.deployment_id = d.id
                     AND job.job_id = 'mark_deployment_complete'
                     AND job.status = $4
               ) THEN 'deployed'
               WHEN d.state = 'failed' OR (d.state = 'stopped' AND EXISTS (
                   SELECT 1 FROM deployment_jobs job
                   WHERE job.deployment_id = d.id AND job.status = $5
               )) THEN 'failed'
               ELSE 'other'
           END AS outcome,
           d.context_vars->>'image_attempt' AS attempt
    FROM deployments d
    WHERE d.project_id = $1
      AND d.environment_id = $2
      AND d.context_vars->>'image_source_id' = $3
)
SELECT DISTINCT ON (outcome) deployment_id, state, tag, digest, outcome, attempt
FROM of_source
ORDER BY outcome, deployment_id DESC
"#;

/// Read the history of `source`.
pub(super) async fn of_source(
    db: &DatabaseConnection,
    source: &sources::Model,
) -> Result<SourceHistory, ImageAutomationError> {
    let rows = SourceDeployment::find_by_statement(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        HISTORY_SQL,
        [
            source.project_id.into(),
            source.environment_id.into(),
            source.id.to_string().into(),
            JobStatus::Success.to_value().into(),
            JobStatus::Failure.to_value().into(),
        ],
    ))
    .all(db)
    .await
    .map_err(ImageAutomationError::database(
        "load the deployments of the image source",
    ))?;
    let newest = |outcome: &str| rows.iter().find(|row| row.outcome == outcome).cloned();
    Ok(SourceHistory {
        last_deployed: newest("deployed"),
        last_failed: newest("failed"),
        last_deployment: rows
            .into_iter()
            .max_by_key(|row| row.deployment_id)
            .filter(|newest| is_of_last_request(newest, source)),
    })
}

/// Whether `deployment` is what the source's last request led to. A rollback
/// takes the attempt's number away and keeps its digest: nothing is on its
/// way then, and the image itself is what tells. Unless that attempt never
/// settled: it was retired before its deployment was planned, and one of the
/// same image is an earlier request's.
fn is_of_last_request(deployment: &SourceDeployment, source: &sources::Model) -> bool {
    match source.last_attempt_seq {
        Some(attempt) => deployment.attempt.as_deref() == Some(attempt.to_string().as_str()),
        None => {
            source.last_attempt_settled_at.is_some()
                && deployment.digest.is_some()
                && deployment.digest == source.last_attempted_digest
        }
    }
}
