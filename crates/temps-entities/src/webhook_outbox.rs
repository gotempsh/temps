// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A webhook event a producer must not lose. Inserted in the same
//! transaction as the data it announces; the webhook dispatcher delivers it
//! to each subscribed webhook ([`super::webhook_outbox_targets`]) and sets
//! `settled_at` once none is still owed it.

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "webhook_outbox")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    /// The event's `id` in every delivery and retry of it.
    #[sea_orm(unique)]
    pub event_id: String,
    /// Wire name of the event type (`email.received`).
    pub event_type: String,
    pub project_id: i32,
    /// The producer's job for this event type, as JSON. Metadata only.
    pub payload: Json,
    /// Dispatch passes started, including one cut short by a restart.
    pub passes: i32,
    /// When the next pass may claim the row.
    pub next_attempt_at: DBDateTime,
    /// Every target was delivered or given up on.
    pub settled_at: Option<DBDateTime>,
    pub created_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(has_many = "super::webhook_outbox_targets::Entity")]
    Targets,
}

impl Related<super::webhook_outbox_targets::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Targets.def()
    }
}

#[async_trait]
impl ActiveModelBehavior for ActiveModel {
    async fn before_save<C>(mut self, _db: &C, insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        if insert {
            let now = chrono::Utc::now();
            if self.created_at.is_not_set() {
                self.created_at = Set(now);
            }
            if self.next_attempt_at.is_not_set() {
                self.next_attempt_at = Set(now);
            }
            if self.passes.is_not_set() {
                self.passes = Set(0);
            }
        }
        Ok(self)
    }
}
