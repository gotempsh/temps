// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! An SES receipt notification accepted from SNS and not yet processed.
//! Stored before the webhook answers 200 and deleted once the mail is
//! stored, so a restart never loses a receipt SNS considers delivered.

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "email_inbound_receipts")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    /// Topic the notification arrived on (verified by its SNS signature).
    pub topic_arn: String,
    /// SNS `MessageId`: a redelivery of the same notification is stored once.
    pub sns_message_id: String,
    /// The SNS `Message`: the SES receipt notification JSON. On a receipt
    /// made from a stored object (`s3_key` set), the SES message ID.
    #[sea_orm(column_type = "Text")]
    pub body: String,
    /// Object the recovery sweep found without a notification. The receipt's
    /// `created_at` is then the time SES stored it.
    pub s3_key: Option<String>,
    /// Processing passes started so far, including one cut short by a
    /// restart.
    pub attempts: i32,
    /// Passes that ended with an error; the worker stops retrying at a
    /// limit.
    pub failures: i32,
    pub last_error: Option<String>,
    pub created_at: DBDateTime,
    pub updated_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

#[async_trait]
impl ActiveModelBehavior for ActiveModel {
    async fn before_save<C>(mut self, _db: &C, insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        let now = chrono::Utc::now();
        if insert && self.created_at.is_not_set() {
            self.created_at = Set(now);
        }
        self.updated_at = Set(now);
        Ok(self)
    }
}
