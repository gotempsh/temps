// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One webhook's progress on one outbox event. Each webhook succeeds, is
//! retried and gives up on its own, so an endpoint that is down neither
//! holds back nor repeats delivery to the others. Each attempt is recorded
//! in `webhook_deliveries` under `delivery_id`.

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "webhook_outbox_targets")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub outbox_id: i64,
    #[sea_orm(primary_key, auto_increment = false)]
    pub webhook_id: i32,
    /// Stable id of this event's delivery to this webhook in
    /// `webhook_deliveries`; `None` until the first attempt is recorded.
    pub delivery_id: Option<i32>,
    /// Attempts the dispatcher sent.
    pub attempts: i32,
    /// An attempt got a 2xx.
    pub delivered_at: Option<DBDateTime>,
    /// Out of attempts, or the webhook stopped listening for this event.
    pub gave_up_at: Option<DBDateTime>,
    pub created_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::webhook_outbox::Entity",
        from = "Column::OutboxId",
        to = "super::webhook_outbox::Column::Id"
    )]
    Outbox,
    #[sea_orm(
        belongs_to = "super::webhooks::Entity",
        from = "Column::WebhookId",
        to = "super::webhooks::Column::Id"
    )]
    Webhook,
}

impl Related<super::webhook_outbox::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Outbox.def()
    }
}

impl Related<super::webhooks::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Webhook.def()
    }
}

#[async_trait]
impl ActiveModelBehavior for ActiveModel {
    async fn before_save<C>(mut self, _db: &C, insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        if insert && self.created_at.is_not_set() {
            self.created_at = Set(chrono::Utc::now());
        }
        Ok(self)
    }
}
