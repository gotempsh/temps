// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Agent vault access (ADR-132): agent keys on a vault (administrators),
//! the session API an agent key calls, and the agent proxy settings.

use std::sync::Arc;

use axum::{
    extract::{Extension, Path, Query, State},
    http::{header, HeaderValue, StatusCode},
    response::IntoResponse,
    Json,
};
use temps_authz::{deny_deployment_token, permission_guard, AuthContext, RequireAuth};
use temps_core::{problemdetails::Problem, RequestMetadata};

use super::{handler::audit, AccessAppState};
use crate::agent::error::UnservedCleanup;
use crate::agent::types::{
    AgentKeyList, AgentKeyQuery, AgentKeyResponse, AgentProxyStatus, AgentSessionResponse,
    IssueAgentKeyRequest, IssuedAgentKeyResponse, PatchAgentProxySettings,
    StartAgentSessionRequest,
};
use crate::agent::AgentAccessError;

impl From<AgentAccessError> for Problem {
    fn from(error: AgentAccessError) -> Self {
        // (status, title, whether the fix is in the agent proxy settings)
        let (status, title, setup) = match &error {
            AgentAccessError::VaultNotFound { .. } => {
                (StatusCode::NOT_FOUND, "Vault not found", false)
            }
            AgentAccessError::BundleNotFound { .. } => {
                (StatusCode::NOT_FOUND, "Bundle not found", false)
            }
            AgentAccessError::KeyNotFound { .. } => {
                (StatusCode::NOT_FOUND, "Agent key not found", false)
            }
            AgentAccessError::SessionNotFound { .. } => {
                (StatusCode::NOT_FOUND, "Agent session not found", false)
            }
            AgentAccessError::KeyInactive { .. } => (
                StatusCode::FORBIDDEN,
                "Agent key is revoked or expired",
                false,
            ),
            AgentAccessError::SessionNotServed { .. } => (
                StatusCode::SERVICE_UNAVAILABLE,
                "Agent proxy did not serve the session",
                false,
            ),
            AgentAccessError::SessionNotCut { .. } => (
                StatusCode::SERVICE_UNAVAILABLE,
                "Agent proxy has not closed the session yet",
                false,
            ),
            AgentAccessError::KeyNotCut { .. } => (
                StatusCode::SERVICE_UNAVAILABLE,
                "Agent key revoked, sessions not yet cut",
                false,
            ),
            AgentAccessError::KeyRotated { .. } => {
                (StatusCode::UNAUTHORIZED, "Agent key was rotated", false)
            }
            AgentAccessError::LinkRevoked { .. } => (
                StatusCode::FORBIDDEN,
                "Agent key is no longer linked to its vault",
                false,
            ),
            AgentAccessError::SessionEnded { .. } => {
                (StatusCode::CONFLICT, "Agent session has ended", false)
            }
            AgentAccessError::Validation { .. } | AgentAccessError::ProxySetting { .. } => (
                StatusCode::BAD_REQUEST,
                "Invalid agent access request",
                false,
            ),
            AgentAccessError::UnsupportedService { .. } => (
                StatusCode::CONFLICT,
                "Bundle holds a service agents cannot use",
                false,
            ),
            AgentAccessError::TooManyKeySessions { .. } => (
                StatusCode::CONFLICT,
                "Agent key has too many live sessions",
                false,
            ),
            AgentAccessError::ProxyFull { .. } => (
                StatusCode::SERVICE_UNAVAILABLE,
                "Agent proxy is full",
                false,
            ),
            AgentAccessError::ProxyDisabled => {
                (StatusCode::SERVICE_UNAVAILABLE, "Agent proxy is off", true)
            }
            AgentAccessError::IssueKey { source, .. } => return source.to_problem(),
            AgentAccessError::Settings {
                source: temps_config::ConfigServiceError::ChangeRefused(refusal),
                ..
            } => return refusal.to_problem(),
            AgentAccessError::Database { .. } | AgentAccessError::Settings { .. } => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Agent access storage failed",
                false,
            ),
            AgentAccessError::ProxySettingsTask { .. } => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Agent proxy settings update failed",
                false,
            ),
            AgentAccessError::Gateway { .. } => (
                StatusCode::SERVICE_UNAVAILABLE,
                "Agent proxy unavailable",
                true,
            ),
        };
        if status.is_server_error() {
            // The cause stays in the log; the response says what failed.
            let cause = std::error::Error::source(&error).map(ToString::to_string);
            tracing::error!(error = %error, cause = ?cause, "Agent vault access request failed");
        }
        let problem = temps_core::error_builder::ErrorBuilder::new(status)
            .title(title)
            .detail(error.to_string());
        if setup {
            problem
                .value("setup_path", crate::agent::PROXY_SETUP_PATH)
                .build()
        } else {
            problem.build()
        }
    }
}

fn require_admin(auth: &AuthContext) -> Result<(), Problem> {
    if auth.is_admin() {
        return Ok(());
    }
    Err(temps_core::error_builder::forbidden()
        .detail("Agent keys and the agent proxy are managed by an instance administrator")
        .build())
}

/// A start or renewal the proxy did not serve committed a session, then
/// ended it, or tried to and left the end pending (the session expires
/// unused): that write is audited like any other before the 503 goes out,
/// under an operation that says which.
async fn unserved_audit(
    state: &AccessAppState,
    auth: &AuthContext,
    metadata: RequestMetadata,
    error: &AgentAccessError,
    operation: UnservedOperation,
) {
    if let AgentAccessError::SessionNotServed {
        session_id,
        bundle_version,
        cleanup,
        ..
    } = error
    {
        let operation = match cleanup {
            UnservedCleanup::Ended => operation.ended,
            UnservedCleanup::Pending { .. } => operation.pending,
        };
        audit(
            state,
            auth,
            metadata,
            None,
            session_id.as_str(),
            *bundle_version,
            operation,
        )
        .await;
    }
}

/// The audit operations of an unserved start or renewal.
struct UnservedOperation {
    ended: &'static str,
    pending: &'static str,
}

/// The calling agent key and its bundle; any other caller is refused.
fn require_agent_key(auth: &AuthContext) -> Result<(i32, String), Problem> {
    auth.agent_key()
        .map(|(id, bundle)| (id, bundle.to_owned()))
        .ok_or_else(|| {
            temps_core::error_builder::forbidden()
                .detail("Only an agent key (tkv_) starts, renews and ends agent sessions")
                .build()
        })
}

/// Which secret of the agent key authenticated: a session starts only while
/// it is still the key's secret. Unknown means it cannot be checked, so the
/// request is refused rather than trusted.
fn presented_credential(
    auth: &AuthContext,
    key_id: i32,
) -> Result<temps_authz::AgentKeyCredential, Problem> {
    auth.agent_key_credential().cloned().ok_or_else(|| {
        temps_core::error_builder::unauthorized()
            .detail(format!(
                "Agent key {key_id} did not authenticate with its secret; sign in with the key again"
            ))
            .build()
    })
}

/// The optional session request body, read after the caller is authorized:
/// an empty body asks for no extra variables.
fn session_request(body: &[u8]) -> Result<StartAgentSessionRequest, Problem> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(StartAgentSessionRequest::default());
    }
    serde_json::from_slice(body).map_err(|error| {
        temps_core::error_builder::bad_request()
            .detail(format!("Invalid agent session request body: {error}"))
            .build()
    })
}

/// A response carrying a secret shown once.
fn no_store(status: StatusCode, body: impl serde::Serialize) -> impl IntoResponse {
    (
        status,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(body),
    )
}

#[utoipa::path(post, path = "/access-vaults/{vault_id}/agent-keys", tag = "Vault agent access",
    params(("vault_id" = String, Path)),
    request_body = IssueAgentKeyRequest,
    responses(
        (status = 201, description = "Issued; the key is shown once", body = IssuedAgentKeyResponse),
        (status = 400, description = "Invalid name or expiry (required, at most 90 days)"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Not an administrator"),
        (status = 404, description = "Vault or bundle not found"),
        (status = 409, description = "A key with this name exists"),
        (status = 428, description = "Recent MFA verification is required first"),
        (status = 500, description = "Storage failure")
    ),
    security(("bearer_auth" = [])))]
pub async fn issue_agent_key(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AccessAppState>>,
    Path(vault_id): Path<String>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<IssueAgentKeyRequest>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    permission_guard!(auth, ProjectsWrite);
    require_admin(&auth)?;
    // An agent key is a credential that outlives the session that made it:
    // the same step-up as any other API key.
    temps_auth::require_sensitive_action(
        state.sensitive_action_authorizer.as_ref(),
        &auth,
        temps_core::SensitiveAction::CreateApiKey,
    )
    .await?;
    let (key, secret) = state
        .agent
        .issue_key(&vault_id, auth.user_id(), request, auth.api_key_id())
        .await?;
    let key_id = key.id.to_string();
    audit(
        &state,
        &auth,
        metadata,
        None,
        (&key_id, &vault_id),
        1,
        "CREATE_VAULT_AGENT_KEY",
    )
    .await;
    // The key stays out of the command, so copying it never puts the secret
    // in shell history; the CLI reads it from TEMPS_API_KEY.
    let base = state.agent.external_url().await;
    let command = format!("TEMPS_URL={base} bunx @temps-sdk/cli vault run -- claude");
    Ok(no_store(
        StatusCode::CREATED,
        IssuedAgentKeyResponse {
            key,
            api_key: secret.expose().to_owned(),
            command,
        },
    ))
}

#[utoipa::path(get, path = "/access-vaults/{vault_id}/agent-keys", tag = "Vault agent access",
    params(("vault_id" = String, Path), AgentKeyQuery),
    responses(
        (status = 200, description = "The vault's agent keys, newest first", body = AgentKeyList),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Not an administrator"),
        (status = 404, description = "Vault not found"),
        (status = 500, description = "Storage failure")
    ),
    security(("bearer_auth" = [])))]
pub async fn list_agent_keys(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AccessAppState>>,
    Path(vault_id): Path<String>,
    Query(query): Query<AgentKeyQuery>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    permission_guard!(auth, ProjectsRead);
    require_admin(&auth)?;
    let keys = state.agent.list_keys(&vault_id, query).await?;
    Ok((StatusCode::OK, Json(keys)))
}

#[utoipa::path(delete, path = "/access-vaults/{vault_id}/agent-keys/{key_id}", tag = "Vault agent access",
    params(("vault_id" = String, Path), ("key_id" = i32, Path)),
    responses(
        (status = 200, description = "Revoked, with its link and sessions", body = AgentKeyResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Not an administrator"),
        (status = 404, description = "No such key on this vault"),
        (status = 503, description = "Revoked, but the agent proxy has not confirmed its sessions are cut: they stop within 30 seconds at the latest, and revoking again confirms"),
        (status = 500, description = "Storage failure")
    ),
    security(("bearer_auth" = [])))]
pub async fn revoke_agent_key(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AccessAppState>>,
    Path((vault_id, key_id)): Path<(String, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    permission_guard!(auth, ProjectsWrite);
    require_admin(&auth)?;
    let revoked = state.agent.revoke_key(&vault_id, key_id).await;
    // The revocation is committed even when the proxy has not confirmed the cut.
    if matches!(revoked, Ok(_) | Err(AgentAccessError::KeyNotCut { .. })) {
        let audited_id = key_id.to_string();
        audit(
            &state,
            &auth,
            metadata,
            None,
            (&audited_id, &vault_id),
            1,
            "REVOKE_VAULT_AGENT_KEY",
        )
        .await;
    }
    Ok((StatusCode::OK, Json(revoked?)))
}

#[utoipa::path(post, path = "/vault-agent/sessions", tag = "Vault agent access",
    request_body = StartAgentSessionRequest,
    responses(
        (status = 201, description = "Started; the session token is shown once", body = AgentSessionResponse),
        (status = 400, description = "Invalid variable names, or the key expires within a minute"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Not an agent key, or the key or its link is revoked"),
        (status = 404, description = "The key's bundle is retired"),
        (status = 409, description = "The bundle holds a service agents cannot use, or the key holds too many sessions"),
        (status = 503, description = "The agent proxy is off, not listening or full, or did not serve the new session. An unserved session is ended, or, if ending it failed after retries, left to expire unused; the detail says which. Start again"),
        (status = 500, description = "Storage failure")
    ),
    security(("bearer_auth" = [])))]
pub async fn start_agent_session(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AccessAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    body: axum::body::Bytes,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, VaultAgentSessionsWrite);
    let (key_id, bundle_id) = require_agent_key(&auth)?;
    let credential = presented_credential(&auth, key_id)?;
    let request = session_request(&body)?;
    let session = match state
        .agent
        .start_session(key_id, &credential, &bundle_id, request)
        .await
    {
        Ok(session) => session,
        Err(error) => {
            unserved_audit(
                &state,
                &auth,
                metadata,
                &error,
                UnservedOperation {
                    ended: "START_VAULT_AGENT_SESSION_UNSERVED",
                    pending: "START_VAULT_AGENT_SESSION_UNSERVED_END_PENDING",
                },
            )
            .await;
            return Err(error.into());
        }
    };
    audit(
        &state,
        &auth,
        metadata,
        None,
        session.session_id.as_str(),
        session.bundle_version,
        "START_VAULT_AGENT_SESSION",
    )
    .await;
    Ok(no_store(StatusCode::CREATED, session))
}

#[utoipa::path(post, path = "/vault-agent/sessions/{session_id}/renew", tag = "Vault agent access",
    params(("session_id" = String, Path)),
    request_body = StartAgentSessionRequest,
    responses(
        (status = 201, description = "The replacing session; the old one serves its open connections until it expires", body = AgentSessionResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Not an agent key, or the key or its link is revoked"),
        (status = 404, description = "No such session of this key"),
        (status = 409, description = "The session has ended"),
        (status = 503, description = "The agent proxy is off, not listening or full, or did not serve the new session. An unserved session is ended, or, if ending it failed after retries, left to expire unused; the detail says which. Start again"),
        (status = 500, description = "Storage failure")
    ),
    security(("bearer_auth" = [])))]
pub async fn renew_agent_session(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AccessAppState>>,
    Path(session_id): Path<String>,
    Extension(metadata): Extension<RequestMetadata>,
    body: axum::body::Bytes,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, VaultAgentSessionsWrite);
    let (key_id, bundle_id) = require_agent_key(&auth)?;
    let credential = presented_credential(&auth, key_id)?;
    let request = session_request(&body)?;
    let session = match state
        .agent
        .renew_session(key_id, &credential, &bundle_id, &session_id, request)
        .await
    {
        Ok(session) => session,
        Err(error) => {
            unserved_audit(
                &state,
                &auth,
                metadata,
                &error,
                UnservedOperation {
                    ended: "RENEW_VAULT_AGENT_SESSION_UNSERVED",
                    pending: "RENEW_VAULT_AGENT_SESSION_UNSERVED_END_PENDING",
                },
            )
            .await;
            return Err(error.into());
        }
    };
    audit(
        &state,
        &auth,
        metadata,
        None,
        session.session_id.as_str(),
        session.bundle_version,
        "RENEW_VAULT_AGENT_SESSION",
    )
    .await;
    Ok(no_store(StatusCode::CREATED, session))
}

#[utoipa::path(delete, path = "/vault-agent/sessions/{session_id}", tag = "Vault agent access",
    params(("session_id" = String, Path)),
    responses(
        (status = 204, description = "Ended; its connections are closed"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Not an agent key"),
        (status = 404, description = "No such session of this key"),
        (status = 503, description = "Ended, but the agent proxy has not confirmed its connections are closed: end it again"),
        (status = 500, description = "Storage failure")
    ),
    security(("bearer_auth" = [])))]
pub async fn end_agent_session(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AccessAppState>>,
    Path(session_id): Path<String>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, VaultAgentSessionsWrite);
    let (key_id, _) = require_agent_key(&auth)?;
    if let Err(error) = state.agent.end_session(key_id, &session_id).await {
        // The end is committed even when the proxy has not confirmed the cut.
        if matches!(error, AgentAccessError::SessionNotCut { .. }) {
            audit(
                &state,
                &auth,
                metadata,
                None,
                session_id.as_str(),
                1,
                "END_VAULT_AGENT_SESSION",
            )
            .await;
        }
        return Err(error.into());
    }
    audit(
        &state,
        &auth,
        metadata,
        None,
        session_id.as_str(),
        1,
        "END_VAULT_AGENT_SESSION",
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(get, path = "/vault-agent/proxy", tag = "Vault agent access",
    responses(
        (status = 200, description = "Whether agents can connect, and why not", body = AgentProxyStatus),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Not an administrator"),
        (status = 500, description = "Storage failure")
    ),
    security(("bearer_auth" = [])))]
pub async fn get_agent_proxy(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AccessAppState>>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    permission_guard!(auth, ProjectsRead);
    require_admin(&auth)?;
    Ok((StatusCode::OK, Json(state.agent.proxy_status().await?)))
}

#[utoipa::path(patch, path = "/vault-agent/proxy", tag = "Vault agent access",
    request_body = PatchAgentProxySettings,
    responses(
        (status = 200, description = "Saved and applied to the listener", body = AgentProxyStatus),
        (status = 400, description = "Invalid port, host or bind address"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Not an administrator"),
        (status = 500, description = "Storage failure")
    ),
    security(("bearer_auth" = [])))]
pub async fn update_agent_proxy(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AccessAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(patch): Json<PatchAgentProxySettings>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    permission_guard!(auth, SettingsWrite);
    require_admin(&auth)?;
    // Audited by the save's own task once it commits, so a dropped request
    // or a failed apply still leaves its entry.
    let audit_state = Arc::clone(&state);
    let (status, _) = state
        .agent
        .update_proxy_settings(patch, move |saved| async move {
            let resource = format!(
                "vault_agent_proxy:{}:{}",
                if saved.enabled { "on" } else { "off" },
                saved.listen_address()
            );
            audit(
                &audit_state,
                &auth,
                metadata,
                None,
                resource.as_str(),
                1,
                "UPDATE_VAULT_AGENT_PROXY_SETTINGS",
            )
            .await;
        })
        .await?;
    Ok((StatusCode::OK, Json(status)))
}
