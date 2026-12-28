// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What protects the stored secrets, and sealing them with data keys
//! ([`temps_config::reencryption`]):
//!
//! - `GET /settings/encryption`: what seals them, and how far that has got;
//! - `GET /settings/encryption/check`: whether every one opens today;
//! - `POST /settings/encryption/data-keys`: back up the database and start using
//!   data keys;
//! - `POST /settings/encryption/unreadable`: give up values that open with no key.

mod refused_saves;

pub use refused_saves::explain_refused_saves;

use axum::{
    extract::{Extension, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use std::sync::Arc;
use temps_auth::{permission_guard, RequireAuth};
use temps_config::data_keys::backup::{Asked, BackupError, GuardedStart, KEPT_AFTER_THE_WORK};
use temps_config::data_keys::start::{OtherConnection, StartError, StartRequest, Started};
use temps_config::data_keys::{DataKeyError, DataKeys, SEALING_DELAY};
use temps_config::reencryption::{OldFormatFound, Progress, ReencryptionError, UnreadableValues};
use temps_config::stored_values_check::StoredValuesCheckError;
use temps_config::unreadable_values::{leftover, DecideError, Decided, Decision};
use temps_core::error_builder::ErrorBuilder;
use temps_core::stored_encryption::columns;
use temps_core::AuditLogger;
use temps_core::{
    problemdetails::Problem, AuditContext, AuditOperation, RequestMetadata, SensitiveAction,
    SensitiveActionAuthorizer, UtcDateTime,
};
use temps_entities::encryption_start_backups as start_backups;
use tracing::error;
use utoipa::{OpenApi, ToSchema};

pub struct EncryptionHandlerState {
    pub db: Arc<sea_orm::DatabaseConnection>,
    pub data_keys: Arc<DataKeys>,
    /// Starts them, with a backup before.
    pub start: Arc<GuardedStart>,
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
    /// The same, while the backup for the start of data keys is made and checked.
    BackingUp,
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
    /// The data keys this server uses are no longer in its database, which was
    /// restored to an earlier time or replaced while it was running. It saves no
    /// secret until it was restarted.
    KeysGone,
    /// A data key this server uses, or its wrapped form, was deleted or changed in
    /// the database. It saves no secret until the rows are restored from a backup,
    /// and must not be restarted before: it still has the keys.
    KeysDamaged,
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
    /// The backup Temps made, or is making, before it started data keys. `null`
    /// when nobody asked, or an administrator had their own.
    pub backup: Option<StartBackupResponse>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum StartBackupState {
    /// It is being made, or read back and compared with the database.
    Running,
    /// It could not be made, or data keys did not start after it. Nothing was
    /// changed, and there is no file.
    Failed,
    /// It holds the database from before data keys.
    Kept,
    /// Every secret was encrypted again and checked, so it was deleted.
    Deleted,
}

/// The backup of the database from before data keys. It holds the secrets as they
/// were stored, encrypted with this server's key, and not that key: both are needed
/// to go back.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, ToSchema)]
pub struct StartBackupResponse {
    pub state: StartBackupState,
    #[schema(value_type = String, format = DateTime)]
    pub started_at: UtcDateTime,
    /// The server the file is on.
    pub host: String,
    pub path: String,
    pub size_bytes: Option<i64>,
    /// Tables, rows and encrypted values that were read back from the file and are
    /// the ones the database had.
    pub tables: Option<i64>,
    pub rows: Option<i64>,
    pub encrypted_values: Option<i64>,
    /// Why data keys did not start.
    pub problem: Option<String>,
    /// When it is deleted; `null` while secrets are still being encrypted again.
    #[schema(value_type = Option<String>, format = DateTime)]
    pub deleted_after: Option<UtcDateTime>,
}

/// What the backup needs, before anybody asks for it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, ToSchema)]
pub struct StartBackupPlanResponse {
    /// Temps makes the backup itself. When it cannot, `problem` says why, and an
    /// administrator confirms their own with `backup_taken`.
    pub automatic: bool,
    pub problem: Option<String>,
    pub directory: Option<String>,
    /// Bytes on the disk of `directory`, at most.
    pub needed_bytes: Option<u64>,
    pub free_bytes: Option<u64>,
    /// `false` when there is too little room: nothing starts then.
    pub fits: bool,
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
    /// Values like these that somebody accepted as lost.
    pub accepted: i64,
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
    /// Which of them can be deleted, because nothing uses them, as in "of sign-ins
    /// that have expired". `null` when none can.
    pub deletable: Option<String>,
}

impl From<UnreadableValues> for UnreadableValuesResponse {
    fn from(values: UnreadableValues) -> Self {
        let rule = columns()
            .into_iter()
            .find(|column| column.table == values.table && column.column == values.column)
            .and_then(leftover);
        Self {
            deletable: rule.map(|rule| rule.what.to_string()),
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
    /// Values like these that somebody accepted as lost.
    pub accepted: i64,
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
    /// What the backup before the start takes.
    pub backup: StartBackupPlanResponse,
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
    /// The administrator has a backup of the database and of the encryption key.
    /// Temps makes one itself, so this is accepted only where it cannot.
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
            accepted: progress.accepted,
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
    has_started: bool,
    is_sealing: bool,
    is_backing_up: bool,
    progress: Option<&Progress>,
) -> StoredSecretsState {
    match (has_started, is_sealing) {
        (false, _) if is_backing_up => StoredSecretsState::BackingUp,
        (false, _) => StoredSecretsState::EncryptionKey,
        (true, false) => StoredSecretsState::Starting,
        (true, true) => match progress {
            Some(progress) if progress.finished_at.is_some() => StoredSecretsState::DataKeys,
            Some(progress) if progress.is_incomplete() => StoredSecretsState::Incomplete,
            Some(_) | None => StoredSecretsState::Reencrypting,
        },
    }
}

async fn status(state: &EncryptionHandlerState) -> Result<EncryptionStatusResponse, Problem> {
    let key_ref = state.data_keys.key_ref();
    let missing = match state.data_keys.missing() {
        None => None,
        Some(DataKeyError::KeysDamaged) => Some(StoredSecretsState::KeysDamaged),
        Some(_) => Some(StoredSecretsState::KeysGone),
    };
    if let Some(missing) = missing {
        // Nothing else matters before that is put right.
        return Ok(EncryptionStatusResponse {
            key_provider: key_ref.provider().to_string(),
            key_ref: key_ref.to_string(),
            state: missing,
            sealing_from: None,
            reencryption: None,
            backup: None,
        });
    }
    // The end of the backup is stored together with the start. Asked in this order,
    // one that just ended cannot look like one that started nothing.
    let mut backup = state.start.latest().await.map_err(records_problem)?;
    let is_backing_up = backup
        .as_ref()
        .is_some_and(|backup| backup.state == start_backups::RUNNING);
    let sealing_from = state
        .data_keys
        .sealing_from()
        .await
        .map_err(data_key_problem)?;
    if is_backing_up && sealing_from.is_some() {
        backup = state.start.latest().await.map_err(records_problem)?;
    }
    let progress = temps_config::reencryption::progress(state.db.as_ref())
        .await
        .map_err(reencryption_problem)?;
    let is_sealing = state
        .data_keys
        .is_sealing()
        .await
        .map_err(data_key_problem)?;
    let finished_at = progress.as_ref().and_then(|progress| progress.finished_at);
    Ok(EncryptionStatusResponse {
        backup: backup.map(|backup| backup_response(backup, finished_at)),
        key_provider: key_ref.provider().to_string(),
        key_ref: key_ref.to_string(),
        state: stored_secrets_state(
            sealing_from.is_some(),
            is_sealing,
            is_backing_up,
            progress.as_ref(),
        ),
        sealing_from,
        reencryption: progress.map(ReencryptionResponse::from),
    })
}

fn backup_response(
    backup: start_backups::Model,
    finished_at: Option<UtcDateTime>,
) -> StartBackupResponse {
    let state = match backup.state.as_str() {
        start_backups::RUNNING => StartBackupState::Running,
        start_backups::KEPT => StartBackupState::Kept,
        start_backups::DELETED => StartBackupState::Deleted,
        _ => StartBackupState::Failed,
    };
    StartBackupResponse {
        deleted_after: finished_at
            .filter(|_| state == StartBackupState::Kept)
            .map(|at| at + KEPT_AFTER_THE_WORK),
        state,
        started_at: backup.created_at,
        host: backup.host,
        path: backup.path,
        size_bytes: backup.size_bytes,
        tables: backup.tables,
        rows: backup.rows,
        encrypted_values: backup.sealed_values,
        problem: backup.problem,
    }
}

async fn backup_plan(state: &EncryptionHandlerState) -> Result<StartBackupPlanResponse, Problem> {
    let own_needed = state
        .start
        .own_backup_needed()
        .await
        .map_err(records_problem)?;
    let (plan, problem) = match state.start.plan().await {
        Ok(plan) => {
            let problem = plan.fits().err().map(|error| error.to_string());
            (Some(plan), problem)
        }
        Err(error) => (None, Some(error.to_string())),
    };
    Ok(StartBackupPlanResponse {
        automatic: own_needed.is_none(),
        fits: problem.is_none(),
        problem: own_needed.or(problem),
        needed_bytes: plan.as_ref().map(|plan| plan.needed),
        free_bytes: plan.as_ref().and_then(|plan| plan.free),
        directory: plan.map(|plan| plan.directory),
    })
}

fn records_problem(error: sea_orm::DbErr) -> Problem {
    error!(%error, "Failed to read the records of the backup before data keys");
    ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
        .type_("https://temps.sh/probs/data-keys-start")
        .title("Backup State Unavailable")
        .detail(SEE_THE_LOG)
        .build()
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
        DataKeyError::KeysGone | DataKeyError::KeysDamaged => {
            (StatusCode::CONFLICT, "Data Keys Gone")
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
        | ReencryptionError::KeysGone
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
        | StoredValuesCheckError::Unregistered { .. } => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Stored Secrets Not Checked",
        ),
        // Whoever runs the program that registered them can do something about it.
        StoredValuesCheckError::Misfit { .. } => {
            (StatusCode::CONFLICT, "Registered Columns Do Not Fit")
        }
    };
    start_problem_with(status, title, &error)
}

/// The Problem for a refused start; every variant explicitly.
fn start_problem(error: StartError) -> Problem {
    let (status, title) = match error {
        StartError::DataKey(error) => return data_key_problem(error),
        StartError::Check(error) => return check_problem(error),
        StartError::BackupNotConfirmed => (StatusCode::BAD_REQUEST, "Backup Not Confirmed"),
        StartError::OwnBackupNotNeeded => (StatusCode::BAD_REQUEST, "Temps Makes the Backup"),
        StartError::BackupRunning => (StatusCode::CONFLICT, "Backup Already Running"),
        StartError::Backup(BackupError::NoSpace { .. }) => (
            StatusCode::INSUFFICIENT_STORAGE,
            "Not Enough Room for the Backup",
        ),
        StartError::Backup(BackupError::NotPossible { .. }) => {
            (StatusCode::CONFLICT, "Own Backup Needed")
        }
        StartError::Backup(BackupError::Failed { .. } | BackupError::Differs { .. }) => {
            (StatusCode::BAD_GATEWAY, "Backup Failed")
        }
        StartError::Records { .. } => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Backup State Unavailable",
        ),
        StartError::Unreadable { .. } => (StatusCode::CONFLICT, "Stored Secrets Do Not Open"),
        StartError::Unregistered { .. } => (StatusCode::CONFLICT, "Unknown Stored Secrets"),
        StartError::OtherConnections { .. } => (StatusCode::CONFLICT, "Other Database Connections"),
        StartError::Connections { .. } => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Database Connections Not Checked",
        ),
        StartError::Audit(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Start Not Recorded"),
    };
    if error.allows_own_backup() {
        return problem_with(
            status,
            title,
            format!(
                "{error}. Back up the database and the `encryption_key` file yourself, and confirm \
                 it with `backup_taken`"
            ),
        );
    }
    start_problem_with(status, title, &error)
}

fn start_problem_with(
    status: StatusCode,
    title: &'static str,
    error: &dyn std::error::Error,
) -> Problem {
    // The room that is missing and why a dump failed are for the administrator.
    let detail = if status == StatusCode::INTERNAL_SERVER_ERROR {
        error!(%error, "Failed to check the stored secrets or to start data keys");
        SEE_THE_LOG.to_string()
    } else {
        error.to_string()
    };
    problem_with(status, title, detail)
}

fn problem_with(status: StatusCode, title: &'static str, detail: String) -> Problem {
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
    /// An administrator's own, where Temps cannot make one.
    backup_confirmed: bool,
    /// The file Temps made and checked.
    backup_path: Option<String>,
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

/// Somebody asked for data keys, and the database is copied to a file for it.
#[derive(Debug, Clone, serde::Serialize)]
struct DataKeysBackupAudit {
    context: AuditContext,
    path: String,
}

impl AuditOperation for DataKeysBackupAudit {
    fn operation_type(&self) -> String {
        "DATA_KEYS_BACKUP_REQUESTED".to_string()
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
    paths(
        get_encryption_status,
        check_stored_secrets,
        start_data_keys,
        give_up_unreadable_secrets
    ),
    components(schemas(
        EncryptionStatusResponse,
        StoredSecretsState,
        ReencryptionResponse,
        UnreadableValuesResponse,
        OldFormatFoundResponse,
        StoredSecretsCheckResponse,
        OtherConnectionResponse,
        StartDataKeysRequest,
        StartBackupState,
        StartBackupResponse,
        StartBackupPlanResponse,
        UnreadableSecretsAction,
        GiveUpUnreadableSecretsRequest,
        GiveUpUnreadableSecretsResponse
    ))
)]
pub struct EncryptionApiDoc;

pub fn configure_encryption_routes() -> Router<EncryptionRouterState> {
    Router::new()
        .route("/settings/encryption", get(get_encryption_status))
        .route("/settings/encryption/check", get(check_stored_secrets))
        .route("/settings/encryption/data-keys", post(start_data_keys))
        .route(
            "/settings/encryption/unreadable",
            post(give_up_unreadable_secrets),
        )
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
        accepted: check.accepted,
        backup: backup_plan(&state).await?,
        unreadable: responses(check.unreadable),
        old_format: responses(check.old_format),
        undecided: responses(check.undecided),
        unregistered: check.unregistered,
        other_connections: responses(connections),
    }))
}

/// Back up the database, and then seal the stored secrets with data keys.
///
/// Refused while a stored secret does not open or is in a column Temps does not
/// know about, while an older release may still use the database, and when there is
/// too little room for the backup.
///
/// Temps makes the backup itself, in the background (`backing_up`): a dump of the
/// database from before, read back and compared with it. Only when it holds
/// everything are data keys started; `backup.problem` says why they were not. Where
/// Temps cannot make one, an administrator confirms their own with `backup_taken`.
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
        (status = 200, description = "The backup is being made, or the data keys are stored, now or before", body = EncryptionStatusResponse),
        (status = 400, description = "A backup of one's own was confirmed, and Temps makes one itself; nothing was stored"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or an API key or token instead of a person"),
        (status = 409, description = "A stored secret does not open or is in an unknown column, an older release may use the database, a backup is being made already, or Temps cannot make one and none was confirmed; nothing was stored"),
        (status = 428, description = "A recent second factor is needed"),
        (status = 500, description = "The data keys could not be stored"),
        (status = 502, description = "The key provider did not protect the data keys, or the database could not be measured for the backup; nothing was stored"),
        (status = 507, description = "There is too little room for the backup; nothing was stored")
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
    let request = StartRequest::from(request.map(|Json(request)| request).unwrap_or_default());
    let context = audit_context(&auth, &metadata);
    let origin = state
        .audit_service
        .resolve_origin(DATA_KEYS_STARTED, context.ip_address.clone())
        .await;
    let audit_service = state.audit_service.clone();
    let publisher = state.audit_service.clone();
    let key_ref = state.data_keys.key_ref().to_string();
    let started_by = context.clone();
    let asked = state
        .start
        .ask(
            request,
            SEALING_DELAY,
            auth.user_id(),
            move |started, transaction| {
                Box::pin(async move {
                    let Started {
                        sealing_from,
                        backup,
                        accepted_unreadable,
                        accepted_unregistered,
                        accepted_connections,
                    } = started;
                    let audit = DataKeysStartedAudit {
                        context: started_by,
                        key_ref,
                        sealing_from,
                        backup_confirmed: backup.is_none(),
                        backup_path: backup.map(|backup| backup.path),
                        accepted_unreadable: named(&accepted_unreadable),
                        accepted_unregistered,
                        accepted_connections: named(&accepted_connections),
                    };
                    audit_service
                        .insert_audit_log(origin, &audit, transaction)
                        .await
                })
            },
            move |recorded| {
                publisher.publish(recorded);
            },
        )
        .await
        .map_err(start_problem)?;
    if let Asked::BackingUp { path, .. } = asked {
        // The start has its own entry, in the transaction that makes it.
        let audit = DataKeysBackupAudit { context, path };
        if let Err(error) = state.audit_service.create_audit_log(&audit).await {
            error!(%error, "Failed to record that a backup before data keys was asked for");
        }
    }
    let status = status(&state).await?;
    Ok(Json(status))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnreadableSecretsAction {
    /// They are lost: leave them as they are, and do not report them any more. A
    /// new value in the same place is looked at again.
    Accept,
    /// Delete the rows nothing uses (`deletable`), and leave the others.
    Delete,
}

#[derive(Debug, Clone, serde::Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GiveUpUnreadableSecretsRequest {
    pub table: String,
    pub column: String,
    pub action: UnreadableSecretsAction,
}

#[derive(Debug, Clone, serde::Serialize, ToSchema)]
pub struct GiveUpUnreadableSecretsResponse {
    /// The values that were accepted or deleted.
    pub values: UnreadableValuesResponse,
    /// Values in the column that still cannot be read and are still reported.
    pub left: i64,
}

#[derive(Debug, Clone, serde::Serialize)]
struct UnreadableSecretsAudit {
    context: AuditContext,
    table: String,
    column: String,
    rows: i64,
    row_ids: Vec<String>,
    #[serde(skip)]
    operation: &'static str,
}

impl AuditOperation for UnreadableSecretsAudit {
    fn operation_type(&self) -> String {
        self.operation.to_string()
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

/// Give up stored secrets that open with no key.
///
/// Accepts the ones in a column as lost, or deletes the rows of them that nothing
/// uses any more. Every value is tried once more first, with the keys this
/// installation is known to have. Only a person signed in to the console can do it,
/// with a recent second factor; an API key cannot.
#[utoipa::path(
    tag = "Settings",
    post,
    path = "/settings/encryption/unreadable",
    request_body = GiveUpUnreadableSecretsRequest,
    responses(
        (status = 200, description = "What was accepted or deleted", body = GiveUpUnreadableSecretsResponse),
        (status = 400, description = "The column holds no encrypted values, or none that can be deleted"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or an API key or token instead of a person"),
        (status = 404, description = "No such value in the column"),
        (status = 409, description = "This server does not have the keys of this installation"),
        (status = 428, description = "A recent second factor is needed"),
        (status = 500, description = "Nothing was changed")
    ),
    security(("bearer_auth" = []))
)]
async fn give_up_unreadable_secrets(
    RequireAuth(auth): RequireAuth,
    State(state): State<EncryptionRouterState>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<GiveUpUnreadableSecretsRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    temps_auth::require_sensitive_action(
        state.sensitive_action_authorizer.as_ref(),
        &auth,
        SensitiveAction::GiveUpUnreadableSecrets,
    )
    .await?;
    let (decision, operation) = match request.action {
        UnreadableSecretsAction::Accept => (Decision::Accept, "UNREADABLE_SECRETS_ACCEPTED"),
        UnreadableSecretsAction::Delete => (Decision::Delete, "UNREADABLE_SECRETS_DELETED"),
    };
    let context = audit_context(&auth, &metadata);
    let origin = state
        .audit_service
        .resolve_origin(operation, context.ip_address.clone())
        .await;
    let audit_service = state.audit_service.clone();
    let (Decided { values, left }, recorded) = state
        .data_keys
        .decide_unreadable(
            &request.table,
            &request.column,
            decision,
            auth.user_id(),
            move |decided, transaction| {
                let audit = UnreadableSecretsAudit {
                    context,
                    table: decided.values.table.clone(),
                    column: decided.values.column.clone(),
                    rows: decided.values.rows,
                    row_ids: decided.values.row_ids.clone(),
                    operation,
                };
                Box::pin(async move {
                    audit_service
                        .insert_audit_log(origin, &audit, transaction)
                        .await
                })
            },
        )
        .await
        .map_err(decide_problem)?;
    state.audit_service.publish(recorded);
    Ok(Json(GiveUpUnreadableSecretsResponse {
        values: values.into(),
        left,
    }))
}

/// The Problem for a refused decision; every variant explicitly.
fn decide_problem(error: DecideError) -> Problem {
    let (status, title) = match error {
        DecideError::DataKey(error) => return data_key_problem(error),
        DecideError::UnknownColumn { .. } => (StatusCode::BAD_REQUEST, "Unknown Column"),
        DecideError::NotDeletable { .. } => (StatusCode::BAD_REQUEST, "Secrets Not Deletable"),
        DecideError::Nothing { .. } => (StatusCode::NOT_FOUND, "No Such Secrets"),
        DecideError::MissingKeys => (StatusCode::CONFLICT, "Keys Missing"),
        DecideError::Database { .. } | DecideError::Audit(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, "Secrets Not Changed")
        }
    };
    start_problem_with(status, title, &error)
}

fn audit_context(auth: &temps_auth::AuthContext, metadata: &RequestMetadata) -> AuditContext {
    AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    }
}

#[cfg(test)]
mod tests;
