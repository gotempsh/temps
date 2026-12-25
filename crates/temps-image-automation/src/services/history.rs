// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What became of the deployments an image source asked for (ADR-140 D15).
//!
//! Read from the deployments themselves, whose trigger context names the
//! source. Nothing copies it to the source, so it is never behind and there
//! is nothing to repair after a crash.

use sea_orm::{DatabaseBackend, FromQueryResult, Statement};
use temps_entities::environment_image_sources as sources;

use super::source_service::ImageSourceService;
use crate::error::ImageAutomationError;

/// A deployment a source asked for.
#[derive(Debug, Clone, PartialEq, Eq, FromQueryResult)]
pub struct SourceDeployment {
    pub deployment_id: i32,
    pub state: String,
    pub tag: Option<String>,
    pub digest: Option<String>,
    outcome: String,
}

/// The newest deployment a source asked for, whatever its state, and the
/// newest ones that went live and that failed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceHistory {
    pub last_deployment: Option<SourceDeployment>,
    pub last_deployed: Option<SourceDeployment>,
    pub last_failed: Option<SourceDeployment>,
}

/// The newest deployment of each outcome. One that was superseded after it
/// went live is `stopped`; a paused one is live and not running.
const HISTORY_SQL: &str = r#"
WITH of_source AS (
    SELECT d.id AS deployment_id,
           d.state,
           d.context_vars->>'image_tag' AS tag,
           d.context_vars->>'image_digest' AS digest,
           CASE
               WHEN d.state IN ('completed', 'deployed', 'paused', 'stopped') THEN 'deployed'
               WHEN d.state = 'failed' THEN 'failed'
               ELSE 'other'
           END AS outcome
    FROM deployments d
    WHERE d.project_id = $1
      AND d.environment_id = $2
      AND d.context_vars->>'image_source_id' = $3
)
SELECT DISTINCT ON (outcome) deployment_id, state, tag, digest, outcome
FROM of_source
ORDER BY outcome, deployment_id DESC
"#;

impl ImageSourceService {
    pub async fn history(
        &self,
        source: &sources::Model,
    ) -> Result<SourceHistory, ImageAutomationError> {
        let rows = SourceDeployment::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            HISTORY_SQL,
            [
                source.project_id.into(),
                source.environment_id.into(),
                source.id.to_string().into(),
            ],
        ))
        .all(self.db())
        .await
        .map_err(ImageAutomationError::database(
            "load the deployments of the image source",
        ))?;
        let newest = |outcome: &str| rows.iter().find(|row| row.outcome == outcome).cloned();
        Ok(SourceHistory {
            last_deployed: newest("deployed"),
            last_failed: newest("failed"),
            last_deployment: rows.into_iter().max_by_key(|row| row.deployment_id),
        })
    }
}
