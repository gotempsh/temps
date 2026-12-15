// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A verified email domain that also receives mail through AWS SES.

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "email_inbound_domains")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub provider_id: i32,
    pub domain_id: i32,
    /// Lowercase domain name, copied from `email_domains` so ingest can route
    /// a recipient without a join.
    pub domain: String,
    /// AWS region of the provider when setup ran; the MX target depends on it.
    pub region: String,
    /// `pending` (setup not run or failed), `awaiting_rule` (an active rule
    /// set the user owns needs Temps' rule added by hand), `rule_blocked`
    /// (the rule exists but an earlier rule stops evaluation before it;
    /// `rule_problem` says which) or `active`.
    pub status: String,
    /// Why the last setup step failed, with the step's name.
    pub last_error: Option<String>,
    /// What the user must change in their rule set: the rule that stops
    /// mail before Temps' rule, a rule name already taken, or addresses a
    /// rule stops. Kept until setup reads the rules again, unlike
    /// `last_error`.
    pub rule_problem: Option<String>,
    /// Rule set holding Temps' rule. `None` until setup reaches that step.
    pub rule_set_name: Option<String>,
    pub rule_name: String,
    /// `true` only when Temps created and activated the rule set because no
    /// set was active. Temps never edits a rule set it does not own.
    pub rule_set_owned_by_temps: bool,
    pub bucket: Option<String>,
    /// SNS topic SES notifies for each received message. Only notifications
    /// for this exact topic are accepted by the inbound webhook.
    pub topic_arn: Option<String>,
    pub subscription_confirmed_at: Option<DBDateTime>,
    /// Days to keep received mail (rows here, objects in the bucket through
    /// its lifecycle rule). Default 30.
    pub retention_days: i32,
    /// Set when a retention change failed after asking S3 for another
    /// value: from this time on, the bucket's expiration is written again
    /// from `retention_days`, then this is cleared.
    pub retention_reconcile_at: Option<DBDateTime>,
    pub last_received_at: Option<DBDateTime>,
    pub created_at: DBDateTime,
    pub updated_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::email_providers::Entity",
        from = "Column::ProviderId",
        to = "super::email_providers::Column::Id"
    )]
    EmailProvider,
    #[sea_orm(
        belongs_to = "super::email_domains::Entity",
        from = "Column::DomainId",
        to = "super::email_domains::Column::Id"
    )]
    EmailDomain,
    #[sea_orm(has_many = "super::email_inbound_addresses::Entity")]
    Addresses,
}

impl Related<super::email_providers::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::EmailProvider.def()
    }
}

impl Related<super::email_domains::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::EmailDomain.def()
    }
}

impl Related<super::email_inbound_addresses::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Addresses.def()
    }
}

#[async_trait]
impl ActiveModelBehavior for ActiveModel {
    async fn before_save<C>(mut self, _db: &C, insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        let now = chrono::Utc::now();
        if insert {
            if self.created_at.is_not_set() {
                self.created_at = Set(now);
            }
            if self.updated_at.is_not_set() {
                self.updated_at = Set(now);
            }
        } else {
            self.updated_at = Set(now);
        }
        Ok(self)
    }
}
