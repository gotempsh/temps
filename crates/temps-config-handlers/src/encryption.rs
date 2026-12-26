// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What protects the stored secrets, and sealing them with data keys
//! ([`temps_config::reencryption`]):
//!
//! - `GET /settings/encryption`: what seals them, and how far that has got;
//! - `GET /settings/encryption/check`: whether every one opens today;
//! - `POST /settings/encryption/data-keys`: start using data keys.

use axum::{
    extract::{Extension, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use std::sync::Arc;
use temps_auth::{permission_guard, RequireAuth};
use temps_config::data_keys::start::{OtherConnection, StartError, StartRequest, Started};
use temps_config::data_keys::{DataKeyError, DataKeys, SEALING_DELAY};
use temps_config::reencryption::{OldFormatFound, Progress, ReencryptionError, UnreadableValues};
use temps_config::stored_values_check::StoredValuesCheckError;
use temps_core::error_builder::ErrorBuilder;
use temps_core::{
    problemdetails::Problem, AuditContext, AuditOperation, RequestMetadata, SensitiveAction,
    SensitiveActionAuthorizer, UtcDateTime,
};
use tracing::error;
use utoipa::{OpenApi, ToSchema};

pub struct EncryptionHandlerState {
    pub db: Arc<sea_orm::DatabaseConnection>,
    pub data_keys: Arc<DataKeys>,
    /// Its own type, because the start is recorded in the transaction that makes
    /// it.
    pub audit_service: Arc<temps_audit::AuditService>,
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
    /// What is left, this server cannot do: the unreadable values listed, which
    /// open with no key of it, and the values in the unregistered columns. The
    /// work goes on when they are entered again or registered.
    Incomplete,
    /// Every value in a registered column is sealed with data keys, and no other
    /// column was found to hold one.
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
    /// Columns, as `table.column`, with stored secrets Temps does not know
    /// about, so it does not seal them again.
    pub unregistered: Vec<String>,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub finished_at: Option<UtcDateTime>,
    /// Values encrypted with the server's key that turned up after everything was
    /// encrypted with data keys, the last time that happened.
    pub old_format_found: Option<OldFormatFoundResponse>,
}

/// An older release wrote these values, or somebody put them back from a backup.
/// They are encrypted again.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, ToSchema)]
pub struct OldFormatFoundResponse {
    #[schema(value_type = String, format = DateTime)]
    pub found_at: UtcDateTime,
    pub values: Vec<UnreadableValuesResponse>,
}

impl From<OldFormatFound> for OldFormatFoundResponse {
    fn from(found: OldFormatFound) -> Self {
        Self {
            found_at: found.at,
            values: responses(found.values),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, ToSchema)]
pub struct UnreadableValuesResponse {
    pub table: String,
    pub column: String,
    pub rows: i64,
    /// The primary keys of the first hundred.
    pub row_ids: Vec<String>,
}

impl From<UnreadableValues> for UnreadableValuesResponse {
    fn from(values: UnreadableValues) -> Self {
        Self {
            table: values.table,
            column: values.column,
            rows: values.rows,
            row_ids: values.row_ids,
        }
    }
}

/// Whether every stored secret opens, and what else keeps data keys from being
/// started.
#[derive(Debug, Clone, serde::Serialize, ToSchema)]
pub struct StoredSecretsCheckResponse {
    /// Every stored secret opened.
    pub every_value_opens: bool,
    pub columns: usize,
    /// Rows with a stored secret, all of which were opened.
    pub rows: i64,
    /// Values that open with no key this server has, that were sealed for
    /// another column than they are in, or that an older release sealed twice.
    pub unreadable: Vec<UnreadableValuesResponse>,
    /// Values that open and are still encrypted with the server's key, although
    /// this installation uses data keys. They are encrypted again in the
    /// background.
    pub old_format: Vec<UnreadableValuesResponse>,
    /// Values that do not open, in columns where an early release stored them
    /// unencrypted: they may be such ones.
    pub undecided: Vec<UnreadableValuesResponse>,
    /// Columns, as `table.column`, with stored secrets Temps does not know
    /// about: a program with tables of its own did not register them. Starting
    /// data keys leaves them as they are.
    pub unregistered: Vec<String>,
    /// Connections to the database this release did not open. One of them may
    /// be an older release, which could not read the secrets any more.
    pub other_connections: Vec<OtherConnectionResponse>,
}

#[derive(Debug, Clone, serde::Serialize, ToSchema)]
pub struct OtherConnectionResponse {
    /// PostgreSQL's process, as in `pg_stat_activity`.
    pub pid: i32,
    /// Empty when the client gave none, as older releases of Temps do.
    pub application_name: String,
    pub user_name: Option<String>,
    pub client_address: Option<String>,
}

impl From<OtherConnection> for OtherConnectionResponse {
    fn from(connection: OtherConnection) -> Self {
        Self {
            pid: connection.pid,
            application_name: connection.application_name,
            user_name: connection.user_name,
            client_address: connection.client_address,
        }
    }
}

/// What the administrator confirms. A field left out is not confirmed.
#[derive(Debug, Clone, Default, serde::Deserialize, ToSchema)]
#[serde(default, deny_unknown_fields)]
pub struct StartDataKeysRequest {
    /// There is a backup of the database and of the encryption key. It is the
    /// only way back to an older release.
    pub backup_taken: bool,
    /// Start although some stored values open with no key. They stay as they
    /// are.
    pub accept_unreadable: bool,
    /// Start although columns Temps does not know about hold stored secrets.
    /// They stay as they are.
    pub accept_unregistered: bool,
    /// Start although other connections to the database are open: none of them
    /// is an older release of Temps.
    pub accept_other_connections: bool,
}

impl From<StartDataKeysRequest> for StartRequest {
    fn from(request: StartDataKeysRequest) -> Self {
        Self {
            backup_taken: request.backup_taken,
            accept_unreadable: request.accept_unreadable,
            accept_unregistered: request.accept_unregistered,
            accept_other_connections: request.accept_other_connections,
        }
    }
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
            unreadable: responses(progress.unreadable),
            unregistered: progress.unregistered,
            finished_at: progress.finished_at,
            old_format_found: progress.old_format_found.map(Into::into),
        }
    }
}

fn responses<T: From<U>, U>(values: Vec<U>) -> Vec<T> {
    values.into_iter().map(T::from).collect()
}

fn named(things: &[impl ToString]) -> Vec<String> {
    things.iter().map(ToString::to_string).collect()
}

fn stored_secrets_state(
    sealing_from: Option<UtcDateTime>,
    progress: Option<&Progress>,
    now: UtcDateTime,
) -> StoredSecretsState {
    match sealing_from {
        None => StoredSecretsState::EncryptionKey,
        Some(from) if from > now => StoredSecretsState::Starting,
        Some(_) => match progress {
            Some(progress) if progress.finished_at.is_some() => StoredSecretsState::DataKeys,
            Some(progress) if progress.is_incomplete() => StoredSecretsState::Incomplete,
            Some(_) | None => StoredSecretsState::Reencrypting,
        },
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
    let key_ref = state.data_keys.key_ref();
    Ok(EncryptionStatusResponse {
        key_provider: key_ref.provider().to_string(),
        key_ref: key_ref.to_string(),
        state: stored_secrets_state(sealing_from, progress.as_ref(), chrono::Utc::now()),
        sealing_from,
        reencryption: progress.map(ReencryptionResponse::from),
    })
}

/// What an answer says about a failure of the server's own. What the database
/// said is for the log.
const SEE_THE_LOG: &str = "The server could not do this. Its log has the reason";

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
        DataKeyError::NoActiveKey { .. } => (StatusCode::CONFLICT, "Data Key Missing"),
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
    let detail = if status == StatusCode::INTERNAL_SERVER_ERROR {
        SEE_THE_LOG.to_string()
    } else {
        error.to_string()
    };
    ErrorBuilder::new(status)
        .type_("https://temps.sh/probs/data-keys")
        .title(title)
        .detail(detail)
        .build()
}

fn reencryption_problem(error: ReencryptionError) -> Problem {
    match error {
        ReencryptionError::Column { .. }
        | ReencryptionError::Progress { .. }
        | ReencryptionError::Seal { .. }
        | ReencryptionError::NotStored { .. }
        | ReencryptionError::Check(_) => {
            error!(%error, "Failed to read the re-encryption progress");
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .type_("https://temps.sh/probs/reencryption")
                .title("Re-encryption Progress Unavailable")
                .detail(SEE_THE_LOG)
                .build()
        }
    }
}

fn check_problem(error: StoredValuesCheckError) -> Problem {
    let (status, title) = match &error {
        StoredValuesCheckError::Running => (StatusCode::CONFLICT, "Check Already Running"),
        StoredValuesCheckError::Transaction { .. }
        | StoredValuesCheckError::Column { .. }
        | StoredValuesCheckError::Unregistered { .. }
        | StoredValuesCheckError::Misfit { .. } => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Stored Secrets Not Checked",
        ),
    };
    start_problem_with(status, title, &error)
}

/// The Problem for a refused start; every variant explicitly.
fn start_problem(error: StartError) -> Problem {
    let (status, title) = match error {
        StartError::DataKey(error) => return data_key_problem(error),
        StartError::Check(error) => return check_problem(error),
        StartError::BackupNotConfirmed => (StatusCode::BAD_REQUEST, "Backup Not Confirmed"),
        StartError::Unreadable { .. } => (StatusCode::CONFLICT, "Stored Secrets Do Not Open"),
        StartError::Unregistered { .. } => (StatusCode::CONFLICT, "Unknown Stored Secrets"),
        StartError::OtherConnections { .. } => (StatusCode::CONFLICT, "Other Database Connections"),
        StartError::Connections { .. } => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Database Connections Not Checked",
        ),
        StartError::Audit(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Start Not Recorded"),
    };
    start_problem_with(status, title, &error)
}

fn start_problem_with(
    status: StatusCode,
    title: &'static str,
    error: &dyn std::error::Error,
) -> Problem {
    let detail = if status.is_server_error() {
        error!(%error, "Failed to check the stored secrets or to start data keys");
        SEE_THE_LOG.to_string()
    } else {
        error.to_string()
    };
    ErrorBuilder::new(status)
        .type_("https://temps.sh/probs/data-keys-start")
        .title(title)
        .detail(detail)
        .build()
}

#[derive(Debug, Clone, serde::Serialize)]
struct DataKeysStartedAudit {
    context: AuditContext,
    key_ref: String,
    sealing_from: UtcDateTime,
    backup_confirmed: bool,
    /// What the administrator accepted by name, as `<table>.<column> (row …)`.
    accepted_unreadable: Vec<String>,
    accepted_unregistered: Vec<String>,
    accepted_connections: Vec<String>,
}

const DATA_KEYS_STARTED: &str = "DATA_KEYS_STARTED";

impl AuditOperation for DataKeysStartedAudit {
    fn operation_type(&self) -> String {
        DATA_KEYS_STARTED.to_string()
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
    paths(get_encryption_status, check_stored_secrets, start_data_keys),
    components(schemas(
        EncryptionStatusResponse,
        StoredSecretsState,
        ReencryptionResponse,
        UnreadableValuesResponse,
        OldFormatFoundResponse,
        StoredSecretsCheckResponse,
        OtherConnectionResponse,
        StartDataKeysRequest
    ))
)]
pub struct EncryptionApiDoc;

pub fn configure_encryption_routes() -> Router<EncryptionRouterState> {
    Router::new()
        .route("/settings/encryption", get(get_encryption_status))
        .route("/settings/encryption/check", get(check_stored_secrets))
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

/// Open every stored secret, and change nothing.
///
/// Run it before starting data keys, and after they are done. It reads the whole
/// of every column with secrets, so it can take a while on a large
/// installation; one runs at a time.
#[utoipa::path(
    tag = "Settings",
    get,
    path = "/settings/encryption/check",
    responses(
        (status = 200, description = "Whether every stored secret opens", body = StoredSecretsCheckResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 409, description = "A check is running already"),
        (status = 500, description = "The stored secrets could not be read")
    ),
    security(("bearer_auth" = []))
)]
async fn check_stored_secrets(
    RequireAuth(auth): RequireAuth,
    State(state): State<EncryptionRouterState>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    let check = state
        .data_keys
        .check_stored_values()
        .await
        .map_err(check_problem)?;
    let connections = state
        .data_keys
        .other_connections()
        .await
        .map_err(start_problem)?;
    Ok(Json(StoredSecretsCheckResponse {
        every_value_opens: check.every_value_opens(),
        columns: check.columns,
        rows: check.rows,
        unreadable: responses(check.unreadable),
        old_format: responses(check.old_format),
        undecided: responses(check.undecided),
        unregistered: check.unregistered,
        other_connections: responses(connections),
    }))
}

/// Seal the stored secrets with data keys.
///
/// Refused until a backup is confirmed, while a stored secret does not open or
/// is in a column Temps does not know about, and while an older release may still use the database.
///
/// New values are sealed with data keys ten minutes later, when every running
/// process has them, and the stored ones are then sealed again in the
/// background. Releases from before data keys cannot read them any more.
/// Asking again changes nothing. Only a person signed in to the console can do it,
/// with a recent second factor; an API key cannot.
#[utoipa::path(
    tag = "Settings",
    post,
    path = "/settings/encryption/data-keys",
    request_body = StartDataKeysRequest,
    responses(
        (status = 200, description = "The data keys are stored, now or before", body = EncryptionStatusResponse),
        (status = 400, description = "The backup is not confirmed; nothing was stored"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or an API key or token instead of a person"),
        (status = 409, description = "A stored secret does not open or is in an unknown column, or an older release may use the database; nothing was stored"),
        (status = 500, description = "The data keys could not be stored"),
        (status = 428, description = "A recent second factor is needed"),
        (status = 502, description = "The key provider did not protect the data keys; nothing was stored")
    ),
    security(("bearer_auth" = []))
)]
async fn start_data_keys(
    RequireAuth(auth): RequireAuth,
    State(state): State<EncryptionRouterState>,
    Extension(metadata): Extension<RequestMetadata>,
    request: Option<Json<StartDataKeysRequest>>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    temps_auth::require_sensitive_action(
        state.sensitive_action_authorizer.as_ref(),
        &auth,
        SensitiveAction::UseDataKeys,
    )
    .await?;
    // No body confirms nothing, and the refusal says what is missing.
    let request = StartRequest::from(request.map(|Json(request)| request).unwrap_or_default());
    let context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    };
    let origin = state
        .audit_service
        .resolve_origin(DATA_KEYS_STARTED, context.ip_address.clone())
        .await;
    let audit_service = state.audit_service.clone();
    let key_ref = state.data_keys.key_ref().to_string();
    let recorded = state
        .data_keys
        .start_checked(request, SEALING_DELAY, move |started, transaction| {
            Box::pin(async move {
                let Started {
                    sealing_from,
                    accepted_unreadable,
                    accepted_unregistered,
                    accepted_connections,
                } = started;
                let audit = DataKeysStartedAudit {
                    context,
                    key_ref,
                    sealing_from,
                    backup_confirmed: request.backup_taken,
                    accepted_unreadable: named(&accepted_unreadable),
                    accepted_unregistered,
                    accepted_connections: named(&accepted_connections),
                };
                audit_service
                    .insert_audit_log(origin, &audit, transaction)
                    .await
            })
        })
        .await
        .map_err(start_problem)?;
    if let Some(recorded) = recorded {
        state.audit_service.publish(recorded);
    }
    let status = status(&state).await?;
    Ok(Json(status))
}

#[cfg(test)]
mod tests;
