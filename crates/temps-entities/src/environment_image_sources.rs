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
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr};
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
    /// Incremented by every configuration write. A scan stores its result
    /// only while the generation it read is still current.
    pub generation: i32,
    /// Increased by every claim of the source for a scan, and by a request
    /// to scan now. A scan stores a result only while the number it claimed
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
    /// `ok`, `no_match` (the registry was read and no tag qualifies) or
    /// `failed`; `None` before the first scan.
    pub last_scan_status: Option<String>,
    /// Why the last scan failed, without credentials or registry-supplied
    /// text. `None` after a successful scan.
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
