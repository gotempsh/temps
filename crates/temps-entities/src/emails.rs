// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Emails entity

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "emails")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    pub domain_id: Option<i32>,
    pub project_id: Option<i32>,
    pub from_address: String,
    pub from_name: Option<String>,
    #[sea_orm(column_type = "JsonBinary")]
    pub to_addresses: Json,
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub cc_addresses: Option<Json>,
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub bcc_addresses: Option<Json>,
    pub reply_to: Option<String>,
    pub subject: String,
    pub html_body: Option<String>,
    pub tracked_html_body: Option<String>,
    pub text_body: Option<String>,
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub headers: Option<Json>,
    /// Message id this email answers, as its `In-Reply-To` header carries it.
    pub in_reply_to: Option<String>,
    /// Message ids of the conversation this email continues, oldest first;
    /// its `References` header is built from them.
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub reference_ids: Option<Json>,
    /// Attached files: `[{filename, content_type, content_id, size_bytes,
    /// sha256}]`. Their content is in `email_attachment_contents` while the
    /// email can be resent.
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub attachments: Option<Json>,
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub tags: Option<Json>,
    pub status: String,
    pub provider_message_id: Option<String>,
    pub error_message: Option<String>,
    pub sent_at: Option<DBDateTime>,
    pub created_at: DBDateTime,
    /// Which email provider was used for this delivery attempt.
    /// NULL when the email was captured without attempting delivery.
    pub provider_id: Option<i32>,
    /// Number of provider `send()` calls made before the email reached a
    /// terminal state. 1 = first attempt succeeded or was definitively
    /// rejected. 2 = the retry path ran. NULL when no provider call was made.
    pub attempt_count: Option<i32>,
    /// What each provider asked to send this email answered, oldest first.
    /// `None` for one that no provider was asked to send, or sent before this
    /// was kept.
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub delivery_attempts: Option<Json>,
    pub track_opens: bool,
    pub track_clicks: bool,
    pub open_count: i32,
    pub click_count: i32,
    pub first_opened_at: Option<DBDateTime>,
    pub first_clicked_at: Option<DBDateTime>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::email_domains::Entity",
        from = "Column::DomainId",
        to = "super::email_domains::Column::Id"
    )]
    EmailDomain,
    #[sea_orm(
        belongs_to = "super::projects::Entity",
        from = "Column::ProjectId",
        to = "super::projects::Column::Id"
    )]
    Project,
}

impl Related<super::email_domains::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::EmailDomain.def()
    }
}

impl Related<super::projects::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Project.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
