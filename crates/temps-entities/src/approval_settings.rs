// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The instance's second-person approval settings (ADR-136).
//!
//! One optional row with `id = 1`. No row means the defaults: approvals off.
//! The row exists once an administrator saves the settings.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

/// The only row's id; a `CHECK` on the table allows no other.
pub const SETTINGS_ROW_ID: i32 = 1;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "approval_settings")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: i32,
    /// Whether the gated actions wait for a second person. Defaults to `false`.
    pub enabled: bool,
    /// How long an account's second factor must have been enrolled before it
    /// can approve, in hours. Defaults to 24; 0 lets a new factor approve at once.
    pub approver_mfa_min_age_hours: i32,
    /// How long a request waits for a decision before it expires, in hours.
    /// Defaults to 24.
    pub request_ttl_hours: i32,
    /// The administrator who last saved the settings.
    pub updated_by: Option<i32>,
    pub created_at: DBDateTime,
    pub updated_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
