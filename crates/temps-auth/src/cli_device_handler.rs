// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! CLI device-authorization flow (OAuth 2.0 RFC 8628-style).
//!
//! This is the only interactive login path the CLI exposes — credentials are
//! always entered in the web UI. The legacy password endpoint was removed:
//! workspace/sandbox terminals have nothing reasonable to prompt into, and
//! SSO users have no password to type anyway. Headless callers
//! authenticate with a pre-minted API key from the dashboard.
//!
//! Flow:
//!
//!   1. CLI POSTs `/auth/cli/device/start` (anon) with an optional
//!      `client_name` (hostname). Server creates a `cli_login_sessions` row
//!      and returns `{ device_code, user_code, verification_uri,
//!      verification_uri_complete, expires_in, interval }`.
//!   2. CLI prints/opens `verification_uri_complete` and starts polling
//!      `/auth/cli/device/poll` (anon) with `{ device_code }`.
//!   3. The browser-side `/cli-login/:user_code` page calls
//!      `GET /auth/cli/device/lookup?user_code=...` (session-authenticated)
//!      to render device metadata, then `POST /auth/cli/device/approve`
//!      or `/auth/cli/device/deny`.
//!   4. On approve, the server mints a fresh API key, stores the plaintext
//!      on the session row, and flips status to `approved`. The next CLI
//!      poll returns the key and the plaintext is cleared from the row.
//!
//! Status transitions (all guarded by `expires_at`):
//!   pending -> approved (terminal, key delivered once)
//!   pending -> denied   (terminal)
//!   any     -> expired  (passive, observed when expires_at < now)

use std::net::SocketAddr;
use std::sync::Arc;

use axum::{
    body::Body,
    extract::{ConnectInfo, Extension, Query, State},
    http::{Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use chrono::{Duration, Utc};
use rand::RngExt;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter,
    QuerySelect, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use temps_core::problemdetails::{new as problem_new, Problem};
use temps_core::{AuditContext, RequestMetadata};
use thiserror::Error;
use tracing::{debug, error, warn};
use utoipa::{IntoParams, ToSchema};

use crate::apikey_service::{ApiKeyServiceError, CreateApiKeyRequest};
use crate::audit::{ApiKeyCreatedAudit, LoginAudit};
use crate::permission_guard;
use crate::permissions::Role;
use crate::rate_limit::{AuthRateLimitConfig, AuthRateLimiter};
use crate::state::AuthState;
use crate::{resolve_client_ip, RequireAuth};

/// How long a device-code session is valid before it auto-expires.
const DEVICE_SESSION_TTL_SECS: i64 = 15 * 60;
/// Polling interval the server suggests to the CLI.
const POLL_INTERVAL_SECS: i64 = 2;
/// Minimum spacing between polls. Anything tighter triggers `slow_down`.
const MIN_POLL_SPACING_MS: i64 = 750;
/// Concurrent device logins one IP may poll for (several terminals, or
/// several machines behind one NAT) before `/auth/cli/device/poll` answers
/// `slow_down` without looking the session up.
const POLL_SESSIONS_PER_IP: u32 = 4;
/// Lifetime for the API key minted by an approved device-code session.
const CLI_KEY_TTL_DAYS: i64 = 90;
/// Audit `login_method` value for device-code approvals. Security
/// notifications know it, so as not to take an approval for a sign-in.
const CLI_DEVICE_LOGIN_METHOD: &str = temps_core::security_events::DEVICE_APPROVAL_METHOD;

/// Status strings persisted on the `cli_login_sessions.status` column.
mod status {
    pub const PENDING: &str = "pending";
    pub const APPROVED: &str = "approved";
    pub const DENIED: &str = "denied";
}

// ─── Request / response DTOs ────────────────────────────────────────────────

#[derive(Debug, Deserialize, Serialize, ToSchema)]
pub struct CliDeviceStartRequest {
    /// Friendly hostname / client identifier shown in the browser approval
    /// screen. Sanitized before display.
    #[schema(example = "dviejo-mac.local")]
    pub client_name: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct CliDeviceStartResponse {
    /// Opaque secret the CLI polls with. Never display to a human.
    pub device_code: String,
    /// Short human-readable code the user types into the browser.
    #[schema(example = "ABCD-1234")]
    pub user_code: String,
    /// Base verification URL — the CLI may display this when the
    /// pre-filled URL is too long to be useful.
    #[schema(example = "https://temps.example.com/cli-login")]
    pub verification_uri: String,
    /// `verification_uri` with `user_code` pre-filled. Open this directly.
    #[schema(example = "https://temps.example.com/cli-login/ABCD-1234")]
    pub verification_uri_complete: String,
    /// Seconds until the device_code expires.
    pub expires_in: i64,
    /// Suggested polling interval, in seconds.
    pub interval: i64,
}

#[derive(Debug, Deserialize, Serialize, ToSchema)]
pub struct CliDevicePollRequest {
    pub device_code: String,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CliDevicePollResponse {
    /// Still waiting on the user to approve in the browser.
    AuthorizationPending,
    /// CLI is polling faster than the server-suggested interval.
    SlowDown,
    /// User denied the request in the browser.
    AccessDenied,
    /// The session has expired without approval.
    ExpiredToken,
    /// The session was approved; this is the only response that carries
    /// the API key. The key is returned exactly once and then cleared
    /// from the session row.
    Approved {
        user_id: i32,
        email: String,
        role: String,
        api_key: String,
        key_prefix: String,
        #[schema(value_type = Option<String>, format = "date-time")]
        expires_at: Option<temps_core::UtcDateTime>,
    },
}

#[derive(Debug, Deserialize, Serialize, IntoParams)]
pub struct CliDeviceLookupQuery {
    /// `user_code` as displayed in the CLI / pasted into the URL.
    pub user_code: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct CliDeviceLookupResponse {
    pub user_code: String,
    /// `pending` | `approved` | `denied` | `expired`.
    pub status: String,
    pub client_name: Option<String>,
    pub requested_ip: Option<String>,
    #[schema(value_type = String, format = "date-time")]
    pub expires_at: temps_core::UtcDateTime,
}

#[derive(Debug, Deserialize, Serialize, ToSchema)]
pub struct CliDeviceApproveRequest {
    pub user_code: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct CliDeviceApproveResponse {
    pub user_code: String,
    pub status: String,
}

// ─── Errors ─────────────────────────────────────────────────────────────────

#[derive(Debug, Error)]
pub enum CliDeviceFlowError {
    #[error("Device session for user_code {user_code} not found")]
    NotFound { user_code: String },
    #[error("Device session for device_code prefix {device_code_prefix} not found")]
    NotFoundByDeviceCode { device_code_prefix: String },
    #[error("Device session {user_code} has already been resolved ({status}); cannot {action}")]
    AlreadyResolved {
        user_code: String,
        status: String,
        action: String,
    },
    #[error("Device session {user_code} has expired")]
    Expired { user_code: String },
    #[error("User {user_id} has no role assigned; cannot mint a CLI API key")]
    NoRoleAssigned { user_id: i32 },
    #[error("Failed to mint CLI API key for user {user_id}: {reason}")]
    ApiKeyMintFailed { user_id: i32, reason: String },
    #[error("Failed to load user {user_id}: {reason}")]
    UserLoadFailed { user_id: i32, reason: String },
    #[error("Failed to encrypt CLI session API key for user {user_id}: {reason}")]
    EncryptionFailed { user_id: i32, reason: String },
    #[error("Failed to decrypt CLI session API key for session {session_id}: {reason}")]
    DecryptionFailed { session_id: i32, reason: String },
    #[error("Database error: {0}")]
    Database(#[from] sea_orm::DbErr),
}

impl From<CliDeviceFlowError> for Problem {
    fn from(err: CliDeviceFlowError) -> Self {
        match &err {
            CliDeviceFlowError::NotFound { .. }
            | CliDeviceFlowError::NotFoundByDeviceCode { .. } => problem_new(StatusCode::NOT_FOUND)
                .with_title("Device Session Not Found")
                .with_detail(err.to_string())
                .with_value("error_code", "CLI_DEVICE_SESSION_NOT_FOUND"),
            CliDeviceFlowError::AlreadyResolved { .. } => problem_new(StatusCode::CONFLICT)
                .with_title("Device Session Already Resolved")
                .with_detail(err.to_string()),
            CliDeviceFlowError::Expired { .. } => problem_new(StatusCode::GONE)
                .with_title("Device Session Expired")
                .with_detail(err.to_string())
                .with_value("error_code", "CLI_DEVICE_SESSION_EXPIRED"),
            CliDeviceFlowError::NoRoleAssigned { .. } => problem_new(StatusCode::FORBIDDEN)
                .with_title("No Role Assigned")
                .with_detail(err.to_string()),
            CliDeviceFlowError::ApiKeyMintFailed { .. }
            | CliDeviceFlowError::UserLoadFailed { .. }
            | CliDeviceFlowError::EncryptionFailed { .. }
            | CliDeviceFlowError::DecryptionFailed { .. }
            | CliDeviceFlowError::Database(_) => problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Internal Server Error")
                .with_detail(err.to_string()),
        }
    }
}

// ─── Handlers ───────────────────────────────────────────────────────────────

#[utoipa::path(
    post,
    path = "/auth/cli/device/start",
    request_body = CliDeviceStartRequest,
    responses(
        (status = 200, description = "Device session created", body = CliDeviceStartResponse),
        (status = 500, description = "Internal server error")
    ),
    tag = "Authentication"
)]
pub async fn cli_device_start(
    State(state): State<Arc<AuthState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<CliDeviceStartRequest>,
) -> Result<Json<CliDeviceStartResponse>, Problem> {
    let now = Utc::now();
    let expires_at = now + Duration::seconds(DEVICE_SESSION_TTL_SECS);

    // Retry on the (astronomically unlikely) collision of `device_code` or
    // `user_code` against the unique indexes. Three attempts is plenty —
    // each draw has ~1/10^30 collision odds for `device_code`.
    let mut last_err: Option<sea_orm::DbErr> = None;
    for _ in 0..3 {
        let device_code = generate_device_code();
        let user_code = generate_user_code();

        let active = temps_entities::cli_login_sessions::ActiveModel {
            device_code: Set(device_code.clone()),
            user_code: Set(user_code.clone()),
            status: Set(status::PENDING.to_string()),
            client_name: Set(sanitize_client_name(request.client_name.as_deref())),
            requested_ip: Set(Some(metadata.ip_address.to_string())),
            expires_at: Set(expires_at),
            ..Default::default()
        };

        match active.insert(state.db.as_ref()).await {
            Ok(_) => {
                let base_uri = "/cli-login";
                let verification_uri_complete = format!("{}/{}", base_uri, user_code);
                debug!(
                    "cli device flow: created session user_code={} (client={:?}, ip={})",
                    user_code, request.client_name, metadata.ip_address
                );
                return Ok(Json(CliDeviceStartResponse {
                    device_code,
                    user_code,
                    verification_uri: base_uri.to_string(),
                    verification_uri_complete,
                    expires_in: DEVICE_SESSION_TTL_SECS,
                    interval: POLL_INTERVAL_SECS,
                }));
            }
            Err(sea_orm::DbErr::Exec(_)) | Err(sea_orm::DbErr::Query(_)) => {
                // Probably a unique-index collision — retry with fresh codes.
                continue;
            }
            Err(e) => {
                last_err = Some(e);
                break;
            }
        }
    }

    let err = last_err.unwrap_or_else(|| {
        sea_orm::DbErr::Custom(
            "cli device flow: exhausted device_code/user_code generation retries".into(),
        )
    });
    Err(CliDeviceFlowError::Database(err).into())
}

/// Per-IP limiter for `/auth/cli/device/poll`.
///
/// Polling must not share the brute-force limiter used by login, MFA and
/// password reset: that one allows 10 requests a minute, while a single
/// login polls every [`POLL_INTERVAL_SECS`] (30 a minute), so `temps login`
/// was rejected with a 429 about 20 seconds in, and the polls also spent the
/// budget the browser needs to log in and approve. Polling needs no
/// brute-force protection (the device code is 256 random bits); this limiter
/// only bounds the database lookups one IP can cause.
#[derive(Debug, Clone)]
pub struct DevicePollRateLimiter(AuthRateLimiter);

impl DevicePollRateLimiter {
    pub fn new() -> Self {
        let polls_per_minute_per_session = (60 / POLL_INTERVAL_SECS) as u32;
        Self(AuthRateLimiter::new(AuthRateLimitConfig {
            max_requests: polls_per_minute_per_session * POLL_SESSIONS_PER_IP,
            window: std::time::Duration::from_secs(60),
            ..Default::default()
        }))
    }
}

impl Default for DevicePollRateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

/// Answers an over-budget poll with the RFC 8628 `slow_down` status instead
/// of a 429, so a client keeps waiting with a longer interval rather than
/// aborting the login.
pub async fn device_poll_rate_limit_middleware(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let Some(limiter) = request.extensions().get::<DevicePollRateLimiter>().cloned() else {
        return next.run(request).await;
    };

    let ip = resolve_client_ip(request.headers(), Some(peer));
    match limiter.0.check(&ip).await {
        Ok(()) => next.run(request).await,
        Err(()) => {
            debug!(
                "cli device poll: per-IP budget exceeded for {}, answering slow_down",
                ip
            );
            Json(CliDevicePollResponse::SlowDown).into_response()
        }
    }
}

#[utoipa::path(
    post,
    path = "/auth/cli/device/poll",
    request_body = CliDevicePollRequest,
    responses(
        (status = 200, description = "Poll result; check `status` field", body = CliDevicePollResponse),
        (status = 404, description = "Unknown device_code"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Authentication"
)]
pub async fn cli_device_poll(
    State(state): State<Arc<AuthState>>,
    Json(request): Json<CliDevicePollRequest>,
) -> Result<Json<CliDevicePollResponse>, Problem> {
    let now = Utc::now();

    let session = temps_entities::cli_login_sessions::Entity::find()
        .filter(
            temps_entities::cli_login_sessions::Column::DeviceCode.eq(request.device_code.clone()),
        )
        .one(state.db.as_ref())
        .await
        .map_err(CliDeviceFlowError::Database)?
        .ok_or_else(|| CliDeviceFlowError::NotFoundByDeviceCode {
            device_code_prefix: request.device_code.chars().take(6).collect::<String>(),
        })?;

    // Hard expiry takes precedence over status.
    if session.expires_at < now {
        return Ok(Json(CliDevicePollResponse::ExpiredToken));
    }

    // Slow-down: if the previous poll was less than MIN_POLL_SPACING_MS ago
    // we tell the CLI to back off. Doesn't mutate state — the spec is fine
    // with the same poll being repeated.
    if let Some(last) = session.last_polled_at {
        let delta_ms = (now - last).num_milliseconds();
        if (0..MIN_POLL_SPACING_MS).contains(&delta_ms) {
            return Ok(Json(CliDevicePollResponse::SlowDown));
        }
    }

    // Stamp the poll time so the next request can compute spacing.
    let session_id = session.id;
    let update = temps_entities::cli_login_sessions::ActiveModel {
        id: Set(session_id),
        last_polled_at: Set(Some(now)),
        ..Default::default()
    };
    if let Err(e) = update.update(state.db.as_ref()).await {
        warn!(
            "cli device poll: failed to stamp last_polled_at for session {}: {}",
            session_id, e
        );
    }

    match session.status.as_str() {
        status::PENDING => Ok(Json(CliDevicePollResponse::AuthorizationPending)),
        status::DENIED => Ok(Json(CliDevicePollResponse::AccessDenied)),
        status::APPROVED => deliver_approved(&state.db, &state.encryption_service, session).await,
        other => {
            error!(
                "cli device poll: session {} has unexpected status {}",
                session_id, other
            );
            Ok(Json(CliDevicePollResponse::ExpiredToken))
        }
    }
}

#[utoipa::path(
    get,
    path = "/auth/cli/device/lookup",
    params(CliDeviceLookupQuery),
    responses(
        (status = 200, description = "Device session metadata", body = CliDeviceLookupResponse),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Unknown user_code"),
        (status = 410, description = "Device session expired"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Authentication",
    security(("session_token" = []))
)]
pub async fn cli_device_lookup(
    RequireAuth(_auth): RequireAuth,
    State(state): State<Arc<AuthState>>,
    Query(query): Query<CliDeviceLookupQuery>,
) -> Result<Json<CliDeviceLookupResponse>, Problem> {
    let session = load_by_user_code(&state.db, &query.user_code).await?;
    Ok(Json(CliDeviceLookupResponse {
        user_code: session.user_code,
        status: effective_status(&session.status, session.expires_at),
        client_name: session.client_name,
        requested_ip: session.requested_ip,
        expires_at: session.expires_at,
    }))
}

#[utoipa::path(
    post,
    path = "/auth/cli/device/approve",
    request_body = CliDeviceApproveRequest,
    responses(
        (status = 200, description = "Session approved; CLI can now claim the API key", body = CliDeviceApproveResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Browser session required"),
        (status = 404, description = "Unknown user_code"),
        (status = 409, description = "Already resolved"),
        (status = 410, description = "Session expired"),
        (status = 428, description = "Recent MFA verification required"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Authentication",
    security(("session_token" = []))
)]
pub async fn cli_device_approve(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AuthState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<CliDeviceApproveRequest>,
) -> Result<Json<CliDeviceApproveResponse>, Problem> {
    // Approving a device login mints a fresh API key carrying the approver's
    // primary role. This must be an interactive, in-person consent action —
    // never delegable to a machine credential — independent of whatever
    // step-up policy is installed. Machine credentials (API keys, CLI
    // tokens, deployment tokens) deliberately bypass step-up (see
    // DefaultSensitiveActionAuthorizer), so this endpoint cannot rely on
    // `require_cli_device_approval` below for that guarantee.
    require_browser_session(&auth)?;
    permission_guard!(auth, ApiKeysCreate);

    require_cli_device_approval(state.sensitive_action_authorizer.as_ref(), &auth).await?;

    let user = auth.require_user().map_err(|msg| {
        problem_new(StatusCode::FORBIDDEN)
            .with_title("User Required")
            .with_detail(msg)
    })?;

    let session = load_by_user_code(&state.db, &request.user_code).await?;
    let now = Utc::now();

    if session.expires_at < now {
        return Err(CliDeviceFlowError::Expired {
            user_code: session.user_code,
        }
        .into());
    }
    if session.status != status::PENDING {
        return Err(CliDeviceFlowError::AlreadyResolved {
            user_code: session.user_code,
            status: session.status,
            action: "approve".to_string(),
        }
        .into());
    }

    // Determine the user's primary role to scope the new key, same logic
    // as cli_auth_handler::mint_key_and_respond.
    let user_with_roles = state
        .user_service
        .get_user_with_roles(user.id)
        .await
        .map_err(|e| CliDeviceFlowError::UserLoadFailed {
            user_id: user.id,
            reason: e.to_string(),
        })?;

    let role_name = pick_primary_role(&user_with_roles)
        .ok_or(CliDeviceFlowError::NoRoleAssigned { user_id: user.id })?;

    // Same ceiling create_api_key/rotate_api_key enforce: the minted key must
    // never grant more than the approver's own effective permissions, even
    // though the approver is authenticating this device as themselves.
    crate::apikey_handler::enforce_permission_ceiling_for_role(&auth, &role_name, None)?;

    let device_label = session
        .client_name
        .as_deref()
        .map(sanitize_device_label)
        .unwrap_or_else(|| "cli".to_string());
    let key_name = format!(
        "{}{}-{}",
        crate::ai_harness::CLI_DEVICE_KEY_PREFIX,
        device_label,
        now.timestamp()
    );
    let expires_at = Some(now + Duration::days(CLI_KEY_TTL_DAYS));

    let created = state
        .api_key_service
        .create_api_key(
            user.id,
            CreateApiKeyRequest {
                allowed_cidrs: None,
                project_id: None,
                environment_id: None,
                name: key_name,
                role_type: role_name.clone(),
                permissions: None,
                expires_at,
            },
        )
        .await
        .map_err(
            |e: ApiKeyServiceError| CliDeviceFlowError::ApiKeyMintFailed {
                user_id: user.id,
                reason: e.to_string(),
            },
        )?;

    // The approval minted an API key carrying the approver's role, so it is
    // recorded as a key creation too: under the login row alone an
    // administrator key would appear in the trail as a sign-in. It is
    // recorded as soon as the key exists, before the steps below that can
    // still fail and leave the key behind.
    let key_audit = ApiKeyCreatedAudit {
        context: AuditContext {
            user_id: user.id,
            ip_address: Some(metadata.ip_address.to_string()),
            user_agent: metadata.user_agent.as_str().to_string(),
        },
        owner_user_id: user.id,
        api_key_id: created.id,
        api_key_name: created.name.clone(),
        project_id: created.project_id,
        environment_id: created.environment_id,
        role_type: role_name.clone(),
        permissions: None,
        allowed_cidrs: created.allowed_cidrs.clone(),
    };
    if let Err(e) = state.audit_service.create_audit_log(&key_audit).await {
        error!(
            api_key_id = created.id,
            "Failed to create CLI device API key audit log: {}", e
        );
    }

    // Encrypt the minted API key before persisting it. The column name
    // (`api_key_plaintext`) is historical — the value is now AES-256-GCM
    // ciphertext via EncryptionService. A DB read alone (leaked backup,
    // future SQLi, nosy DBA) no longer yields a usable token.
    let encrypted_api_key = state
        .encryption_service
        .encrypt_string(&created.api_key)
        .map_err(|e| CliDeviceFlowError::EncryptionFailed {
            user_id: user.id,
            reason: e.to_string(),
        })?;

    // Flip the row to approved and stash the (encrypted) key for the next poll.
    let session_id = session.id;
    let update = temps_entities::cli_login_sessions::ActiveModel {
        id: Set(session_id),
        status: Set(status::APPROVED.to_string()),
        user_id: Set(Some(user.id)),
        api_key_id: Set(Some(created.id)),
        api_key_plaintext: Set(Some(encrypted_api_key)),
        approved_at: Set(Some(now)),
        ..Default::default()
    };
    update
        .update(state.db.as_ref())
        .await
        .map_err(CliDeviceFlowError::Database)?;

    // Audit the approval as a login event — same shape as cli_login does.
    let audit = LoginAudit {
        context: AuditContext {
            user_id: user.id,
            ip_address: Some(metadata.ip_address.to_string()),
            user_agent: metadata.user_agent.as_str().to_string(),
        },
        success: true,
        login_method: CLI_DEVICE_LOGIN_METHOD.to_string(),
        pending_step: None,
        administrator: state.is_administrator_for_audit(user.id).await,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create CLI device approve audit log: {}", e);
    }

    Ok(Json(CliDeviceApproveResponse {
        user_code: session.user_code,
        status: status::APPROVED.to_string(),
    }))
}

/// Device-login approval is an interactive consent action. Machine
/// credentials (API keys, CLI tokens, deployment tokens) deliberately bypass
/// the step-up check below by policy, so this endpoint's own authorization
/// cannot rest on that check alone — it must independently refuse anything
/// that is not a live browser session, the same way it did before machine
/// credentials were allowed to bypass step-up.
fn require_browser_session(auth: &crate::AuthContext) -> Result<(), Problem> {
    if !auth.is_session() {
        return Err(problem_new(StatusCode::FORBIDDEN)
            .with_title("Browser Session Required")
            .with_detail(
                "Approving a device login requires an interactive browser session; \
                 API keys, CLI tokens, and deployment tokens cannot approve device logins.",
            ));
    }
    Ok(())
}

async fn require_cli_device_approval(
    authorizer: &dyn temps_core::SensitiveActionAuthorizer,
    auth: &crate::AuthContext,
) -> Result<(), Problem> {
    crate::require_sensitive_action(authorizer, auth, temps_core::SensitiveAction::CreateApiKey)
        .await
}

#[utoipa::path(
    post,
    path = "/auth/cli/device/deny",
    request_body = CliDeviceApproveRequest,
    responses(
        (status = 200, description = "Session denied", body = CliDeviceApproveResponse),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Unknown user_code"),
        (status = 409, description = "Already resolved"),
        (status = 410, description = "Session expired"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Authentication",
    security(("session_token" = []))
)]
pub async fn cli_device_deny(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AuthState>>,
    Json(request): Json<CliDeviceApproveRequest>,
) -> Result<Json<CliDeviceApproveResponse>, Problem> {
    let _ = auth.require_user().map_err(|msg| {
        problem_new(StatusCode::FORBIDDEN)
            .with_title("User Required")
            .with_detail(msg)
    })?;

    let session = load_by_user_code(&state.db, &request.user_code).await?;
    let now = Utc::now();

    if session.expires_at < now {
        return Err(CliDeviceFlowError::Expired {
            user_code: session.user_code,
        }
        .into());
    }
    if session.status != status::PENDING {
        return Err(CliDeviceFlowError::AlreadyResolved {
            user_code: session.user_code,
            status: session.status,
            action: "deny".to_string(),
        }
        .into());
    }

    let session_id = session.id;
    let update = temps_entities::cli_login_sessions::ActiveModel {
        id: Set(session_id),
        status: Set(status::DENIED.to_string()),
        denied_at: Set(Some(now)),
        ..Default::default()
    };
    update
        .update(state.db.as_ref())
        .await
        .map_err(CliDeviceFlowError::Database)?;

    Ok(Json(CliDeviceApproveResponse {
        user_code: session.user_code,
        status: status::DENIED.to_string(),
    }))
}

// ─── Internal helpers ───────────────────────────────────────────────────────

/// Load a session by `user_code`. Returns NotFound if missing.
async fn load_by_user_code(
    db: &Arc<DatabaseConnection>,
    user_code: &str,
) -> Result<temps_entities::cli_login_sessions::Model, CliDeviceFlowError> {
    temps_entities::cli_login_sessions::Entity::find()
        .filter(temps_entities::cli_login_sessions::Column::UserCode.eq(user_code))
        .one(db.as_ref())
        .await?
        .ok_or_else(|| CliDeviceFlowError::NotFound {
            user_code: user_code.to_string(),
        })
}

/// Deliver the minted key to the CLI exactly once. Reads the ciphertext from
/// the session row, clears it, decrypts it via EncryptionService, and returns
/// the plaintext. If the ciphertext was already consumed by a prior poll we
/// treat the session as expired — the CLI already has its key, and
/// re-delivery would let another caller steal it.
async fn deliver_approved(
    db: &Arc<DatabaseConnection>,
    encryption_service: &Arc<temps_core::EncryptionService>,
    session: temps_entities::cli_login_sessions::Model,
) -> Result<Json<CliDevicePollResponse>, Problem> {
    let session_id = session.id;
    let transaction = db.begin().await.map_err(CliDeviceFlowError::Database)?;
    let locked_session = temps_entities::cli_login_sessions::Entity::find_by_id(session_id)
        .lock_exclusive()
        .one(&transaction)
        .await
        .map_err(CliDeviceFlowError::Database)?
        .ok_or_else(|| CliDeviceFlowError::NotFound {
            user_code: session.user_code.clone(),
        })?;

    let Some(encrypted_api_key) = locked_session.api_key_plaintext.clone() else {
        warn!(
            "cli device poll: session {} approved but ciphertext already consumed",
            session_id
        );
        return Ok(Json(CliDevicePollResponse::ExpiredToken));
    };

    let api_key = encryption_service
        .decrypt_string(&encrypted_api_key)
        .map_err(|e| CliDeviceFlowError::DecryptionFailed {
            session_id,
            reason: e.to_string(),
        })?;

    let user_id = locked_session
        .user_id
        .ok_or_else(|| CliDeviceFlowError::UserLoadFailed {
            user_id: 0,
            reason: format!(
                "approved session {} has no user_id; data corruption",
                session_id
            ),
        })?;

    // Clear the credential while holding the row lock. The lock and update
    // commit together, so only one concurrent poll can observe ciphertext.
    let clear = temps_entities::cli_login_sessions::ActiveModel {
        id: Set(session_id),
        api_key_plaintext: Set(None),
        ..Default::default()
    };
    clear
        .update(&transaction)
        .await
        .map_err(CliDeviceFlowError::Database)?;

    // Look up email + role for the response. We don't fail the delivery if
    // the role lookup fails — but we do need the user to exist.
    let user = temps_entities::users::Entity::find_by_id(user_id)
        .one(&transaction)
        .await
        .map_err(CliDeviceFlowError::Database)?
        .ok_or_else(|| CliDeviceFlowError::UserLoadFailed {
            user_id,
            reason: "user record missing".into(),
        })?;

    let api_key_row = match locked_session.api_key_id {
        Some(id) => temps_entities::api_keys::Entity::find_by_id(id)
            .one(&transaction)
            .await
            .map_err(CliDeviceFlowError::Database)?,
        None => None,
    };

    let (role, key_prefix, expires_at) = match api_key_row {
        Some(k) => (k.role_type, k.key_prefix, k.expires_at),
        None => (
            "user".to_string(),
            api_key.chars().take(8).collect::<String>(),
            None,
        ),
    };

    transaction
        .commit()
        .await
        .map_err(CliDeviceFlowError::Database)?;

    Ok(Json(CliDevicePollResponse::Approved {
        user_id,
        email: user.email,
        role,
        api_key,
        key_prefix,
        expires_at,
    }))
}

/// Effective status string for the lookup response — folds the hard expiry
/// into a synthetic `expired` value so the browser approval page can show
/// "this code has expired" without computing the deadline itself.
fn effective_status(stored: &str, expires_at: temps_core::UtcDateTime) -> String {
    if stored == status::PENDING && expires_at < Utc::now() {
        return "expired".to_string();
    }
    stored.to_string()
}

/// Generate a 32-byte hex-encoded device_code. ~10^77 entropy.
fn generate_device_code() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill(&mut bytes);
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

/// Generate a short, human-readable user_code of the form `XXXX-XXXX`,
/// drawn from an unambiguous alphabet (no 0/O, 1/I/L). Entropy ~32 bits,
/// which is fine given expiry and rate-limit protection.
fn generate_user_code() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
    let mut rng = rand::rng();
    let pick = |rng: &mut rand::rngs::ThreadRng| -> char {
        let idx = rng.random_range(0..ALPHABET.len());
        ALPHABET[idx] as char
    };
    let mut out = String::with_capacity(9);
    for i in 0..8 {
        if i == 4 {
            out.push('-');
        }
        out.push(pick(&mut rng));
    }
    out
}

/// Pick the user's primary role for API-key minting. Prefers admin > user >
/// reader, falling back to whatever role the user has if none match.
fn pick_primary_role(user_with_roles: &crate::user_service::UserWithRoles) -> Option<String> {
    if user_with_roles.roles.is_empty() {
        return None;
    }
    let priorities = [
        Role::Admin.to_string(),
        Role::User.to_string(),
        Role::Reader.to_string(),
    ];
    for preferred in &priorities {
        if user_with_roles
            .roles
            .iter()
            .any(|r| r.name.eq_ignore_ascii_case(preferred))
        {
            return Some(preferred.clone());
        }
    }
    user_with_roles.roles.first().map(|r| r.name.clone())
}

/// Clean up a CLI-supplied `client_name` before storing it. We bound length
/// and strip control characters so the value renders safely in the browser
/// approval screen. Empty input becomes `None`.
fn sanitize_client_name(raw: Option<&str>) -> Option<String> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    let cleaned: String = raw.chars().filter(|c| !c.is_control()).take(128).collect();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// Sanitize a device label before splicing it into an API-key name. Keeps
/// `[A-Za-z0-9._-]`, replaces every other byte with `_`, clamps to 64 chars,
/// and falls back to `cli` when the result would be empty.
fn sanitize_device_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(64));
    for c in raw.chars().take(64) {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches(|c: char| c == '_' || c == '.' || c == '-');
    if trimmed.is_empty() {
        "cli".to_string()
    } else {
        trimmed.to_string()
    }
}

// ─── Tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod abandoned_poll_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_entities::users;

    fn test_user() -> users::Model {
        let now = Utc::now();
        users::Model {
            id: 7,
            name: "CLI Approver".to_string(),
            email: "approver@example.com".to_string(),
            password_hash: None,
            email_verified: true,
            email_verification_token: None,
            email_verification_expires: None,
            password_reset_token: None,
            password_reset_expires: None,
            must_change_password: false,
            deleted_at: None,
            mfa_secret: None,
            mfa_enabled: false,
            mfa_recovery_codes: None,
            oidc_subject: None,
            oidc_provider_id: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn browser_session_required_rejects_machine_credentials() {
        // require_browser_session is the endpoint's own authorization check,
        // independent of step-up policy — it must reject every non-session
        // principal even though require_cli_device_approval (the step-up
        // layer) now allows machine credentials through by policy.
        let api_key_auth = crate::AuthContext::new_api_key(
            test_user(),
            Some(Role::Admin),
            None,
            "automation".to_string(),
            9,
        );
        require_browser_session(&api_key_auth)
            .expect_err("API keys must not approve device logins");

        let cli_token_auth = crate::AuthContext::new_cli_token(test_user(), Role::Admin);
        require_browser_session(&cli_token_auth)
            .expect_err("CLI tokens must not approve device logins");

        let deployment_token_auth = crate::AuthContext::new_deployment_token(
            1,
            None,
            None,
            2,
            "deploy-token".to_string(),
            vec![],
        );
        require_browser_session(&deployment_token_auth)
            .expect_err("deployment tokens must not approve device logins");
    }

    #[test]
    fn browser_session_required_allows_session() {
        let session_auth = crate::AuthContext::new_persisted_session(test_user(), Role::Admin, 11);
        require_browser_session(&session_auth).expect("browser sessions may approve");
    }

    #[tokio::test]
    async fn api_key_bypasses_step_up_for_device_session_approval() {
        // Machine credentials (API keys, CLI tokens, deployment tokens) skip
        // step-up entirely rather than being denied — see the doc comment on
        // DefaultSensitiveActionAuthorizer for the full rationale. This test
        // verifies that an API key is allowed through (not blocked with
        // FORBIDDEN) so that automation workflows are not silently broken when
        // new gated endpoints are added.
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let authorizer = crate::DefaultSensitiveActionAuthorizer::new(db);
        let auth = crate::AuthContext::new_api_key(
            test_user(),
            Some(Role::Admin),
            None,
            "automation".to_string(),
            9,
        );

        require_cli_device_approval(&authorizer, &auth)
            .await
            .expect("machine credentials must bypass step-up, not be denied");
    }

    #[test]
    fn user_code_is_dashed_eight_plus_dash() {
        for _ in 0..200 {
            let c = generate_user_code();
            assert_eq!(c.len(), 9, "got {:?}", c);
            assert_eq!(&c[4..5], "-");
            // No ambiguous characters.
            for ch in c.chars() {
                if ch == '-' {
                    continue;
                }
                assert!(
                    !matches!(ch, '0' | 'O' | '1' | 'I' | 'L'),
                    "ambiguous char {ch} in {c}"
                );
            }
        }
    }

    #[test]
    fn device_code_is_64_hex_chars() {
        let c = generate_device_code();
        assert_eq!(c.len(), 64);
        assert!(c.chars().all(|ch| ch.is_ascii_hexdigit()));
    }

    #[test]
    fn effective_status_folds_in_expiry() {
        let past = Utc::now() - Duration::seconds(1);
        let future = Utc::now() + Duration::hours(1);
        assert_eq!(effective_status(status::PENDING, past), "expired");
        assert_eq!(effective_status(status::PENDING, future), status::PENDING);
        // Already-resolved statuses pass through regardless of expiry.
        assert_eq!(effective_status(status::APPROVED, past), status::APPROVED);
        assert_eq!(effective_status(status::DENIED, past), status::DENIED);
    }

    #[test]
    fn sanitize_client_name_trims_control_chars_and_bounds_length() {
        assert_eq!(
            sanitize_client_name(Some("dviejo-mac.local")).as_deref(),
            Some("dviejo-mac.local")
        );
        assert_eq!(sanitize_client_name(Some("")), None);
        assert_eq!(sanitize_client_name(None), None);
        // Control characters are stripped.
        assert_eq!(
            sanitize_client_name(Some("host\u{0007}name\u{0000}")).as_deref(),
            Some("hostname")
        );
        // Length is clamped.
        let long = "x".repeat(500);
        let cleaned = sanitize_client_name(Some(&long)).unwrap();
        assert!(cleaned.len() <= 128);
    }

    #[test]
    fn cli_device_flow_error_status_codes() {
        let p: Problem = CliDeviceFlowError::NotFound {
            user_code: "ABCD-1234".into(),
        }
        .into();
        assert_eq!(p.status_code, StatusCode::NOT_FOUND);
        assert_eq!(
            p.body.get("error_code"),
            Some(&serde_json::json!("CLI_DEVICE_SESSION_NOT_FOUND"))
        );

        let p: Problem = CliDeviceFlowError::AlreadyResolved {
            user_code: "ABCD-1234".into(),
            status: "approved".into(),
            action: "approve".into(),
        }
        .into();
        assert_eq!(p.status_code, StatusCode::CONFLICT);

        let p: Problem = CliDeviceFlowError::Expired {
            user_code: "ABCD-1234".into(),
        }
        .into();
        assert_eq!(p.status_code, StatusCode::GONE);
        assert_eq!(
            p.body.get("error_code"),
            Some(&serde_json::json!("CLI_DEVICE_SESSION_EXPIRED"))
        );

        let p: Problem = CliDeviceFlowError::NoRoleAssigned { user_id: 7 }.into();
        assert_eq!(p.status_code, StatusCode::FORBIDDEN);

        // Encryption/decryption failures from the 0.1.0 hardening pass —
        // both must be 500. Returning anything more specific would leak
        // crypto state to the CLI/browser.
        let p: Problem = CliDeviceFlowError::EncryptionFailed {
            user_id: 7,
            reason: "ciphertext too large".into(),
        }
        .into();
        assert_eq!(p.status_code, StatusCode::INTERNAL_SERVER_ERROR);

        let p: Problem = CliDeviceFlowError::DecryptionFailed {
            session_id: 42,
            reason: "tag mismatch".into(),
        }
        .into();
        assert_eq!(p.status_code, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn approved_credential_is_claimed_under_an_exclusive_row_lock() {
        let now = Utc::now();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "test-master-key-for-cli-device-delivery",
        ));
        let plaintext = "tk_abcdefghijklmnopqrstuvwxyz0123456789abcd";
        let ciphertext = encryption_service
            .encrypt_string(plaintext)
            .expect("encrypt test credential");
        let session = temps_entities::cli_login_sessions::Model {
            id: 42,
            device_code: "device-code".to_string(),
            user_code: "ABCD-1234".to_string(),
            status: status::APPROVED.to_string(),
            user_id: Some(7),
            api_key_id: Some(9),
            api_key_plaintext: Some(ciphertext),
            client_name: Some("test-client".to_string()),
            requested_ip: Some("127.0.0.1".to_string()),
            expires_at: now + Duration::minutes(5),
            last_polled_at: None,
            approved_at: Some(now),
            denied_at: None,
            created_at: now,
            updated_at: now,
        };
        let api_key = temps_entities::api_keys::Model {
            allowed_cidrs: None,
            project_id: None,
            environment_id: None,
            bundle_id: None,
            id: 9,
            name: "CLI login".to_string(),
            key_hash: "hash".to_string(),
            key_prefix: "tk_abcde".to_string(),
            user_id: 7,
            created_by_user_id: None,
            role_type: "admin".to_string(),
            permissions: None,
            is_active: true,
            expires_at: Some(now + Duration::days(90)),
            last_used_at: None,
            created_at: now,
            updated_at: now,
            service_id: None,
        };
        let mut consumed_session = session.clone();
        consumed_session.api_key_plaintext = None;
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![session.clone()]])
                .append_query_results([vec![consumed_session]])
                .append_query_results([vec![test_user()]])
                .append_query_results([vec![api_key]])
                .into_connection(),
        );

        let Json(response) = deliver_approved(&db, &encryption_service, session)
            .await
            .expect("deliver approved credential");
        assert!(matches!(
            response,
            CliDevicePollResponse::Approved { api_key, .. } if api_key == plaintext
        ));

        let db = Arc::try_unwrap(db).expect("release mock database");
        let log = db.into_transaction_log();
        assert_eq!(log.len(), 1, "credential claim must use one transaction");
        let statements = log[0].statements();
        assert!(
            statements
                .iter()
                .any(|statement| statement.sql.contains("FOR UPDATE")),
            "credential claim must lock the device session row"
        );
        assert!(statements.iter().any(|statement| {
            statement.sql.starts_with("UPDATE \"cli_login_sessions\"")
                && statement.sql.contains("api_key_plaintext")
        }));
    }

    /// Regression test for the 0.1.0 hardening pass.
    ///
    /// Before the fix, the CLI device flow stored the freshly-minted API
    /// key as plaintext in `cli_login_sessions.api_key_plaintext`. A
    /// snapshot of the DB (leaked backup, future SQLi, nosy DBA) would
    /// yield directly-usable API tokens.
    ///
    /// The fix is: encrypt with `EncryptionService` before persisting,
    /// decrypt only when delivering to the polling CLI. This test pins
    /// the round-trip invariant AND asserts that the ciphertext does NOT
    /// contain the plaintext token — so a future refactor can't
    /// accidentally regress to plaintext storage.
    #[test]
    fn api_key_encryption_round_trips_and_hides_plaintext() {
        let svc = temps_core::EncryptionService::new_from_password(
            "test-master-key-for-cli-device-blocker-tests",
        );
        // Realistic-shaped API key (40-char `tk_` prefix is the production
        // format — see apikey_service.rs).
        let plaintext = "tk_abcdefghijklmnopqrstuvwxyz0123456789abcd";

        let ciphertext = svc.encrypt_string(plaintext).expect("encrypt");
        assert_ne!(
            ciphertext, plaintext,
            "ciphertext must differ from plaintext"
        );
        assert!(
            !ciphertext.contains(plaintext),
            "ciphertext must not contain the plaintext substring; got {ciphertext:?}"
        );
        // Crude entropy check: AES-256-GCM + base64 produces a
        // non-trivially longer output. If somebody silently swaps
        // EncryptionService for a no-op shim, the length collapses.
        assert!(
            ciphertext.len() >= plaintext.len() + 16,
            "ciphertext suspiciously short: {} vs {}",
            ciphertext.len(),
            plaintext.len()
        );

        let decrypted = svc.decrypt_string(&ciphertext).expect("decrypt");
        assert_eq!(decrypted, plaintext, "round-trip must be lossless");
    }

    /// Pins the AES-GCM authentication property: a tampered ciphertext
    /// must NOT decrypt to anything. Important because the CLI flow
    /// trusts whatever it reads back from the DB — if a DBA flipped a
    /// byte, we must fail closed rather than hand the CLI a corrupted
    /// "token".
    #[test]
    fn api_key_ciphertext_is_aead_authenticated() {
        let svc = temps_core::EncryptionService::new_from_password(
            "test-master-key-for-cli-device-blocker-tests",
        );
        let plaintext = "tk_abcdefghijklmnopqrstuvwxyz0123456789abcd";
        let mut ciphertext = svc.encrypt_string(plaintext).expect("encrypt");
        // Flip a character somewhere past the IV/nonce prefix.
        let mid = ciphertext.len() / 2;
        let orig = ciphertext.chars().nth(mid).unwrap();
        let replacement = if orig == 'A' { 'B' } else { 'A' };
        ciphertext.replace_range(mid..mid + 1, &replacement.to_string());

        let result = svc.decrypt_string(&ciphertext);
        assert!(
            result.is_err(),
            "tampered ciphertext must NOT decrypt, got Ok({:?})",
            result.ok()
        );
    }

    /// End-to-end over the production auth middleware and routes: an admin's
    /// `temps login` (device flow) key and a hand-minted admin key must both
    /// stop working as admin once the owner is demoted, while a key that
    /// never exceeded the owner keeps working and CLI logout still revokes.
    mod owner_demotion_http {
        use super::*;
        use crate::http_test_support::{auth_state, insert_user, router, send, session_cookie};
        use temps_entities::types::RoleType;
        use temps_test_utils::TestDatabase;

        #[tokio::test]
        async fn admin_and_cli_device_keys_lose_admin_access_after_demotion() {
            let test_db = match TestDatabase::with_migrations().await {
                Ok(db) => db,
                Err(error)
                    if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
                {
                    println!("Docker not available, skipping test: {error}");
                    return;
                }
                Err(error) => panic!("test database setup failed: {error}"),
            };
            let db = test_db.db.clone();
            let state = auth_state(db.clone());
            let app = router(state.clone(), db.clone());

            state.user_service.initialize_roles().await.unwrap();
            let actor =
                insert_user(&db, &format!("actor-{}@example.com", uuid::Uuid::new_v4())).await;
            let owner =
                insert_user(&db, &format!("owner-{}@example.com", uuid::Uuid::new_v4())).await;
            for (user_id, role) in [
                (actor.id, RoleType::Admin),
                (owner.id, RoleType::Admin),
                (owner.id, RoleType::User),
            ] {
                state
                    .user_service
                    .assign_role_by_type(user_id, role)
                    .await
                    .unwrap();
            }
            let actor_cookie = session_cookie(&state, actor.id).await;
            let owner_cookie = session_cookie(&state, owner.id).await;

            // `temps login`: start, approve in the browser session, poll.
            let (status, started) = send(
                &app,
                "POST",
                "/auth/cli/device/start",
                None,
                Some(serde_json::json!({ "client_name": "test-host" })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "device start: {started}");
            let (status, approved) = send(
                &app,
                "POST",
                "/auth/cli/device/approve",
                Some(("cookie", &owner_cookie)),
                Some(serde_json::json!({ "user_code": started["user_code"] })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "device approve: {approved}");
            let (status, polled) = send(
                &app,
                "POST",
                "/auth/cli/device/poll",
                None,
                Some(serde_json::json!({ "device_code": started["device_code"] })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "device poll: {polled}");
            assert_eq!(polled["status"], "approved");
            assert_eq!(polled["role"], "admin");
            let cli_key = format!("Bearer {}", polled["api_key"].as_str().unwrap());

            let mint = |name: &str, role: &str| CreateApiKeyRequest {
                allowed_cidrs: None,
                project_id: None,
                environment_id: None,
                name: name.to_string(),
                role_type: role.to_string(),
                permissions: None,
                expires_at: None,
            };
            let admin_key = format!(
                "Bearer {}",
                state
                    .api_key_service
                    .create_api_key(owner.id, mint("admin-key", "admin"))
                    .await
                    .unwrap()
                    .api_key
            );
            let user_key = format!(
                "Bearer {}",
                state
                    .api_key_service
                    .create_api_key(owner.id, mint("user-key", "user"))
                    .await
                    .unwrap()
                    .api_key
            );

            // Admin-only listing works for both admin-role keys before demotion.
            for key in [&cli_key, &admin_key] {
                let (status, body) =
                    send(&app, "GET", "/users", Some(("authorization", key)), None).await;
                assert_eq!(status, StatusCode::OK, "before demotion: {body}");
            }

            let (status, body) = send(
                &app,
                "DELETE",
                &format!("/users/{}/roles/admin", owner.id),
                Some(("cookie", &actor_cookie)),
                None,
            )
            .await;
            assert!(status.is_success(), "demotion failed: {status} {body}");

            for key in [&cli_key, &admin_key] {
                let (status, body) =
                    send(&app, "GET", "/users", Some(("authorization", key)), None).await;
                assert_eq!(
                    status,
                    StatusCode::FORBIDDEN,
                    "a demoted owner's admin key must lose admin access: {body}"
                );
            }

            // The key that never exceeded the owner is unaffected, and every
            // key still authenticates as the owner.
            for key in [&user_key, &cli_key, &admin_key] {
                let (status, body) =
                    send(&app, "GET", "/user/me", Some(("authorization", key)), None).await;
                assert_eq!(
                    status,
                    StatusCode::OK,
                    "key must still authenticate: {body}"
                );
            }

            // `temps logout` still revokes the (now capped) CLI key.
            let (status, body) = send(
                &app,
                "POST",
                "/auth/cli/logout",
                Some(("authorization", &cli_key)),
                None,
            )
            .await;
            assert!(status.is_success(), "cli logout: {status} {body}");
            let (status, _) = send(
                &app,
                "GET",
                "/user/me",
                Some(("authorization", &cli_key)),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }

        /// Approving a device login mints an API key with the approver's
        /// role. It is audited as a key creation, not only as a login, so an
        /// administrator key reaches the audit trail (and the security
        /// notifications) as what it is, without the key itself.
        #[tokio::test]
        async fn approving_a_device_login_audits_the_minted_key_without_its_secret() {
            let mut test_db = match TestDatabase::with_migrations().await {
                Ok(db) => db,
                Err(error)
                    if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
                {
                    println!("Docker not available, skipping test: {error}");
                    return;
                }
                Err(error) => panic!("test database setup failed: {error}"),
            };
            let db = test_db.db.clone();
            let audit = Arc::new(crate::http_test_support::RecordingAudit::default());
            let state = crate::http_test_support::auth_state_with_audit(db.clone(), audit.clone());
            let app = router(state.clone(), db.clone());
            state.user_service.initialize_roles().await.unwrap();
            let admin =
                insert_user(&db, &format!("admin-{}@example.com", uuid::Uuid::new_v4())).await;
            state
                .user_service
                .assign_role_by_type(admin.id, RoleType::Admin)
                .await
                .unwrap();
            let cookie = session_cookie(&state, admin.id).await;

            let (status, started) = send(
                &app,
                "POST",
                "/auth/cli/device/start",
                None,
                Some(serde_json::json!({ "client_name": "test-host" })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "device start: {started}");
            let (status, approved) = send(
                &app,
                "POST",
                "/auth/cli/device/approve",
                Some(("cookie", &cookie)),
                Some(serde_json::json!({ "user_code": started["user_code"] })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "device approve: {approved}");
            let (status, polled) = send(
                &app,
                "POST",
                "/auth/cli/device/poll",
                None,
                Some(serde_json::json!({ "device_code": started["device_code"] })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "device poll: {polled}");
            let minted = polled["api_key"].as_str().unwrap().to_string();

            let events = audit.payloads();
            let (_, key_audit) = events
                .iter()
                .find(|(operation, _)| operation == "API_KEY_CREATED")
                .unwrap_or_else(|| panic!("no API_KEY_CREATED in {events:?}"));
            assert_eq!(key_audit["owner_user_id"], admin.id);
            assert_eq!(key_audit["context"]["user_id"], admin.id);
            assert_eq!(key_audit["role_type"], "admin");
            assert!(key_audit["api_key_id"].as_i64().is_some());
            assert!(
                !key_audit.to_string().contains(&minted),
                "the audit row must not carry the minted key: {key_audit}"
            );
            // The approval is recorded under the login operation, but the
            // approver was signed in already: of the two records only the key
            // is a security event.
            let security_event = |wanted: &str| {
                let (operation, payload) = events
                    .iter()
                    .find(|(operation, _)| operation == wanted)
                    .unwrap_or_else(|| panic!("no {wanted} in {events:?}"));
                temps_core::security_events::classify_security_event(
                    operation,
                    Some(admin.id),
                    &payload.to_string(),
                )
                .unwrap()
                .map(|matched| matched.rule.key)
            };
            assert_eq!(security_event("LOGIN_SUCCESS"), None);
            assert_eq!(
                security_event("API_KEY_CREATED"),
                Some("administrator_api_key_created")
            );
            test_db.cleanup().await;
        }

        /// The key exists from the moment it is minted, so its record is
        /// written then: a step after it that fails (here the device-session
        /// update) leaves the key behind, never unrecorded.
        #[tokio::test]
        async fn a_device_approval_that_fails_after_minting_still_audits_the_key() {
            use sea_orm::ConnectionTrait;

            let mut test_db = match TestDatabase::with_migrations().await {
                Ok(db) => db,
                Err(error)
                    if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
                {
                    println!("Docker not available, skipping test: {error}");
                    return;
                }
                Err(error) => panic!("test database setup failed: {error}"),
            };
            let db = test_db.db.clone();
            let audit = Arc::new(crate::http_test_support::RecordingAudit::default());
            let state = crate::http_test_support::auth_state_with_audit(db.clone(), audit.clone());
            let app = router(state.clone(), db.clone());
            state.user_service.initialize_roles().await.unwrap();
            let admin =
                insert_user(&db, &format!("admin-{}@example.com", uuid::Uuid::new_v4())).await;
            state
                .user_service
                .assign_role_by_type(admin.id, RoleType::Admin)
                .await
                .unwrap();
            let cookie = session_cookie(&state, admin.id).await;

            let (status, started) = send(
                &app,
                "POST",
                "/auth/cli/device/start",
                None,
                Some(serde_json::json!({ "client_name": "test-host" })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "device start: {started}");

            // From here on, approving the session cannot be stored.
            db.execute_unprepared(
                "CREATE FUNCTION refuse_cli_session_update() RETURNS trigger \
                 LANGUAGE plpgsql AS $$ BEGIN \
                 RAISE EXCEPTION 'session update refused by the test'; END $$; \
                 CREATE TRIGGER refuse_cli_session_update BEFORE UPDATE ON cli_login_sessions \
                 FOR EACH ROW EXECUTE FUNCTION refuse_cli_session_update();",
            )
            .await
            .unwrap();

            let (status, approved) = send(
                &app,
                "POST",
                "/auth/cli/device/approve",
                Some(("cookie", &cookie)),
                Some(serde_json::json!({ "user_code": started["user_code"] })),
            )
            .await;
            assert_ne!(status, StatusCode::OK, "the approval must fail: {approved}");

            let events = audit.payloads();
            let (_, key_audit) = events
                .iter()
                .find(|(operation, _)| operation == "API_KEY_CREATED")
                .unwrap_or_else(|| panic!("the minted key went unrecorded: {events:?}"));
            assert_eq!(key_audit["owner_user_id"], admin.id);
            assert_eq!(key_audit["role_type"], "admin");
            assert!(
                !events
                    .iter()
                    .any(|(operation, _)| operation == "LOGIN_SUCCESS"),
                "a failed approval is not a sign-in: {events:?}"
            );
            test_db.cleanup().await;
        }
    }
}
