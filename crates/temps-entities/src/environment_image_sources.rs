// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The image an environment follows in a registry (ADR-140).
//!
//! One optional row per environment. The reconciler scans the registry on the
//! row's interval, resolves the tag its policy selects to a digest, and queues
//! a deployment of `registry_host/repository@digest` when that digest is not
//! the one it last attempted.

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DatabaseBackend, DbErr, Statement};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "environment_image_sources")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub project_id: i32,
    pub environment_id: i32,
    /// Registry host as written in an image reference, lowercase, with its
    /// port when it has one (`ghcr.io`, `registry.example.com:5000`). Docker
    /// Hub is always `docker.io`.
    pub registry_host: String,
    /// Repository path within the registry (`library/nginx`, `org/app`).
    pub repository: String,
    /// How the tag is chosen: `tag`, `semver`, `alphabetical` or `numerical`.
    pub policy: String,
    /// The tag to follow when `policy` is `tag`.
    pub tag: Option<String>,
    /// The version requirement when `policy` is `semver` (`>=1.2.0, <2.0.0`).
    pub semver_range: Option<String>,
    /// Regular expression a whole tag must match to be considered. Its first
    /// capture group, when it has one, is the text that is compared.
    pub tag_pattern: Option<String>,
    /// Seconds between scans. Defaults to 300; between 60 and 86400.
    pub interval_seconds: i32,
    /// A paused source is never scanned. Defaults to `false`.
    pub paused: bool,
    /// Why it is paused: [`PAUSED_MANUALLY`] or [`PAUSED_AFTER_ROLLBACK`].
    /// `None` while it is not paused.
    pub pause_reason: Option<String>,
    pub paused_at: Option<DBDateTime>,
    /// The rollback that paused it, for [`PAUSED_AFTER_ROLLBACK`].
    pub paused_by_deployment_id: Option<i32>,
    /// The environment's newest deployment when a person last created,
    /// repointed or resumed the source, or asked it to deploy again. Only
    /// rollbacks and failed deployments newer than this one count.
    pub acknowledged_deployment_id: Option<i32>,
    /// Incremented by every configuration write. A scan stores its result
    /// only while the generation it read is still current.
    pub generation: i32,
    /// When the source is next due. Claiming a scan moves it ahead.
    pub next_scan_at: DBDateTime,
    /// Failed scans since the last successful one; drives the backoff.
    pub consecutive_failures: i32,
    pub last_scan_at: Option<DBDateTime>,
    /// `ok`, `no_match` (the registry was read and no tag qualifies),
    /// `held` (a new image was found and not deployed) or `failed`; `None`
    /// before the first scan.
    pub last_scan_status: Option<String>,
    /// Why the last scan failed or held the image back, without credentials
    /// or registry-supplied text. `None` after any other scan.
    pub last_scan_error: Option<String>,
    /// The tag the policy selected in the last successful scan.
    pub last_seen_tag: Option<String>,
    /// The digest `last_seen_tag` resolved to.
    pub last_seen_digest: Option<String>,
    /// The tag of the last digest a deployment was queued for.
    pub last_attempted_tag: Option<String>,
    /// The last digest a deployment was queued for. A scan deploys only when
    /// the registry resolves to a different one, so a rollback is not undone
    /// and a failed deployment is not retried in a loop.
    pub last_attempted_digest: Option<String>,
    pub last_attempted_at: Option<DBDateTime>,
    /// Identifies the last attempt. The queued job and the deployment made
    /// from it carry the same value, so a job is recognised as stale once the
    /// source moved on, and a lost one can be sent again without deploying
    /// twice. `None` when the digest needed no deployment.
    pub attempt_id: Option<Uuid>,
    /// The environment's newest deployment when the attempt was decided. A
    /// newer one that is not this attempt's means somebody deployed since.
    pub attempt_baseline_deployment_id: Option<i32>,
    /// When people were told that scans keep failing. Cleared by a scan that
    /// succeeds.
    pub failure_notified_at: Option<DBDateTime>,
    /// The user who last wrote the configuration.
    pub configured_by: Option<i32>,
    pub created_at: DBDateTime,
    pub updated_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::projects::Entity",
        from = "Column::ProjectId",
        to = "super::projects::Column::Id",
        on_update = "NoAction",
        on_delete = "Cascade"
    )]
    Project,
    #[sea_orm(
        belongs_to = "super::environments::Entity",
        from = "Column::EnvironmentId",
        to = "super::environments::Column::Id",
        on_update = "NoAction",
        on_delete = "Cascade"
    )]
    Environment,
}

impl Related<super::projects::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Project.def()
    }
}

impl Related<super::environments::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Environment.def()
    }
}

#[async_trait]
impl ActiveModelBehavior for ActiveModel {
    async fn before_save<C>(mut self, _db: &C, insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        let now = chrono::Utc::now();

        if insert {
            if self.created_at.is_not_set() {
                self.created_at = Set(now);
            }
            if self.updated_at.is_not_set() {
                self.updated_at = Set(now);
            }
        } else {
            self.updated_at = Set(now);
        }

        Ok(self)
    }
}

/// `pause_reason` of a source a person paused.
pub const PAUSED_MANUALLY: &str = "manual";
/// `pause_reason` of a source paused because its environment was rolled back.
pub const PAUSED_AFTER_ROLLBACK: &str = "rollback";

/// A source that [`pause_after_rollback`] paused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RollbackPause {
    pub source_id: i32,
    /// The rollback deployment it was paused for.
    pub deployment_id: i32,
}

/// A rollback says the newer image is bad, and in an environment people
/// depend on the next push must not replace it unasked. Environments are
/// that when they are protected or are the project's production one, which is
/// identified by name as everywhere else. `generation` moves, so a scan in
/// flight stores nothing.
const PAUSE_AFTER_ROLLBACK_SQL: &str = r#"
WITH rolled_back AS (
    SELECT s.id AS source_id, max(d.id) AS deployment_id
    FROM environment_image_sources s
    JOIN environments e ON e.id = s.environment_id
    JOIN deployments d ON d.environment_id = s.environment_id
    WHERE s.environment_id = $1
      AND s.paused = false
      AND (e.protected OR lower(e.name) = 'production' OR lower(e.slug) = 'production')
      AND d.id > COALESCE(s.acknowledged_deployment_id, 0)
      AND d.metadata->>'isRollback' = 'true'
    GROUP BY s.id
)
UPDATE environment_image_sources s
SET paused = true,
    pause_reason = $2,
    paused_at = now(),
    paused_by_deployment_id = r.deployment_id,
    generation = s.generation + 1,
    updated_at = now()
FROM rolled_back r
WHERE s.id = r.source_id AND s.paused = false
RETURNING r.source_id, r.deployment_id
"#;

/// Pause the environment's image source if a protected or production
/// environment was rolled back since a person last confirmed the source.
/// Returns what was paused, or `None` when there was nothing to pause.
pub async fn pause_after_rollback<C: ConnectionTrait>(
    connection: &C,
    environment_id: i32,
) -> Result<Option<RollbackPause>, DbErr> {
    connection
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            PAUSE_AFTER_ROLLBACK_SQL,
            [environment_id.into(), PAUSED_AFTER_ROLLBACK.into()],
        ))
        .await?
        .map(|row| {
            Ok(RollbackPause {
                source_id: row.try_get("", "source_id")?,
                deployment_id: row.try_get("", "deployment_id")?,
            })
        })
        .transpose()
}
