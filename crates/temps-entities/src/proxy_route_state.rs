// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Route changes a separate `temps proxy` process has applied.
//!
//! One row per running proxy process (split topology). `applied_change` is
//! the highest value of the `route_change_seq` sequence the process had read
//! before a route reload that then succeeded, so every route change numbered
//! at or below it is in that process's route table. Code that retires a
//! replica takes the next sequence value after its change committed and
//! waits until every row with a recent `heartbeat_at` has applied it, before
//! stopping the container.

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ConnectionTrait, DbErr};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "proxy_route_state")]
pub struct Model {
    /// Random per process start; a restarted proxy gets a new row.
    #[sea_orm(primary_key, auto_increment = false)]
    pub process_id: Uuid,
    /// Host the process runs on, for naming a lagging proxy in logs.
    pub hostname: String,
    /// Process id on that host, for the same reason.
    pub pid: i64,
    /// Highest `route_change_seq` value the process has applied. 0 until its
    /// first reload.
    pub applied_change: i64,
    /// When the process first wrote its row.
    pub started_at: DBDateTime,
    /// Last heartbeat. A row whose heartbeat is older than the liveness
    /// window belongs to a process that stopped, and is not waited for.
    pub heartbeat_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

#[async_trait]
impl ActiveModelBehavior for ActiveModel {
    async fn before_save<C>(self, _db: &C, _insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        Ok(self)
    }
}
