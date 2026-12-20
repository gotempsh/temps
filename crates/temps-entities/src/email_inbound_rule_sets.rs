// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A receipt rule set Temps created in an AWS account and region. Only the
//! set recorded here (same name and AWS creation time) is Temps' to change
//! or activate; a set with the same name that Temps did not create, or that
//! replaced Temps' set, belongs to the user.

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "email_inbound_rule_sets")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub account_id: String,
    pub region: String,
    pub name: String,
    /// The set's creation time as AWS reports it: with the name, what
    /// identifies the set Temps created.
    pub aws_created_at: Option<DBDateTime>,
    /// When that creation was recorded; `None` until a creation is.
    pub confirmed_at: Option<DBDateTime>,
    /// The setup run creating the set right now (or interrupted doing so);
    /// only it confirms or drops its claim. Taking a claim leaves the
    /// confirmed identity above as it is.
    pub claim_token: Option<Uuid>,
    /// When that run started creating the set.
    pub claimed_at: Option<DBDateTime>,
    /// When the record was first written.
    pub created_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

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
