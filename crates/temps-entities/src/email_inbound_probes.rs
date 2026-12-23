// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A round-trip test: Temps sends a probe from the provider to a throwaway
//! address on the receiving domain and records when it comes back.

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "email_inbound_probes")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    pub inbound_domain_id: i32,
    pub recipient: String,
    /// Message id SES returned when it accepted the probe.
    pub provider_message_id: Option<String>,
    pub sent_at: Option<DBDateTime>,
    /// When the probe's receipt notification reached Temps.
    pub received_at: Option<DBDateTime>,
    /// Why sending failed, if it did.
    pub error: Option<String>,
    pub created_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::email_inbound_domains::Entity",
        from = "Column::InboundDomainId",
        to = "super::email_inbound_domains::Column::Id"
    )]
    InboundDomain,
}

impl Related<super::email_inbound_domains::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::InboundDomain.def()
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
