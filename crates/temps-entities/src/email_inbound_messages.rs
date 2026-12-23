// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A received email, parsed. The raw message stays in the user's S3 bucket.

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "email_inbound_messages")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    pub inbound_domain_id: i32,
    /// `None` once the address is deleted; the mail stays with its project.
    pub address_id: Option<i32>,
    pub project_id: i32,
    /// The address this copy was delivered to, lowercase.
    pub recipient: String,
    /// The `tag` of `local+tag@domain`, if any.
    pub plus_tag: Option<String>,
    pub ses_message_id: String,
    pub message_id_header: Option<String>,
    pub in_reply_to: Option<String>,
    pub from_address: String,
    pub from_name: Option<String>,
    pub reply_to: Option<String>,
    pub to_addresses: Json,
    pub cc_addresses: Json,
    pub subject: Option<String>,
    pub text_body: Option<String>,
    pub html_body: Option<String>,
    /// A body was cut to the storage cap; the full message is in S3.
    pub body_truncated: bool,
    pub s3_bucket: String,
    pub s3_key: String,
    pub size_bytes: i64,
    pub spam_verdict: Option<String>,
    pub virus_verdict: Option<String>,
    pub spf_verdict: Option<String>,
    pub dkim_verdict: Option<String>,
    pub dmarc_verdict: Option<String>,
    pub received_at: DBDateTime,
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
    #[sea_orm(
        belongs_to = "super::email_inbound_addresses::Entity",
        from = "Column::AddressId",
        to = "super::email_inbound_addresses::Column::Id"
    )]
    Address,
    #[sea_orm(has_many = "super::email_inbound_attachments::Entity")]
    Attachments,
}

impl Related<super::email_inbound_domains::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::InboundDomain.def()
    }
}

impl Related<super::email_inbound_addresses::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Address.def()
    }
}

impl Related<super::email_inbound_attachments::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Attachments.def()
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
