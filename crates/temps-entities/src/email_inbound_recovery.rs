// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How far a receiving domain's bucket was compared with what Temps took in,
//! and how much mail that brought back. One row per receiving domain.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "email_inbound_recovery")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub inbound_domain_id: i32,
    /// Every object stored up to this time was compared; later scans only
    /// look at newer ones.
    pub swept_through: DBDateTime,
    /// When the unfinished scan started. `None` between scans.
    pub scan_started_at: Option<DBDateTime>,
    /// Last key the unfinished scan looked at; it continues after it.
    pub scan_after_key: Option<String>,
    /// Last time the bucket was listed without an error.
    pub last_swept_at: Option<DBDateTime>,
    /// Why the last sweep could not list the bucket.
    pub last_error: Option<String>,
    /// Messages stored because the sweep found them.
    pub recovered_messages: i64,
    pub last_recovered_at: Option<DBDateTime>,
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
