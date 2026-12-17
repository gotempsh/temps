// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "status_monitors")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub project_id: i32,
    pub environment_id: Option<i32>,
    pub name: String,
    pub monitor_type: String, // web, api, desktop
    pub check_path: Option<String>,
    pub check_path_revision: i64,
    pub check_interval_seconds: i32,
    pub is_active: bool,
    pub is_managed: bool,
    /// When this monitor is next due for a health check.
    ///
    /// `None` means "never scheduled" and is treated as due immediately, so
    /// rows created before the due-based scheduler (or by any code path that
    /// does not set it) are still picked up on the next sweep. The scheduler
    /// stamps `now() + check_interval_seconds` after every probe.
    pub next_check_at: Option<DBDateTime>,
    /// `environment`, or the check run against `target`: `http`, `tcp`,
    /// `tls` or `dns` (ADR 108 D3, D4).
    pub check_kind: String,
    /// URL, `host:port` or hostname of a monitor outside Temps.
    pub target: Option<String>,
    /// Typed settings of a target monitor's check; no secret values.
    pub check_spec: Option<Json>,
    /// HTTP request headers and body, encrypted with `EncryptionService`.
    pub request_encrypted: Option<String>,
    /// Also check from the cluster's worker nodes; down only when most
    /// locations agree (ADR 108 D5). Target monitors only.
    pub probe_from_nodes: bool,
    /// What each location reported on the latest check of a monitor checked
    /// from worker nodes. Written by the scheduler only.
    pub location_results: Option<Json>,
    /// Which HTTP statuses count as up for an environment monitor: a JSON
    /// list of codes, classes and ranges. `None` is the default, any
    /// response below 500. Target monitors use `check_spec` instead.
    pub accepted_statuses: Option<Json>,
    /// Failed checks in a row that open an outage, 2 to 10; `None` is the default of 1 and is never stored as a number.
    pub failure_threshold: Option<i32>,
    pub created_at: DBDateTime,
    pub updated_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::projects::Entity",
        from = "Column::ProjectId",
        to = "super::projects::Column::Id"
    )]
    Project,
    #[sea_orm(
        belongs_to = "super::environments::Entity",
        from = "Column::EnvironmentId",
        to = "super::environments::Column::Id"
    )]
    Environment,
    #[sea_orm(has_many = "super::status_checks::Entity")]
    StatusChecks,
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

impl Related<super::status_checks::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::StatusChecks.def()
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
