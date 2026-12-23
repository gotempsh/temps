// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A sensitive change waiting for a second person's approval (ADR-136).
//!
//! A gated handler that is told the action needs approval stores the request
//! it received here and stops. On approval the stored request is sent through
//! the router again unchanged, so what was approved is what runs.
//!
//! Status lifecycle:
//!   `pending` → `executing` → `executed`
//!                           ↘ `failed`
//!                           ↘ `interrupted` (it may or may not have run)
//!             → `rejected`   (an approver said no)
//!             → `cancelled`  (the requester withdrew it)
//!             → `expired`    (nobody decided before `expires_at`)
//!
//! `pending → executing` is the approval: it sets `decided_by` and
//! `decided_at` in one compare-and-set, so two approvers cannot both run it.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "approval_requests")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    /// `SensitiveAction::as_str()` of the gated action, e.g. `create_project`.
    pub action: String,
    /// Current lifecycle status (see the module docs).
    pub status: String,
    /// How the requester authenticated: `user_session`, `api_key`,
    /// `cli_token`, `deployment_token` or `unattended`.
    pub requester_kind: String,
    /// The account that asked, or the account behind the machine credential.
    /// `None` only for a credential with no account (a deployment token).
    pub requested_by: Option<i32>,
    /// The browser session, API key or deployment token the request came
    /// from, or the API key a plugin was called with; it cannot be approved once that is revoked or expired.
    pub requester_credential_id: Option<i32>,
    /// The project the change targets, when it has one.
    pub project_id: Option<i32>,
    /// The environment the change targets, when it has one.
    pub environment_id: Option<i32>,
    /// The account the change is about, when it changes who can use one (a
    /// role, a password reset). Its holder may not approve it.
    pub target_user_id: Option<i32>,
    /// Permission the approver must hold as well, in `domain:verb` form.
    pub required_permission: String,
    /// The role the requester had when they asked, or `role:permission,...`
    /// when it was narrowed. The change does not run once they have less.
    pub requester_grant: String,
    /// One sentence naming the change.
    pub summary: String,
    /// What the change will do, as `[{"label": .., "value": ..}]`. Names and
    /// counts only; never a secret value.
    #[sea_orm(column_type = "JsonBinary")]
    pub details: serde_json::Value,
    /// The details whose values may hold a secret, such as a command, as
    /// `[{"index": .., "value": ..}]` over `details`, encrypted with
    /// `EncryptionService`. Shown only to a person who can decide.
    pub sealed_details_encrypted: Option<String>,
    /// HTTP method of the stored request.
    pub request_method: String,
    /// Path and query of the stored request.
    pub request_uri: String,
    /// SHA-256 of the stored method, path and body: the same request asked
    /// twice while the first is pending is one request, not two.
    pub request_digest: String,
    /// The stored request's body, encrypted with `EncryptionService`.
    pub request_body_encrypted: String,
    /// A fingerprint of the target's state the request was held against,
    /// when its body overwrites more than the approved change; the approved
    /// request is refused if the target no longer matches.
    pub precondition: Option<String>,
    /// Who approved or rejected it.
    pub decided_by: Option<i32>,
    /// The approver's note on a rejection, if they left one.
    pub decision_note: Option<String>,
    /// HTTP status the stored request answered with when it ran.
    pub result_status: Option<i32>,
    /// Why the run failed or its outcome is unknown.
    pub error: Option<String>,
    /// A pending request past this moment can no longer be approved.
    pub expires_at: DBDateTime,
    pub created_at: DBDateTime,
    pub decided_at: Option<DBDateTime>,
    /// When the run ended, successfully or not.
    pub finished_at: Option<DBDateTime>,
    /// Set with the decision's outcome, cleared once its audit event is
    /// written: past this moment the event is written again.
    pub audit_due_at: Option<DBDateTime>,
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
