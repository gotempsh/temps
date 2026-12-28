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
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveEnum, ActiveValue::Set, ConnectionTrait, DatabaseBackend, DbErr, Statement, UpdateMany,
};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

use crate::types::JobStatus;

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
    /// Why it is paused: [`PAUSED_AFTER_ROLLBACK`], or `None` when a person
    /// paused it. Means nothing while the source is not paused.
    pub pause_reason: Option<String>,
    /// Incremented by every configuration write. A scan stores its result
    /// only while the generation it read is still current.
    pub generation: i32,
    /// Increased by every claim of the source for a scan, by a request to
    /// scan now and by a rollback of the environment. A scan stores a result only while the number it claimed
    /// with is still this one, so of two scans running at once (a claim can
    /// expire before its scan ends) only the one claimed last writes.
    pub claim_seq: i64,
    /// When the source is next due. Claiming a scan moves it ahead.
    pub next_scan_at: DBDateTime,
    /// Until when the registry asked not to be called (it answered a scan of
    /// a source on this host with HTTP 429). `None` when it never did; a time
    /// in the past means nothing. Saving a shorter interval does not schedule
    /// a scan before it.
    pub registry_wait_until: Option<DBDateTime>,
    /// Failed scans since the last successful one; drives the backoff.
    pub consecutive_failures: i32,
    pub last_scan_at: Option<DBDateTime>,
    /// `ok`, `no_match` (the registry was read and no tag qualifies),
    /// [`STATUS_HELD`] or `failed`; `None` before the first scan.
    pub last_scan_status: Option<String>,
    /// Why the last scan failed or what its image waits for, without
    /// credentials or registry-supplied text. `None` after any other scan.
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
    /// `claim_seq` of the scan that recorded `last_attempted_digest`: the
    /// identity of that attempt. The deployment request carries it, and a
    /// request whose number is not this one any more creates no deployment.
    /// `None` when nothing is attempted.
    pub last_attempt_seq: Option<i64>,
    /// When the attempt needed nothing more: its deployment was created, or
    /// the environment already ran the image. `None` while the deployment
    /// request is still on its way, or was lost.
    pub last_attempt_settled_at: Option<DBDateTime>,
    /// When the deployment request of an attempt that never settled was sent
    /// a second time. It is sent again at most once per attempt.
    pub last_attempt_resent_at: Option<DBDateTime>,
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

/// `last_scan_status` when there is an image to deploy and it waits for
/// something in the environment ([`deployment_hold`]).
pub const STATUS_HELD: &str = "held";
/// `pause_reason` of a source paused because its environment was rolled back.
pub const PAUSED_AFTER_ROLLBACK: &str = "rollback";

/// Show that the image waits, and scan again within five minutes: soon even
/// for a source that is read once a day, and never before the registry's own
/// wait has passed. `LEAST` and `GREATEST` ignore a NULL.
pub fn hold(update: UpdateMany<Entity>, reason: &str) -> UpdateMany<Entity> {
    update
        .col_expr(Column::LastScanAt, Expr::cust("now()"))
        .col_expr(
            Column::LastScanStatus,
            Expr::value(Some(STATUS_HELD.to_string())),
        )
        .col_expr(Column::LastScanError, Expr::value(Some(reason.to_string())))
        .col_expr(Column::ConsecutiveFailures, Expr::value(0))
        .col_expr(
            Column::NextScanAt,
            Expr::cust(
                "LEAST(next_scan_at, GREATEST(now() + interval '5 minutes', registry_wait_until))",
            ),
        )
}

/// Why no image of `source` may be deployed to its environment now, or
/// `None` when one may.
///
/// - The deployment the environment runs is paused: a new one would start
///   what an operator stopped.
/// - Somebody else's deployment is on its way, a rollback or a failover
///   recovery included: creating another one would cancel it. A deployment
///   this source asked for earlier is not somebody else's; the newer image
///   replaces it. Neither is one that has been `pending` for two minutes
///   without a single job: it was abandoned before it was planned, and
///   nothing will ever run it. The deployment the environment runs is on its
///   way for as long as one of its jobs is running: it serves before it is
///   done. Its state alone does not say so, because one that a restart cut
///   short after that point goes on serving as `running`.
pub async fn deployment_hold<C: ConnectionTrait>(
    connection: &C,
    source: &Model,
) -> Result<Option<String>, DbErr> {
    let Some(row) = connection
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            r#"
SELECT (SELECT current.id FROM deployments current
        WHERE current.id = environment.current_deployment_id
          AND current.environment_id = environment.id
          AND current.state = 'paused') AS paused,
       (SELECT max(other.id) FROM deployments other
        WHERE other.project_id = environment.project_id
          AND other.environment_id = environment.id
          AND other.state IN ('pending', 'running', 'deploying', 'built', 'ready')
          AND (other.id IS DISTINCT FROM environment.current_deployment_id
               OR EXISTS (SELECT 1 FROM deployment_jobs job
                          WHERE job.deployment_id = other.id AND job.status = $4))
          AND other.context_vars ->> 'image_source_id' IS DISTINCT FROM $3
          AND (other.state <> 'pending'
               OR other.created_at > now() - interval '2 minutes'
               OR EXISTS (SELECT 1 FROM deployment_jobs job
                          WHERE job.deployment_id = other.id))) AS in_progress
FROM environments environment
WHERE environment.id = $1 AND environment.project_id = $2
"#,
            [
                source.environment_id.into(),
                source.project_id.into(),
                source.id.to_string().into(),
                JobStatus::Running.to_value().into(),
            ],
        ))
        .await?
    else {
        return Ok(None);
    };
    if let Some(paused) = row.try_get::<Option<i32>>("", "paused")? {
        return Ok(Some(format!(
            "Deployment {paused}, which the environment runs, is paused. The image is deployed \
             after it is resumed"
        )));
    }
    Ok(row
        .try_get::<Option<i32>>("", "in_progress")?
        .map(|in_progress| {
            format!(
                "Deployment {in_progress} of the environment is still in progress. The image is \
                 deployed after it"
            )
        }))
}

/// The environment is being rolled back: nothing its image source has asked
/// for so far may be deployed any more, however late its request arrives, so
/// the attempt loses its number and keeps its digest. A request that was given
/// back, or that a redeploy is waiting to make, has no digest; then it is the
/// image the source saw last. `claim_seq` moves too, so a scan in flight
/// stores nothing: its copy of the source still has the number that was taken
/// away, and giving back an attempt of its own would restore it.
///
/// An attempt whose deployment was already created counts as settled from
/// here on, planned or not: once the number is gone nobody else can say so,
/// and it is how the deployment is still shown as the one it led to.
///
/// The rollback also says the newer image is bad, and in an environment
/// people depend on the next push must not replace it unasked: the source of
/// a protected environment, or of the project's production one (identified by
/// name, as everywhere else), is paused. `generation` moves with that, so a
/// form that was open before is refused instead of resuming the source.
///
/// Called in the transaction that admits the rollback to run. One that is
/// refused, or that waits for an approval, has not rolled anything back yet.
///
/// Returns the id of the source when this call paused it.
pub async fn stop_for_rollback<C: ConnectionTrait>(
    connection: &C,
    project_id: i32,
    environment_id: i32,
) -> Result<Option<i32>, DbErr> {
    connection
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            r#"
WITH before AS (
    SELECT s.id,
           s.paused = false
           AND (e.protected OR lower(e.name) = 'production' OR lower(e.slug) = 'production')
               AS pauses
    FROM environment_image_sources s
    JOIN environments e ON e.id = s.environment_id
    WHERE s.environment_id = $1 AND s.project_id = $2
    FOR UPDATE OF s
)
UPDATE environment_image_sources s
SET last_attempt_seq = NULL,
    last_attempt_settled_at = CASE
        WHEN s.last_attempt_settled_at IS NULL AND EXISTS (
            SELECT 1 FROM deployments d
            WHERE d.project_id = $2 AND d.environment_id = $1
              AND d.context_vars ->> 'image_source_id' = s.id::text
              AND d.context_vars ->> 'image_attempt' = s.last_attempt_seq::text
        ) THEN now() ELSE s.last_attempt_settled_at END,
    last_attempted_tag = CASE WHEN s.last_attempted_digest IS NULL
                              THEN s.last_seen_tag ELSE s.last_attempted_tag END,
    last_attempted_digest = COALESCE(s.last_attempted_digest, s.last_seen_digest),
    claim_seq = s.claim_seq + 1,
    paused = s.paused OR before.pauses,
    pause_reason = CASE WHEN before.pauses THEN $3 ELSE s.pause_reason END,
    generation = s.generation + CASE WHEN before.pauses THEN 1 ELSE 0 END,
    updated_at = now()
FROM before
WHERE s.id = before.id
RETURNING s.id AS source_id, before.pauses
"#,
            [
                environment_id.into(),
                project_id.into(),
                PAUSED_AFTER_ROLLBACK.into(),
            ],
        ))
        .await?
        .map(|row| {
            let source_id: i32 = row.try_get("", "source_id")?;
            Ok(row.try_get::<bool>("", "pauses")?.then_some(source_id))
        })
        .transpose()
        .map(Option::flatten)
}
