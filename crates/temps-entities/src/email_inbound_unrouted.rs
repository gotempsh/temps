// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Metadata of mail sent to an address nobody set up. No body is kept; rows
//! are deleted after 7 days.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "email_inbound_unrouted")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub inbound_domain_id: i32,
    pub ses_message_id: String,
    pub recipient: String,
    pub from_address: String,
    pub subject: Option<String>,
    pub spam_verdict: Option<String>,
    pub virus_verdict: Option<String>,
    pub received_at: DBDateTime,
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

impl ActiveModelBehavior for ActiveModel {}
