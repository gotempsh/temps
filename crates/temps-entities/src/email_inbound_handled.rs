// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A received message Temps finished with, whatever became of it. Its object
//! can outlive the stored message (deleting one leaves the object until it
//! expires), so the recovery sweep asks here before taking an object in. Rows
//! are deleted once the sweep is past their arrival time.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "email_inbound_handled")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub inbound_domain_id: i32,
    #[sea_orm(primary_key, auto_increment = false)]
    pub ses_message_id: String,
    pub arrived_at: DBDateTime,
    /// Recipients it was handled for: `["support@example.com"]`. A later
    /// notification is only processed for others.
    #[sea_orm(column_type = "JsonBinary")]
    pub recipients: Json,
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
