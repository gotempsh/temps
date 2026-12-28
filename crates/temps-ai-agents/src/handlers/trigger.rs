// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse,
    },
    routing::{get, post},
    Extension, Json, Router,
};
use futures::Stream;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_core::crypto::constant_time_eq;
use utoipa::ToSchema;

use temps_authz::{permission_guard, project_access_guard, RequireAuth};
use temps_core::audit::{AuditContext, AuditOperation};
use temps_core::detached_write::run_to_completion;
use temps_core::problemdetails::{self, Problem};
use temps_core::RequestMetadata;

use crate::ai_cli::{self, AiCliStatus};
use crate::error::AgentError;
use crate::handlers::runs::AgentRunResponse;
use crate::handlers::AppState;

#[derive(Debug, Deserialize, ToSchema)]
pub struct TriggerAgentRequest {
    pub trigger_source_type: Option<String>,
    pub trigger_source_id: Option<i32>,
    /// Optional context from the user (e.g. a research topic, bug description, or instructions).
    pub user_context: Option<String>,
}

// ── Audit ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
struct AgentRunTriggeredAudit {
    context: AuditContext,
    project_id: i32,
    agent_slug: String,
    run_id: i32,
    trigger_type: String,
}

impl AuditOperation for AgentRunTriggeredAudit {
    fn operation_type(&self) -> String {
        "AGENT_RUN_TRIGGERED".to_string()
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

// ── Routes ────────────────────────────────────────────────────────────────────

// Note: the ephemeral CLI dry-run endpoint (`/projects/{id}/workflows/dry-run`)
// lives in `handlers::workflows` — it owns its own routes, request type, and
// audit struct.

/// Request body ceiling for the agent webhook trigger. Matches what the route
/// accepted before it declared a limit (axum's default).
const WEBHOOK_TRIGGER_BODY_LIMIT: usize = 2 * 1024 * 1024;

/// The agent webhook trigger (ADR-051 D3).
///
/// Called by whatever system the operator wired the agent to, from the open
/// internet and with no session, so it is mounted on the public router. The
/// handler authenticates the request with the agent's `X-Webhook-Token`
/// (constant-time compared) and never reads the session cookie.
pub fn public_routes() -> Router<Arc<AppState>> {
    Router::new().route(
        "/agents/webhook/{webhook_id}",
        post(webhook_trigger).layer(axum::extract::DefaultBodyLimit::max(
            WEBHOOK_TRIGGER_BODY_LIMIT,
        )),
    )
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/projects/{project_id}/agents/{slug}/trigger",
            post(trigger_agent),
        )
        .route(
            "/projects/{project_id}/agents/cli-status",
            get(get_cli_status),
        )
        .route(
            "/projects/{project_id}/agents/sandbox-status",
            get(get_sandbox_status),
        )
        // Global sandbox status and management (for settings page)
        .route("/settings/sandbox-status", get(get_global_sandbox_status))
        .route("/settings/sandbox-rebuild", post(rebuild_sandbox_image))
        .route(
            "/projects/{project_id}/agents/smoke-test",
            post(smoke_test_agent),
        )
        .route("/settings/agent-token", post(save_agent_token))
}

// ── Handlers ──────────────────────────────────────────────────────────────────

#[utoipa::path(
    tag = "Agents",
    post,
    path = "/projects/{project_id}/agents/{slug}/trigger",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("slug" = String, Path, description = "Agent slug"),
    ),
    request_body = TriggerAgentRequest,
    responses(
        (status = 202, description = "Agent run created and queued", body = AgentRunResponse),
        (status = 400, description = "Validation error"),
        (status = 402, description = "Daily budget exceeded"),
        (status = 404, description = "Agent not found"),
        (status = 422, description = "AI CLI not installed"),
        (status = 429, description = "Cooldown active"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn trigger_agent(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((project_id, slug)): Path<(i32, String)>,
    Json(request): Json<TriggerAgentRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ProjectsWrite);
    project_access_guard!(auth, project_id, app_state.project_access_checker);

    // Load agent to get config_id and verify it is enabled
    let agent = app_state
        .config_service
        .get_agent_by_slug(project_id, &slug)
        .await
        .map_err(Problem::from)?
        .ok_or_else(|| {
            Problem::from(AgentError::AgentNotFound {
                project_id,
                slug: slug.clone(),
            })
        })?;

    if !agent.enabled {
        return Err(Problem::from(AgentError::Validation {
            message: format!(
                "Agent '{}' is disabled for project {}. Enable it in the config first.",
                slug, project_id
            ),
        }));
    }

    // If the caller is linking the run to an error group, validate it here so
    // they get a 400 synchronously. The executor also revalidates (and checks
    // cross-project ownership) in `load_error_context`, but failing early
    // surfaces the problem immediately in the HTTP response instead of in a
    // background run that errors out mid-execution.
    if request.trigger_source_type.as_deref() == Some("error_group") {
        use sea_orm::EntityTrait;
        let group_id = request.trigger_source_id.ok_or_else(|| {
            Problem::from(AgentError::Validation {
                message: "trigger_source_id is required when trigger_source_type is 'error_group'"
                    .to_string(),
            })
        })?;
        let group = temps_entities::error_groups::Entity::find_by_id(group_id)
            .one(app_state.db.as_ref())
            .await
            .map_err(AgentError::Database)
            .map_err(Problem::from)?
            .ok_or_else(|| {
                Problem::from(AgentError::Validation {
                    message: format!(
                        "Error group {} not found for project {}",
                        group_id, project_id
                    ),
                })
            })?;
        if group.project_id != project_id {
            return Err(Problem::from(AgentError::Validation {
                message: format!(
                    "Error group {} does not belong to project {}",
                    group_id, project_id
                ),
            }));
        }
    }

    // Create the run record with "pending" status
    let run = app_state
        .run_service
        .create_run(
            project_id,
            agent.id,
            "manual".to_string(),
            request.trigger_source_id,
            request.trigger_source_type.clone(),
            request.user_context,
        )
        .await
        .map_err(Problem::from)?;

    // Spawn the executor in the background
    let executor = app_state.executor.clone();
    let run_id = run.id;
    tokio::spawn(async move {
        executor.execute_run(run_id).await;
    });

    // Audit log (non-fatal)
    let audit = AgentRunTriggeredAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        project_id,
        agent_slug: slug.clone(),
        run_id: run.id,
        trigger_type: "manual".to_string(),
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        tracing::error!(
            "Failed to create audit log for agent trigger (project {}, slug {}, run {}): {}",
            project_id,
            slug,
            run.id,
            e
        );
    }

    let run_resp = AgentRunResponse::from_with_agent(run, Some(agent.slug), Some(agent.name));

    Ok((StatusCode::ACCEPTED, Json(run_resp)))
}

// ── Public Webhook Trigger ────────────────────────────────────────────────────

#[derive(Debug, Deserialize, ToSchema)]
pub struct WebhookTriggerRequest {
    /// Arbitrary JSON payload from the caller. Passed to the agent as user_context.
    #[serde(flatten)]
    pub payload: serde_json::Value,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct WebhookTriggerResponse {
    pub run_id: i32,
    pub status: String,
}

/// Public webhook endpoint. Authenticated via `X-Webhook-Token` header.
///
/// `POST /api/agents/webhook/{webhook_id}`
/// Header: `X-Webhook-Token: <secret>`
///
/// The `webhook_id` in the URL is a short non-secret identifier (safe to log).
/// The actual credential is the secret token in the header.
///
/// Accepts any JSON body, which is passed as `user_context` to the agent run.
/// Whether `presented` is the webhook token whose digest the row holds.
///
/// `project_agents.webhook_token` stores a SHA-256 digest, never the token,
/// so the presented value is hashed before the comparison. Still constant
/// time: how long the comparison takes must not say how much of a guess was
/// right.
fn webhook_token_matches(presented: &str, stored: &str) -> bool {
    constant_time_eq(
        crate::services::config_service::stored_webhook_token(presented).as_bytes(),
        stored.as_bytes(),
    )
}

#[utoipa::path(
    tag = "Agents",
    post,
    path = "/agents/webhook/{webhook_id}",
    params(
        ("webhook_id" = String, Path, description = "Webhook ID (non-secret)"),
    ),
    request_body = WebhookTriggerRequest,
    responses(
        (status = 202, description = "Agent run created", body = WebhookTriggerResponse),
        (status = 401, description = "Missing or invalid X-Webhook-Token header"),
        (status = 404, description = "Invalid webhook ID"),
        (status = 422, description = "Agent disabled"),
    ),
)]
pub async fn webhook_trigger(
    State(app_state): State<Arc<AppState>>,
    Path(webhook_id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<WebhookTriggerRequest>,
) -> Result<impl IntoResponse, Problem> {
    // Extract X-Webhook-Token header
    let provided_token = headers
        .get("x-webhook-token")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            problemdetails::new(StatusCode::UNAUTHORIZED)
                .with_title("Missing Webhook Token")
                .with_detail("X-Webhook-Token header is required")
        })?;

    // Look up agent by webhook ID (non-secret URL identifier)
    let agent = app_state
        .config_service
        .get_agent_by_webhook_id(&webhook_id)
        .await
        .map_err(Problem::from)?
        .ok_or_else(|| {
            problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Invalid Webhook ID")
                .with_detail("No agent found for the provided webhook ID")
        })?;

    // Validate the secret token from the header
    let expected_token = agent.webhook_token.as_deref().ok_or_else(|| {
        problemdetails::new(StatusCode::NOT_FOUND)
            .with_title("Webhook Not Configured")
            .with_detail("This agent does not have webhook triggers enabled")
    })?;

    if !webhook_token_matches(provided_token, expected_token) {
        return Err(problemdetails::new(StatusCode::UNAUTHORIZED)
            .with_title("Invalid Webhook Token")
            .with_detail("The provided X-Webhook-Token does not match"));
    }

    if !agent.enabled {
        return Err(problemdetails::new(StatusCode::UNPROCESSABLE_ENTITY)
            .with_title("Agent Disabled")
            .with_detail(format!(
                "Agent '{}' is disabled. Enable it before triggering via webhook.",
                agent.slug
            )));
    }

    // Serialize the payload as user_context
    let user_context =
        if request.payload.is_null() || request.payload.as_object().is_some_and(|m| m.is_empty()) {
            None
        } else {
            Some(serde_json::to_string(&request.payload).unwrap_or_default())
        };

    // Create the run
    let run = app_state
        .run_service
        .create_run(
            agent.project_id,
            agent.id,
            "webhook".to_string(),
            None,
            Some("webhook".to_string()),
            user_context,
        )
        .await
        .map_err(Problem::from)?;

    // Spawn the executor
    let executor = app_state.executor.clone();
    let run_id = run.id;
    tokio::spawn(async move {
        executor.execute_run(run_id).await;
    });

    Ok((
        StatusCode::ACCEPTED,
        Json(WebhookTriggerResponse {
            run_id: run.id,
            status: "pending".to_string(),
        }),
    ))
}

// ── CLI Status ────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct CliStatusQuery {
    /// AI provider to check: "claude_cli" or "codex_cli". Defaults to "claude_cli".
    pub provider: Option<String>,
}

#[utoipa::path(
    tag = "Agents",
    get,
    path = "/projects/{project_id}/agents/cli-status",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("provider" = Option<String>, Query, description = "AI provider: claude_cli or codex_cli"),
    ),
    responses(
        (status = 200, description = "CLI status"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_cli_status(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<CliStatusQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ProjectsRead);
    project_access_guard!(auth, project_id, app_state.project_access_checker);

    let provider_name = query.provider.as_deref().unwrap_or("claude_cli");

    let status = match ai_cli::create_provider(provider_name) {
        Some(provider) => provider.get_status().await,
        None => AiCliStatus {
            provider: provider_name.into(),
            installed: false,
            version: None,
            authenticated: false,
            auth_method: None,
            email: None,
            subscription_type: None,
            setup_hint: Some(format!(
                "Unknown AI provider '{}'. Supported: claude_cli, opencode, codex_cli",
                provider_name
            )),
        },
    };

    Ok(Json(status))
}

// ── Sandbox Status ───────────────────────────────────────────────────────────

#[derive(Debug, Serialize, ToSchema)]
pub struct SandboxStatusResponse {
    pub docker_available: bool,
    pub image_ready: bool,
    pub image_name: String,
    pub error: Option<String>,
    pub firecracker_available: bool,
    /// Experimental microsandbox microVM backend (ADR-050). Always present:
    /// when not configured it carries the reason and where to set it up.
    pub microsandbox: crate::sandbox::microsandbox::MicrosandboxCapability,
    /// Whether Firecracker sandboxes can open interactive terminals (the
    /// guest terminal agent must be staged). Always present, with the reason
    /// and fix when not, so clients never have to infer it from a 409.
    pub firecracker_terminal: crate::sandbox::TerminalCapability,
}

/// Sandbox status on a control plane that runs no workloads (ADR 063).
/// Nothing on this host is probed: there is no daemon to ask, and the
/// microVM backends are never set up here. The error says what is and is
/// not possible instead of "Docker is not available".
fn sandbox_status_without_local_host() -> SandboxStatusResponse {
    let reason = AgentError::NoLocalSandboxHost {
        operation: "An AI agent run".to_string(),
    }
    .to_string();
    let not_here = "this control plane runs no workloads, so no microVM runs on its own host";
    SandboxStatusResponse {
        docker_available: false,
        image_ready: false,
        image_name: String::new(),
        error: Some(reason),
        firecracker_available: false,
        microsandbox: crate::sandbox::microsandbox::MicrosandboxCapability {
            configured: false,
            reason: Some(not_here.to_string()),
            setup_path: None,
            setup_command: None,
            runtime_version: crate::sandbox::microsandbox::MICROSANDBOX_VERSION.to_string(),
            terminal: crate::sandbox::TerminalCapability::unsupported(not_here, None),
        },
        firecracker_terminal: crate::sandbox::TerminalCapability::unsupported(not_here, None),
    }
}

#[utoipa::path(
    tag = "Agents",
    get,
    path = "/projects/{project_id}/agents/sandbox-status",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
    ),
    responses(
        (status = 200, description = "Project-scoped sandbox readiness (Docker + agent image)", body = SandboxStatusResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_sandbox_status(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ProjectsRead);
    project_access_guard!(auth, project_id, app_state.project_access_checker);

    if !app_state.local_workloads {
        return Ok(Json(sandbox_status_without_local_host()));
    }

    let sandbox_registry = &app_state.executor.sandbox_registry();
    let provider = sandbox_registry.provider();

    // Check Docker connectivity
    let docker_available = provider.is_available().await;

    // Check if sandbox image exists
    let (image_ready, image_name, error) = if docker_available {
        match provider.image_status().await {
            Ok((ready, name)) => (ready, name, None),
            Err(e) => (false, String::new(), Some(e.to_string())),
        }
    } else {
        (
            false,
            String::new(),
            Some("Docker is not available on this server".to_string()),
        )
    };

    Ok(Json(SandboxStatusResponse {
        docker_available,
        image_ready,
        image_name,
        error,
        firecracker_available: false,
        microsandbox: crate::sandbox::microsandbox::microsandbox_capability(
            &crate::sandbox::microsandbox::host_data_dir(),
        ),
        firecracker_terminal: crate::sandbox::firecracker::firecracker_terminal_capability(
            &crate::sandbox::microsandbox::host_data_dir(),
        ),
    }))
}

#[utoipa::path(
    tag = "Agents",
    get,
    path = "/settings/sandbox-status",
    responses(
        (status = 200, description = "Global sandbox readiness for the settings page", body = SandboxStatusResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_global_sandbox_status(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);

    if !app_state.local_workloads {
        return Ok(Json(sandbox_status_without_local_host()));
    }

    let provider = app_state.executor.sandbox_registry().provider();
    let docker_available = provider.is_available().await;

    let (image_ready, image_name, error) = if docker_available {
        match provider.image_status().await {
            Ok((ready, name)) => (ready, name, None),
            Err(e) => (false, String::new(), Some(e.to_string())),
        }
    } else {
        (
            false,
            String::new(),
            Some("Docker is not available on this server".to_string()),
        )
    };

    #[allow(
        clippy::disallowed_methods,
        reason = "bootstrap: TEMPS_DATA_DIR (with host lookup of HOME as fallback) locates the data directory and is fixed before the database exists"
    )]
    let data_dir = std::env::var("TEMPS_DATA_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            std::path::PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into()))
                .join(".temps")
        });
    let firecracker_available =
        crate::sandbox::firecracker::is_firecracker_available(&data_dir).await;
    let microsandbox = crate::sandbox::microsandbox::microsandbox_capability(&data_dir);
    let firecracker_terminal =
        crate::sandbox::firecracker::firecracker_terminal_capability(&data_dir);

    Ok(Json(SandboxStatusResponse {
        docker_available,
        image_ready,
        image_name,
        error,
        firecracker_available,
        microsandbox,
        firecracker_terminal,
    }))
}

#[utoipa::path(
    tag = "Agents",
    post,
    path = "/settings/sandbox-rebuild",
    responses(
        (status = 200, description = "Server-Sent Events stream of rebuild progress; final event `{\"type\":\"done\",\"success\":bool,...}`", content_type = "text/event-stream"),
        (status = 409, description = "This control plane runs no workloads, so it builds no sandbox image", body = temps_core::problemdetails::ProblemDetails),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn rebuild_sandbox_image(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
) -> Result<Sse<impl Stream<Item = Result<Event, std::convert::Infallible>>>, Problem> {
    permission_guard!(auth, SettingsWrite);
    if !app_state.local_workloads {
        return Err(Problem::from(AgentError::NoLocalSandboxHost {
            operation: "Building the sandbox image".to_string(),
        }));
    }

    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(64);

    // Spawn the build in the background, sending progress to the channel.
    let provider = app_state.executor.sandbox_registry().provider_arc();
    tokio::spawn(async move {
        let result = provider.rebuild_image_with_progress(tx.clone()).await;
        match result {
            Ok(name) => {
                let _ = tx
                    .send(
                        serde_json::json!({
                            "type": "done",
                            "success": true,
                            "image_name": name,
                        })
                        .to_string(),
                    )
                    .await;
            }
            Err(e) => {
                let _ = tx
                    .send(
                        serde_json::json!({
                            "type": "done",
                            "success": false,
                            "error": e.to_string(),
                        })
                        .to_string(),
                    )
                    .await;
            }
        }
    });

    let stream = async_stream::stream! {
        while let Some(msg) = rx.recv().await {
            yield Ok(Event::default().data(msg));
        }
    };

    Ok(Sse::new(stream).keep_alive(sse_keep_alive()))
}

/// Shared SSE keep-alive: sends `: heartbeat` every 15s so clients behind
/// slow networks or idle proxies detect dropped connections quickly. See
/// `handlers::runs::sse_keep_alive` for the full rationale.
fn sse_keep_alive() -> KeepAlive {
    KeepAlive::new()
        .interval(std::time::Duration::from_secs(15))
        .text("heartbeat")
}

// ── Smoke Test ───────────────────────────────────────────────────────────────

#[derive(Debug, Serialize, ToSchema)]
pub struct SmokeTestResponse {
    /// Whether the smoke test passed
    pub passed: bool,
    /// Where the test ran: "host" or "sandbox"
    pub environment: String,
    /// Claude CLI installed?
    pub cli_installed: bool,
    /// Claude CLI authenticated?
    pub cli_authenticated: bool,
    /// Claude CLI version
    pub cli_version: Option<String>,
    /// Auth email / method
    pub auth_info: Option<String>,
    /// What the user needs to do if the test failed
    pub setup_hint: Option<String>,
    /// Full output for debugging
    pub detail: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SmokeTestQuery {
    /// Provider id to test. Defaults to the globally active provider when
    /// omitted so existing UI/CLI callers keep working. Per-provider Test
    /// buttons pass the explicit provider id so users can verify any
    /// credential, not just the one currently marked active.
    pub provider_id: Option<String>,
}

/// Run a smoke test to verify the selected AI CLI works in the environment
/// where agents will actually execute (host or sandbox container). If no
/// `provider_id` is supplied the globally active provider is tested.
#[utoipa::path(
    tag = "Agents",
    post,
    path = "/projects/{project_id}/agents/smoke-test",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("provider_id" = Option<String>, Query, description = "Provider id to test; defaults to the globally active provider"),
    ),
    responses(
        (status = 200, description = "Smoke test result for the AI CLI in the agent's execution environment", body = SmokeTestResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn smoke_test_agent(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<SmokeTestQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ProjectsWrite);
    project_access_guard!(auth, project_id, app_state.project_access_checker);

    // Check if sandbox is enabled globally
    let global_sandbox = {
        use sea_orm::EntityTrait;
        temps_entities::settings::Entity::find_by_id(1)
            .one(app_state.db.as_ref())
            .await
            .ok()
            .flatten()
            .and_then(|s| {
                s.data.get("agent_sandbox").cloned().and_then(|v| {
                    serde_json::from_value::<temps_config::AgentSandboxSettings>(v).ok()
                })
            })
            .unwrap_or_default()
    };

    // Resolve which provider to test. Fall back to the globally active one
    // when the caller didn't pass ?provider_id=…
    let target_provider_id = query
        .provider_id
        .unwrap_or_else(|| global_sandbox.default_provider.clone());

    // Reject unknown provider ids — matches how activate/credential endpoints
    // behave and keeps error messages precise.
    let Some(catalog_entry) = ai_cli::catalog::find_provider(&target_provider_id) else {
        return Ok(Json(SmokeTestResponse {
            passed: false,
            environment: "host".into(),
            cli_installed: false,
            cli_authenticated: false,
            cli_version: None,
            auth_info: None,
            setup_hint: Some(format!(
                "Unknown provider id '{}'. Valid ids: claude_cli, codex_cli, opencode.",
                target_provider_id
            )),
            detail: None,
        }));
    };

    // Pull the saved credential + auth flavor for this specific provider.
    // `provider_config` handles the legacy flat-field fallback for claude_cli.
    let provider_cfg = global_sandbox.provider_config(&target_provider_id);
    let auth_flavor = catalog_entry
        .flavor(&provider_cfg.auth_type)
        .unwrap_or_else(|| catalog_entry.default_flavor());

    {
        // Sandbox is the only execution mode. Test inside a sandbox container.
        let registry = app_state.executor.sandbox_registry();
        let provider = registry.provider();

        if !app_state.local_workloads {
            return Ok(Json(SmokeTestResponse {
                passed: false,
                environment: "sandbox".into(),
                cli_installed: false,
                cli_authenticated: false,
                cli_version: None,
                auth_info: None,
                setup_hint: Some(
                    AgentError::NoLocalSandboxHost {
                        operation: "Testing an AI CLI".to_string(),
                    }
                    .to_string(),
                ),
                detail: None,
            }));
        }

        if !provider.is_available().await {
            return Ok(Json(SmokeTestResponse {
                passed: false,
                environment: "sandbox".into(),
                cli_installed: false,
                cli_authenticated: false,
                cli_version: None,
                auth_info: None,
                setup_hint: Some(
                    "Docker is not available. Install Docker or disable sandbox mode.".into(),
                ),
                detail: None,
            }));
        }

        // Create a temporary sandbox for the smoke test. Use a provider-scoped
        // run id so concurrent Test clicks on different cards don't collide on
        // the same sandbox.
        let test_run_id: i32 = match target_provider_id.as_str() {
            "claude_cli" => 99_999,
            "codex_cli" => 99_998,
            "opencode" => 99_997,
            _ => 99_996,
        };
        let work_dir =
            std::env::temp_dir().join(format!("agent-smoke-test-{}", target_provider_id));
        let _ = tokio::fs::create_dir_all(&work_dir).await;

        // Inject the saved credential for *this* provider (not the active one)
        // so the smoke test reflects the real auth state of whichever card
        // the user clicked Test on. For `ApiKey` flavors we set the catalog's
        // env var directly; for OAuth/ConfigFile flavors we fall back to the
        // legacy Claude `CLAUDE_CODE_OAUTH_TOKEN` path for claude_cli (older
        // sandboxes still read it) and leave other file-based flavors to the
        // seed-path logic the real session uses. The smoke test's CLI binary
        // will then be able to find its credentials on disk (via the sandbox
        // image's baked-in seed) or via the env var we just set.
        let mut test_env = std::collections::HashMap::new();
        if let Some(ref encrypted) = provider_cfg.credentials_encrypted {
            if let Ok(plain) = app_state.encryption_service.decrypt_string(encrypted) {
                use ai_cli::catalog::CredentialFormat;
                match auth_flavor.format {
                    CredentialFormat::ApiKey if !auth_flavor.env_var.is_empty() => {
                        test_env.insert(auth_flavor.env_var.to_string(), plain);
                    }
                    CredentialFormat::OauthToken if target_provider_id == "claude_cli" => {
                        // Legacy env var still recognized by the Claude CLI. A
                        // console sign-in is stored as a snapshot, so resolve
                        // it to the bearer rather than exporting the JSON.
                        match crate::ai_cli::credential_snapshot::resolve_claude_oauth(
                            &plain,
                            std::time::Duration::from_secs(300),
                        )
                        .await
                        {
                            Ok(resolved) => {
                                test_env.insert(
                                    "CLAUDE_CODE_OAUTH_TOKEN".to_string(),
                                    resolved.access_token,
                                );
                            }
                            Err(error) => {
                                // Leave the variable unset so the check reports
                                // "not authenticated" instead of exporting JSON.
                                tracing::warn!(
                                    provider_id = %target_provider_id,
                                    %error,
                                    "saved Claude sign-in could not be resolved for the smoke test"
                                );
                            }
                        }
                    }
                    _ => {
                        // ConfigFile flavors (opencode, codex subscription): the
                        // sandbox image's seed path is what the CLI reads — we
                        // can't materialize that here without the full session
                        // manager. The CLI's auth check will therefore report
                        // "not authenticated" even if the credential is saved.
                        // The setup hint below tells the user to run an actual
                        // session to verify file-based flavors.
                    }
                }
            }
        }

        // Same image the real runs and the status check use — an unqualified
        // `temps-sandbox-<runtime>:latest` resolves to Docker Hub and 404s.
        let image = crate::sandbox::docker::image_name_for_runtime(&global_sandbox.runtime);
        let sandbox_config = crate::sandbox::SandboxCreateConfig {
            node_id: None,
            run_id: test_run_id,
            owner_user_id: Some(auth.user_id()),
            container_name_override: None,
            host_work_dir: work_dir.clone(),
            workspace_volume: None,
            image: Some(image),
            cpu_limit: Some(1.0),
            memory_limit_mb: Some(512),
            pids_limit: None,
            disk_size_mb: None,
            allow_docker: false,
            // Use the default egress-filtered bridge network (same as production
            // sandboxes).  The old "host" override was a security hole: it gave
            // the smoke-test container unrestricted access to all host-network
            // services including localhost:8080 (control plane), the DB port,
            // and cloud-metadata endpoints.  Control-plane connectivity checks
            // must be done from outside the container by polling agent_run
            // status from the test harness, not from inside via localhost.
            egress_policy: Default::default(),
            network_mode: None,
            env_vars: test_env,
            idle_timeout: std::time::Duration::from_secs(60),
            backend: None,
        };

        let _handle = match registry.get_or_create(sandbox_config).await {
            Ok(h) => h,
            Err(e) => {
                return Ok(Json(SmokeTestResponse {
                    passed: false,
                    environment: "sandbox".into(),
                    cli_installed: false,
                    cli_authenticated: false,
                    cli_version: None,
                    auth_info: None,
                    setup_hint: Some(format!(
                        "Failed to create sandbox: {}. Try rebuilding the image.",
                        e
                    )),
                    detail: None,
                }));
            }
        };

        // Run a provider-appropriate auth check inside the sandbox. Each CLI
        // has a different command — claude has `claude auth status --json`,
        // codex has `codex auth status`, opencode has `opencode auth list`.
        let check_cmd: Vec<String> = match target_provider_id.as_str() {
            "claude_cli" => vec!["claude".into(), "auth".into(), "status".into()],
            "codex_cli" => vec!["codex".into(), "--version".into()],
            "opencode" => vec!["opencode".into(), "--version".into()],
            _ => vec!["true".into()],
        };
        let result = registry
            .exec(
                test_run_id,
                check_cmd,
                std::collections::HashMap::new(),
                None,
            )
            .await;

        // Clean up
        let _ = registry.release(test_run_id).await;
        let _ = tokio::fs::remove_dir_all(&work_dir).await;

        match result {
            Ok(exec_result) => {
                let output = exec_result.stdout.trim().to_string();
                let cli_installed = exec_result.exit_code != 127; // 127 = command not found

                // Only Claude's `auth status --json` response is rich enough to
                // parse. For the other providers the --version call just tells
                // us the CLI is present; we infer "authenticated" from the saved
                // credential existing (the session manager will seed it at run
                // time).
                let (authenticated, version, auth_info) = if target_provider_id == "claude_cli" {
                    parse_auth_status(&output)
                } else {
                    (
                        provider_cfg.credentials_encrypted.is_some(),
                        Some(output.lines().next().unwrap_or("").trim().to_string())
                            .filter(|s| !s.is_empty()),
                        None,
                    )
                };

                let setup_hint = if !cli_installed {
                    Some(format!(
                        "{} CLI is not installed in the sandbox. Rebuild the sandbox image to pick up the latest provider bundle.",
                        catalog_entry.name
                    ))
                } else if !authenticated {
                    Some(format!(
                        "{} credential isn't saved. Paste your credential above and hit Save.",
                        catalog_entry.name
                    ))
                } else {
                    None
                };

                Ok(Json(SmokeTestResponse {
                    passed: cli_installed && authenticated,
                    environment: "sandbox".into(),
                    cli_installed,
                    cli_authenticated: authenticated,
                    cli_version: version,
                    auth_info,
                    setup_hint,
                    detail: Some(output),
                }))
            }
            Err(e) => Ok(Json(SmokeTestResponse {
                passed: false,
                environment: "sandbox".into(),
                cli_installed: false,
                cli_authenticated: false,
                cli_version: None,
                auth_info: None,
                setup_hint: Some(format!("Smoke test failed: {}", e)),
                detail: None,
            })),
        }
    }
}

fn parse_auth_status(output: &str) -> (bool, Option<String>, Option<String>) {
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(output) {
        let authenticated = json
            .get("loggedIn")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let email = json.get("email").and_then(|v| v.as_str()).map(String::from);
        let version = json
            .get("version")
            .and_then(|v| v.as_str())
            .map(String::from);
        (authenticated, version, email)
    } else {
        // Fallback: check for "Logged in" in plain text
        let authenticated = output.contains("Logged in") || output.contains("loggedIn");
        (authenticated, None, None)
    }
}

// ── Agent Token ──────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize, ToSchema)]
pub struct SaveAgentTokenRequest {
    /// The OAuth token from `claude setup-token` or an API key.
    /// Will be encrypted before storage.
    pub token: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SaveAgentTokenResponse {
    pub saved: bool,
}

async fn invalidate_legacy_agent_token_caches(
    platform_config_service: &temps_config::ConfigService,
    ai_service: Option<&Arc<dyn temps_ai::AiService>>,
) {
    platform_config_service.invalidate_settings_cache().await;
    if let Some(ai_service) = ai_service {
        ai_service
            .invalidate_capabilities_for(Some("claude_cli"))
            .await;
    }
}

/// Save an encrypted AI provider token for use in sandbox containers.
#[utoipa::path(
    tag = "Agents",
    post,
    path = "/settings/agent-token",
    request_body = SaveAgentTokenRequest,
    responses(
        (status = 200, description = "Token encrypted and persisted", body = SaveAgentTokenResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Encryption or database error"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn save_agent_token(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<SaveAgentTokenRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);

    run_to_completion("save the Claude CLI agent token", async move {
        store_agent_token(
            app_state.encryption_service.as_ref(),
            app_state.platform_config_service.as_ref(),
            app_state.ai_service.as_ref(),
            app_state.audit_service.as_ref(),
            &auth,
            &metadata,
            &request.token,
        )
        .await
    })
    .await?;

    Ok(Json(SaveAgentTokenResponse { saved: true }))
}

/// Store the Claude CLI token, stop using the old one, and record who
/// replaced it.
async fn store_agent_token(
    encryption_service: &temps_core::EncryptionService,
    platform_config_service: &temps_config::ConfigService,
    ai_service: Option<&Arc<dyn temps_ai::AiService>>,
    audit_service: &dyn temps_core::AuditLogger,
    auth: &temps_authz::AuthContext,
    metadata: &RequestMetadata,
    token: &str,
) -> Result<(), Problem> {
    let encrypted = encryption_service
        .encrypt_string_in("settings.data/agent_sandbox", token)
        .map_err(|e| {
            Problem::from(AgentError::EncryptionError {
                message: format!("Failed to encrypt token: {}", e),
            })
        })?;
    platform_config_service
        .set_legacy_agent_token(encrypted)
        .await
        .map_err(super::ai_providers::provider_credential_persist_problem)?;
    // Legacy settings still feed `provider_config("claude_cli")`. Make this
    // writer the same hard freshness boundary as the provider-specific route
    // so the next turn cannot reuse the old decrypted token or model catalog.
    // Before the record: a slow audit store must not keep the old token in use.
    invalidate_legacy_agent_token_caches(platform_config_service, ai_service).await;
    super::ai_providers::write_provider_credential_audit(
        audit_service,
        auth,
        metadata,
        "claude_cli",
        "agent_token",
        "manual",
    )
    .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{invalidate_legacy_agent_token_caches, webhook_token_matches};
    use crate::services::config_service::stored_webhook_token;
    use async_trait::async_trait;
    use futures::stream;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use temps_ai::{AiError, AiRequest, AiResponse, AiService, ChatTurnRequest, TokenStream};
    use temps_config::AppSettings;
    use temps_config::ServerConfig;

    struct InvalidationTrackingAiService {
        invalidated: Arc<AtomicBool>,
    }

    #[async_trait]
    impl AiService for InvalidationTrackingAiService {
        async fn is_available(&self) -> bool {
            false
        }

        async fn invalidate_capabilities_for(&self, provider: Option<&str>) {
            assert_eq!(provider, Some("claude_cli"));
            self.invalidated.store(true, Ordering::SeqCst);
        }

        async fn complete(&self, _request: AiRequest) -> Result<AiResponse, AiError> {
            Err(AiError::NotAvailable)
        }

        async fn chat_stream(&self, _request: ChatTurnRequest) -> Result<TokenStream, AiError> {
            Ok(Box::pin(stream::empty()))
        }
    }

    fn settings_row(default_provider: &str) -> temps_entities::settings::Model {
        let mut settings = AppSettings::default();
        settings.agent_sandbox.default_provider = default_provider.to_string();
        temps_entities::settings::Model {
            id: 1,
            data: settings.to_json(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn test_server_config() -> Arc<ServerConfig> {
        Arc::new(
            ServerConfig::new(
                "127.0.0.1:3000".to_string(),
                "postgresql://test".to_string(),
                None,
                Some("127.0.0.1:8000".to_string()),
            )
            .expect("valid test server config"),
        )
    }

    #[tokio::test]
    async fn legacy_token_change_invalidates_settings_and_model_caches() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([
                    [settings_row("old-provider")],
                    [settings_row("new-provider")],
                ])
                .into_connection(),
        );
        let config_service = temps_config::ConfigService::new(test_server_config(), db.clone());
        let cached = config_service
            .get_settings()
            .await
            .expect("prime settings cache");
        assert_eq!(cached.agent_sandbox.default_provider, "old-provider");

        let invalidated = Arc::new(AtomicBool::new(false));
        let ai_service: Arc<dyn AiService> = Arc::new(InvalidationTrackingAiService {
            invalidated: invalidated.clone(),
        });
        invalidate_legacy_agent_token_caches(&config_service, Some(&ai_service)).await;

        assert!(invalidated.load(Ordering::SeqCst));
        let refreshed = config_service
            .get_settings()
            .await
            .expect("settings cache was invalidated");
        assert_eq!(refreshed.agent_sandbox.default_provider, "new-provider");
    }

    /// Keeps what was audited, then fails when `broken`. A record must find
    /// the old token already `invalidated`.
    struct RecordingAudit {
        invalidated: Arc<AtomicBool>,
        records: std::sync::Mutex<Vec<(String, String)>>,
        broken: bool,
    }

    #[async_trait]
    impl temps_core::AuditLogger for RecordingAudit {
        async fn create_audit_log(
            &self,
            operation: &dyn temps_core::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            assert!(self.invalidated.load(Ordering::SeqCst));
            self.records
                .lock()
                .unwrap()
                .push((operation.operation_type(), operation.serialize()?));
            if self.broken {
                return Err(temps_core::AuditError::write(
                    operation.operation_type(),
                    "the audit store is down",
                ));
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn saving_the_agent_token_is_audited_without_the_token() {
        let now = chrono::Utc::now();
        let auth = temps_authz::AuthContext::new_session(
            temps_entities::users::Model {
                id: 42,
                name: "Example user".to_string(),
                email: "agent-token@example.test".to_string(),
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
            },
            temps_authz::Role::Admin,
        );
        let metadata = temps_core::RequestMetadata {
            ip_address: "198.51.100.4".to_string(),
            user_agent: "test".to_string(),
            headers: Default::default(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "http://localhost".to_string(),
            scheme: "http".to_string(),
            host: "localhost".to_string(),
            is_secure: false,
        };
        for broken in [false, true] {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[settings_row("claude_cli")], [settings_row("claude_cli")]])
                .into_connection();
            let invalidated = Arc::new(AtomicBool::new(false));
            let ai_service: Arc<dyn AiService> = Arc::new(InvalidationTrackingAiService {
                invalidated: invalidated.clone(),
            });
            let audit = RecordingAudit {
                invalidated,
                records: Default::default(),
                broken,
            };
            let db = Arc::new(db);
            super::store_agent_token(
                &temps_core::EncryptionService::new_from_password("agent-token-test"),
                &temps_config::ConfigService::new(test_server_config(), db),
                Some(&ai_service),
                &audit,
                &auth,
                &metadata,
                "fixture-agent-token",
            )
            .await
            .expect("the token is saved whether or not it could be audited");

            let records = audit.records.lock().unwrap();
            let [(operation, body)] = records.as_slice() else {
                panic!("expected one record, got {records:?}");
            };
            assert_eq!(operation, "AI_PROVIDER_CREDENTIAL_SAVED");
            assert!(!body.contains("fixture-agent-token"), "{body}");
            let recorded: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(recorded["context"]["user_id"], 42);
            assert_eq!(recorded["context"]["ip_address"], "198.51.100.4");
            assert_eq!(recorded["provider_id"], "claude_cli");
            assert_eq!(recorded["auth_type"], "agent_token");
        }
    }

    /// The column holds a digest, so the token the caller was handed still
    /// opens the webhook and what the column holds does not.
    #[test]
    fn only_the_minted_token_opens_the_webhook() {
        let token = "d2f0ba2c2a0e4a2f8f1c3b4a5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f80";
        let stored = stored_webhook_token(token);

        assert!(webhook_token_matches(token, &stored));

        // Whoever read the column -- a dump, a backup, a replica -- holds
        // the digest, and presenting it authenticates nothing.
        assert!(!webhook_token_matches(&stored, &stored));

        for wrong in [
            "",
            "not-the-token",
            &token[..token.len() - 1],
            &token.to_uppercase(),
        ] {
            assert!(!webhook_token_matches(wrong, &stored), "{wrong}");
        }
    }

    /// A token minted for one agent must not open another's webhook.
    #[test]
    fn a_token_does_not_open_another_agents_webhook() {
        let stored_for_a = stored_webhook_token("agent-a-token");
        assert!(!webhook_token_matches("agent-b-token", &stored_for_a));
    }
}

// `list_available_models` was retired in favour of the per-provider
// `models` field on the `/settings/ai-providers` catalog response. Each
// provider declares its own valid model ids in `ai_cli::catalog`, which
// keeps Claude/Codex/OpenCode from sharing one global list (and from
// shelling out to a host-side `opencode` binary that often isn't there).
