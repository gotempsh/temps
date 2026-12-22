// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One request a sandbox made through the credential proxy (ADR-132 §4).
//! A TimescaleDB hypertable on `at` with 30-day retention. It has no foreign
//! keys: the history outlives the sandbox, session and vault it names.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "vault_access_events")]
pub struct Model {
    /// When the data plane recorded the event.
    #[sea_orm(primary_key, auto_increment = false)]
    pub at: DBDateTime,
    /// The data plane's event ID; unique with `at`, so retries are idempotent.
    #[sea_orm(primary_key, auto_increment = false)]
    pub event_id: String,
    /// Dotted data plane action, e.g. `proxy.inject`, or
    /// `access_log.dropped` for a gap the writer could not record.
    pub action: String,
    /// `success`, `denied` or `failure`.
    pub outcome: String,
    /// `consumer_sandbox_<sandbox_id>`; `None` when the event names no sandbox.
    pub consumer_id: Option<String>,
    pub project_id: Option<i32>,
    pub sandbox_id: Option<i32>,
    /// The Temps access session the grant belongs to.
    pub session_id: Option<String>,
    pub grant_id: Option<String>,
    pub service_id: Option<String>,
    pub vault_id: Option<String>,
    pub method: Option<String>,
    /// `host:port` of the upstream.
    pub host: Option<String>,
    /// Request path, never its query string.
    pub path: Option<String>,
    /// The upstream's HTTP status, on `proxy.response`.
    pub status: Option<i16>,
    pub duration_ms: Option<i64>,
    /// Allowlisted, secret-free details (reason, request and credential IDs,
    /// rate-limit figures).
    pub detail: Json,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
