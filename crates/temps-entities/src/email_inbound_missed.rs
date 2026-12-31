// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A message SES stored whose notification never arrived, found by the
//! recovery sweep and waiting for the ingest worker, which reads everything
//! about it from the object. Deleted once the message is taken in.
//!
//! Not a receipt: an older release that runs against this schema would read
//! one as a notification, fail, and give the message up.

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "email_inbound_missed")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub inbound_domain_id: i32,
    /// Unique per domain: a message is queued once.
    pub ses_message_id: String,
    pub s3_key: String,
    /// When SES stored it, by S3's clock.
    pub stored_at: DBDateTime,
    /// Processing passes started so far, including one cut short by a
    /// restart.
    pub attempts: i32,
    /// Passes that ended with an error; the worker stops retrying at a
    /// limit.
    pub failures: i32,
    pub last_error: Option<String>,
    pub updated_at: DBDateTime,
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
    async fn before_save<C>(mut self, _db: &C, _insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        self.updated_at = Set(chrono::Utc::now());
        Ok(self)
    }
}
