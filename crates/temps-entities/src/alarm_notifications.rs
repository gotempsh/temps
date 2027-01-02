// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A notification an alarm owes: it fired, its severity was raised, or it
//! resolved. Written with the change it announces and sent until a
//! destination accepts it or its attempts run out.

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "alarm_notifications")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub alarm_id: i32,
    /// Every alarm this notification is about, `alarm_id` included.
    pub alarm_ids: Vec<i32>,
    /// Those of them it named when it was delivered; `None` for all.
    pub sent_alarm_ids: Option<Vec<i32>>,
    /// Where the alarm happened, also once that was deleted.
    pub project_id: Option<i32>,
    pub environment_id: Option<i32>,
    /// The Temps Cloud account linked when the alarm fired, the only one that
    /// is told. Empty when none was linked, `None` while not known.
    pub cloud_account: Option<String>,
    /// `fired`, `raised` (its severity) or `resolved`.
    pub kind: String,
    /// Notifications that share it are sent in the order of their ids.
    pub order_key: String,
    /// The notification's id in every attempt.
    #[sea_orm(unique)]
    pub notification_id: String,
    /// The alarm's severity when this was written, then when it was sent.
    pub severity: String,
    /// Provider types left out; `None` when whoever raised the alarm decides.
    pub excluded_kinds: Option<Json>,
    /// Title, message and metadata of a notification about several alarms.
    pub content: Option<Json>,
    /// `pending`, `delivered`, `failed`, `no_destination`, `throttled` or
    /// `dropped`.
    pub status: String,
    /// Attempts started, including one cut short by a restart.
    pub attempts: i32,
    /// Whether it was held back as a repeat of a similar one.
    pub held_back: bool,
    pub next_attempt_at: DBDateTime,
    /// Who is sending it, and until when nobody else may.
    pub claim: Option<Uuid>,
    pub claimed_until: Option<DBDateTime>,
    /// The destinations that accepted it.
    pub destinations: Json,
    /// Why the last attempt failed. Names no address and carries no secret.
    pub last_error: Option<String>,
    pub created_at: DBDateTime,
    pub settled_at: Option<DBDateTime>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::alarms::Entity",
        from = "Column::AlarmId",
        to = "super::alarms::Column::Id"
    )]
    Alarm,
}

impl Related<super::alarms::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Alarm.def()
    }
}

#[async_trait]
impl ActiveModelBehavior for ActiveModel {}
