// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One link of the tamper-evident audit log (ADR-139).

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "audit_chain_links")]
pub struct Model {
    /// Position in the chain, starting at 1 without gaps.
    #[sea_orm(primary_key, auto_increment = false)]
    pub seq: i64,
    /// The last position this link covers: `seq` for an entry, later for an
    /// `expired` link standing for a run of rows retention removed.
    pub last_seq: i64,
    /// `entry` or `expired`.
    pub kind: String,
    /// Version of the encoding `content_hash` and `hash` were computed with.
    pub version: i16,
    /// The audit row. Not a foreign key: the link must outlive the row.
    pub audit_log_id: Option<i32>,
    /// The actor when the row was linked. Deleting the account clears the
    /// row's own reference; this keeps the content checkable.
    pub user_id: Option<i32>,
    pub operation_type: String,
    pub audit_date: DBDateTime,
    /// SHA-256 of the row's content. `None` for an `expired` link.
    #[sea_orm(column_type = "VarBinary(StringLen::None)", nullable)]
    pub content_hash: Option<Vec<u8>>,
    #[sea_orm(column_type = "VarBinary(StringLen::None)")]
    pub prev_hash: Vec<u8>,
    #[sea_orm(column_type = "VarBinary(StringLen::None)")]
    pub hash: Vec<u8>,
    /// HMAC over `hash` with this instance's signing key.
    #[sea_orm(column_type = "VarBinary(StringLen::None)")]
    pub seal: Vec<u8>,
    pub sealed_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
