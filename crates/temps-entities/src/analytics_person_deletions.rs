// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A request to delete one person and everything recorded about them
//! (ADR-126 D3), and how far the background job has got.
//!
//! The row never holds the user id it deletes, only its SHA-256.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "analytics_person_deletions")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub project_id: i32,
    /// `user_id` (every visitor identified as the person) or `visitor` (one
    /// anonymous visitor).
    pub subject_kind: String,
    /// Hex SHA-256 of the deleted user id; set exactly when `subject_kind` is
    /// `user_id`. Used to find visitors identified after the request.
    pub user_id_sha256: Option<String>,
    /// Visitors resolved when the request was made.
    pub visitor_ids: Vec<i32>,
    /// `pending`, `running`, `completed` or `failed`. A failed pass returns
    /// the job to `pending` with a `retry_after`.
    pub status: String,
    pub visitors_deleted: i32,
    pub events_deleted: i64,
    pub replays_deleted: i32,
    pub error_events_deleted: i64,
    /// Request logs (PostgreSQL `proxy_logs` and `request_logs`).
    pub request_logs_deleted: i64,
    /// Request sessions (IP address, user agent, referrer).
    pub sessions_deleted: i64,
    pub performance_metrics_deleted: i64,
    /// Emails addressed only to the person.
    pub emails_deleted: i64,
    /// Emails also addressed to others, with the person's address removed.
    pub emails_redacted: i64,
    /// Revenue records kept for accounting with every customer identifier
    /// and the provider payload removed.
    pub revenue_events_anonymized: i64,
    /// AI usage rows whose `user:<user id>` tag was removed.
    pub ai_usage_untagged: i64,
    /// Error groups opened by the person's events whose title and message
    /// were replaced (ADR-126 D3).
    pub error_groups_redacted: i64,
    /// In-app notifications that repeated those titles, deleted.
    pub notifications_deleted: i64,
    /// Error alarms of those groups, deleted with the old title.
    pub alarms_deleted: i64,
    /// Email traits whose mail was kept: set by the browser, or shared with
    /// another person.
    pub emails_kept: i64,
    /// `customer_ref` traits whose billing records were kept, likewise.
    pub customer_refs_kept: i64,
    pub attempts: i32,
    pub last_error: Option<String>,
    /// A worker owns the job until this time; another may take it after.
    pub lease_until: Option<DBDateTime>,
    /// A failed pass is not retried before this time (exponential backoff).
    pub retry_after: Option<DBDateTime>,
    /// Visitors deleted from PostgreSQL whose ClickHouse copies are not
    /// purged yet; the next pass purges them first.
    pub replica_pending: Vec<i32>,
    /// Request sessions of the deleted visitors whose ClickHouse request
    /// logs are not purged yet: a log linked only through its session is
    /// found by these ids once the sessions are deleted.
    pub replica_sessions_pending: Vec<i32>,
    /// Visitors already purged from ClickHouse, purged once more at
    /// `replica_sweep_after`: the proxy may still write request logs under
    /// their ids while its id cache holds them.
    pub replica_sweep_visitors: Vec<i32>,
    /// Request sessions purged from ClickHouse, swept again likewise.
    pub replica_sweep_sessions: Vec<i32>,
    /// When the final ClickHouse sweep is due; `None` once it ran, or when
    /// there is nothing to sweep.
    pub replica_sweep_after: Option<DBDateTime>,
    pub requested_by: Option<i32>,
    pub created_at: DBDateTime,
    pub started_at: Option<DBDateTime>,
    pub completed_at: Option<DBDateTime>,
    pub updated_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::projects::Entity",
        from = "Column::ProjectId",
        to = "super::projects::Column::Id",
        on_update = "NoAction",
        on_delete = "Cascade"
    )]
    Project,
}

impl Related<super::projects::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Project.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
