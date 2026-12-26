// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET /settings/encryption` and `POST /settings/encryption/data-keys`: what
//! protects the stored secrets, and sealing them with data keys
//! ([`temps_config::reencryption`]).

use axum::{
    extract::{Extension, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use std::sync::Arc;
use temps_auth::{permission_guard, RequireAuth};
use temps_config::data_keys::{DataKeyError, DataKeys, SEALING_DELAY};
use temps_config::reencryption::{Progress, ReencryptionError};
use temps_core::error_builder::ErrorBuilder;
use temps_core::{
    problemdetails::Problem, AuditContext, AuditLogger, AuditOperation, RequestMetadata,
    SensitiveAction, SensitiveActionAuthorizer, UtcDateTime,
};
use tracing::error;
use utoipa::{OpenApi, ToSchema};

pub struct EncryptionHandlerState {
    pub db: Arc<sea_orm::DatabaseConnection>,
    pub data_keys: Arc<DataKeys>,
    pub audit_service: Arc<dyn AuditLogger>,
    pub sensitive_action_authorizer: Arc<dyn SensitiveActionAuthorizer>,
}

pub type EncryptionRouterState = Arc<EncryptionHandlerState>;

/// How far this installation is with sealing its stored secrets with data keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum StoredSecretsState {
    /// The encryption key of the server seals every value.
    EncryptionKey,
    /// The data keys are stored, and are used once every process has them.
    Starting,
    /// New values are sealed with data keys, and older ones are being sealed
    /// again.
    Reencrypting,
    /// Every value is sealed with data keys, except the unreadable ones listed.
    DataKeys,
}

#[derive(Debug, Clone, serde::Serialize, ToSchema)]
pub struct EncryptionStatusResponse {
    /// What protects the data keys: `local` is this server's encryption key.
    pub key_provider: String,
    /// The provider's key, as `<provider>:<key>`.
    pub key_ref: String,
    pub state: StoredSecretsState,
    /// From when on new values are sealed with data keys.
    #[schema(value_type = Option<String>, format = DateTime)]
    pub sealing_from: Option<UtcDateTime>,
    pub reencryption: Option<ReencryptionResponse>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, ToSchema)]
pub struct ReencryptionResponse {
    /// Which look over all values this is. One that finds nothing ends it.
    pub pass: i32,
    pub columns: usize,
    pub columns_done: usize,
    /// Rows this pass has to look at, in the columns it has reached.
    pub rows: i64,
    pub rows_done: i64,
    /// Rows this pass sealed again.
    pub reencrypted: i64,
    /// Values that open with no key this server has. They stay as they are.
    pub unreadable: Vec<UnreadableValuesResponse>,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub finished_at: Option<UtcDateTime>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, ToSchema)]
pub struct UnreadableValuesResponse {
    pub table: String,
    pub column: String,
    pub rows: i64,
}

impl From<Progress> for ReencryptionResponse {
    fn from(progress: Progress) -> Self {
        Self {
            pass: progress.pass,
            columns: progress.columns,
            columns_done: progress.columns_done,
            rows: progress.total,
            rows_done: progress.looked_at,
            reencrypted: progress.resealed,
            unreadable: progress
                .unreadable
                .into_iter()
                .map(|values| UnreadableValuesResponse {
                    table: values.table,
                    column: values.column,
                    rows: values.rows,
                })
                .collect(),
            finished_at: progress.finished_at,
        }
    }
}

fn stored_secrets_state(
    sealing_from: Option<UtcDateTime>,
    finished: bool,
    now: UtcDateTime,
) -> StoredSecretsState {
    match sealing_from {
        None => StoredSecretsState::EncryptionKey,
        Some(from) if from > now => StoredSecretsState::Starting,
        Some(_) if finished => StoredSecretsState::DataKeys,
        Some(_) => StoredSecretsState::Reencrypting,
    }
}

async fn status(state: &EncryptionHandlerState) -> Result<EncryptionStatusResponse, Problem> {
    let sealing_from = state
        .data_keys
        .sealing_from()
        .await
        .map_err(data_key_problem)?;
    let progress = temps_config::reencryption::progress(state.db.as_ref())
        .await
        .map_err(reencryption_problem)?;
    let finished = progress
        .as_ref()
        .is_some_and(|progress| progress.finished_at.is_some());
    let key_ref = state.data_keys.key_ref();
    Ok(EncryptionStatusResponse {
        key_provider: key_ref.provider().to_string(),
        key_ref: key_ref.to_string(),
        state: stored_secrets_state(sealing_from, finished, chrono::Utc::now()),
        sealing_from,
        reencryption: progress.map(ReencryptionResponse::from),
    })
}

/// The Problem for a data key error; every variant explicitly.
fn data_key_problem(error: DataKeyError) -> Problem {
    let (status, title) = match &error {
        DataKeyError::Wrap { .. } | DataKeyError::Unwrap { .. } => (
            StatusCode::BAD_GATEWAY,
            "Key Provider Did Not Protect the Keys",
        ),
        DataKeyError::DifferentKey { .. } => (
            StatusCode::BAD_GATEWAY,
            "Key Provider Answered With Another Key",
        ),
        DataKeyError::NotProtected { .. }
        | DataKeyError::NotMoved { .. }
        | DataKeyError::OtherInstallationKey { .. } => {
            (StatusCode::CONFLICT, "Data Key Not Protected")
        }
        DataKeyError::InstallationKeyNotRecorded { .. } => {
            (StatusCode::CONFLICT, "Encryption Key Not Recorded")
        }
        DataKeyError::Database { .. }
        | DataKeyError::Create { .. }
        | DataKeyError::NoInstallationId => {
            (StatusCode::INTERNAL_SERVER_ERROR, "Data Keys Unavailable")
        }
    };
    error!(%error, "Failed to read or change the data keys");
    ErrorBuilder::new(status)
        .type_("https://temps.sh/probs/data-keys")
        .title(title)
        .detail(error.to_string())
        .build()
}

fn reencryption_problem(error: ReencryptionError) -> Problem {
    match error {
        ReencryptionError::Column { .. }
        | ReencryptionError::Progress { .. }
        | ReencryptionError::Seal { .. }
        | ReencryptionError::NotStored { .. } => {
            error!(%error, "Failed to read the re-encryption progress");
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .type_("https://temps.sh/probs/reencryption")
                .title("Re-encryption Progress Unavailable")
                .detail(error.to_string())
                .build()
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
struct DataKeysStartedAudit {
    context: AuditContext,
    key_ref: String,
    sealing_from: Option<UtcDateTime>,
}

impl AuditOperation for DataKeysStartedAudit {
    fn operation_type(&self) -> String {
        "DATA_KEYS_STARTED".to_string()
    }
    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }
    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }
    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }
    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

#[derive(OpenApi)]
#[openapi(
    paths(get_encryption_status, start_data_keys),
    components(schemas(
        EncryptionStatusResponse,
        StoredSecretsState,
        ReencryptionResponse,
        UnreadableValuesResponse
    ))
)]
pub struct EncryptionApiDoc;

pub fn configure_encryption_routes() -> Router<EncryptionRouterState> {
    Router::new()
        .route("/settings/encryption", get(get_encryption_status))
        .route("/settings/encryption/data-keys", post(start_data_keys))
}

/// What protects the stored secrets, and how far sealing them with data keys
/// has got.
#[utoipa::path(
    tag = "Settings",
    get,
    path = "/settings/encryption",
    responses(
        (status = 200, description = "What protects the stored secrets", body = EncryptionStatusResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "The state could not be read")
    ),
    security(("bearer_auth" = []))
)]
async fn get_encryption_status(
    RequireAuth(auth): RequireAuth,
    State(state): State<EncryptionRouterState>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);
    Ok(Json(status(&state).await?))
}

/// Seal the stored secrets with data keys.
///
/// New values are sealed with data keys ten minutes later, when every running
/// process has them, and the stored ones are then sealed again in the
/// background. Releases from before data keys cannot read them any more.
/// Asking again changes nothing.
#[utoipa::path(
    tag = "Settings",
    post,
    path = "/settings/encryption/data-keys",
    responses(
        (status = 200, description = "The data keys are stored, now or before", body = EncryptionStatusResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or a recent second factor is needed"),
        (status = 500, description = "The data keys could not be stored"),
        (status = 502, description = "The key provider did not protect the data keys; nothing was stored")
    ),
    security(("bearer_auth" = []))
)]
async fn start_data_keys(
    RequireAuth(auth): RequireAuth,
    State(state): State<EncryptionRouterState>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    temps_auth::require_sensitive_action(
        state.sensitive_action_authorizer.as_ref(),
        &auth,
        SensitiveAction::UseDataKeys,
    )
    .await?;
    let started = state
        .data_keys
        .start_sealing(SEALING_DELAY)
        .await
        .map_err(data_key_problem)?;
    let status = status(&state).await?;
    if started {
        let audit = DataKeysStartedAudit {
            context: AuditContext {
                user_id: auth.user_id(),
                ip_address: Some(metadata.ip_address.clone()),
                user_agent: metadata.user_agent.clone(),
            },
            key_ref: status.key_ref.clone(),
            sealing_from: status.sealing_from,
        };
        if let Err(error) = state.audit_service.create_audit_log(&audit).await {
            error!(%error, "Failed to record the start of the data keys in the audit log");
        }
    }
    Ok(Json(status))
}

#[cfg(test)]
mod tests;
