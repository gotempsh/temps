// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The single row holding the head of the tamper-evident audit log (ADR-139).

use sea_orm::entity::prelude::*;
use temps_core::DBDateTime;

#[derive(Clone, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "audit_chain_state")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub singleton: bool,
    /// The chain's HMAC key, encrypted with `EncryptionService`. `None` until
    /// the application first uses the chain.
    pub signing_key_encrypted: Option<String>,
    pub started_at: DBDateTime,
    /// Rows up to this id were written before the chain existed.
    pub predates_max_id: i32,
    pub head_seq: i64,
    #[sea_orm(column_type = "VarBinary(StringLen::None)", nullable)]
    pub head_hash: Option<Vec<u8>>,
    #[sea_orm(column_type = "VarBinary(StringLen::None)", nullable)]
    pub head_seal: Option<Vec<u8>>,
    pub updated_at: DBDateTime,
}

/// Leaves the encrypted key out, so it cannot reach a log line.
impl std::fmt::Debug for Model {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("audit_chain_state::Model")
            .field("has_signing_key", &self.signing_key_encrypted.is_some())
            .field("started_at", &self.started_at)
            .field("predates_max_id", &self.predates_max_id)
            .field("head_seq", &self.head_seq)
            .finish_non_exhaustive()
    }
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
