// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Anthropic-native endpoints: `POST /ai/v1/messages` and
//! `POST /ai/v1/messages/count_tokens`.
//!
//! Point an Anthropic SDK or Claude Code at `{temps}/api/ai`
//! (`ANTHROPIC_BASE_URL`) with a Temps API key or deployment token as its key,
//! sent as `x-api-key` or `Authorization: Bearer`, and these behave like
//! Anthropic's own endpoints with the gateway's attribution, rate limits and
//! budgets. Anthropic's replies, its errors included, are forwarded unchanged;
//! errors raised by the gateway itself use Anthropic's error shape, so the
//! SDKs read them as they read Anthropic's.

use std::sync::Arc;
use std::time::Instant;

use axum::{
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use temps_authz::{permission_guard, AuthContext, RequireAuth};
use temps_core::problemdetails::Problem;
use tracing::{error, info};
use utoipa::OpenApi;

use super::sse_usage::UsageKind;
use crate::anthropic_types::*;
use crate::error::AiGatewayError;
use crate::handlers::gateway::{
    credential_type_str, enforce_rate_limit, error_parts, extract_ai_context, extract_byok,
    log_failed_request, record_usage, reject_deployment_token_base_url,
    reserve_sized_project_budget, wrap_stream_with_usage_estimate, FailedRequest, UsageEntry,
};
use crate::handlers::types::AiGatewayAppState;
use crate::providers::anthropic_native::ReplyHeaders;
use crate::providers::openai_native::UpstreamReply;
use crate::services::anthropic_messages::{
    anthropic_headers, MessagesOutcome, MessagesRequest, MAX_MESSAGES_BODY_BYTES,
};
use crate::services::budget_reservation::{BudgetReservation, ExpectedTokens};
use crate::services::gateway_service::{ByokOverride, CredentialType};
use crate::services::usage_service::AiRequestContext;
use crate::types::PromptTokensDetails;

#[derive(OpenApi)]
#[openapi(
    paths(create_message, count_tokens),
    components(schemas(
        AnthropicMessagesRequest,
        AnthropicCountTokensRequest,
        AnthropicMessage,
        AnthropicMessageUsage,
        AnthropicStreamEvent,
        AnthropicTokenCount,
        AnthropicErrorResponse,
        AnthropicError,
        AnthropicAccessError,
    )),
    tags(
        (name = "AI Gateway", description = "OpenAI-compatible chat, embeddings, and model endpoints")
    )
)]
pub struct AiGatewayAnthropicApiDoc;

pub fn configure_anthropic_routes() -> Router<Arc<AiGatewayAppState>> {
    Router::new()
        .route(
            "/ai/v1/messages",
            post(create_message).layer(DefaultBodyLimit::max(MAX_MESSAGES_BODY_BYTES)),
        )
        .route(
            "/ai/v1/messages/count_tokens",
            post(count_tokens).layer(DefaultBodyLimit::max(MAX_MESSAGES_BODY_BYTES)),
        )
}

// ============================================================================
// Errors
// ============================================================================

/// A gateway error in Anthropic's shape, with the status (and `retry-after`)
/// the OpenAI-compatible routes answer it with.
fn anthropic_error(error: AiGatewayError) -> Response {
    let (status, headers, body) = error_parts(error);
    let body = AnthropicErrorResponse {
        r#type: "error".to_string(),
        error: AnthropicError {
            r#type: anthropic_error_type(status).to_string(),
            message: body.error.message,
        },
    };
    (status, headers, Json(body)).into_response()
}

/// Anthropic's error type for a status, which its SDKs map to exceptions.
fn anthropic_error_type(status: StatusCode) -> &'static str {
    match status.as_u16() {
        400 | 409 | 422 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        504 => "timeout_error",
        529 => "overloaded_error",
        _ => "api_error",
    }
}

// ============================================================================
// Shared prelude and replies
// ============================================================================

/// Read the request and the caller's BYOK headers, refusing a provider URL
/// override from a deployment token.
fn prepare(
    auth: &AuthContext,
    headers: &HeaderMap,
    body: Bytes,
) -> Result<(MessagesRequest, ByokOverride), AiGatewayError> {
    let request = MessagesRequest::parse(body, anthropic_headers(headers)?)?;
    let byok = extract_byok(headers);
    if let Some(error) = reject_deployment_token_base_url(auth, &byok) {
        return Err(error);
    }
    Ok((request, byok))
}

/// Refuse a request that runs a model the project's allowed models leave out:
/// its own, or any it names (an advisor, fallbacks), whoever's key pays.
async fn check_model_policy(
    app_state: &AiGatewayAppState,
    auth: &AuthContext,
    request: &MessagesRequest,
) -> Result<(), AiGatewayError> {
    let named = request.named_models()?;
    app_state
        .provider_model_service
        .ensure_models_allowed(auth.project_id(), &named.models, named.unnamed)
        .await
}

/// Forward a complete provider reply: its status and bytes, as JSON that is
/// never sniffed or cached, with the reply headers the SDKs read.
///
/// Anthropic refusing the shared key's credentials (401 or 403) is the
/// exception: its body could echo the operator's key, so the caller gets the
/// gateway's fixed message instead, as on the other routes.
fn reply_response(
    reply: UpstreamReply,
    forwarded: ReplyHeaders,
    model: &str,
    provider_id: &'static str,
    credential_type: CredentialType,
) -> Response {
    let upstream = reply.status.as_u16();
    if credential_type == CredentialType::System && matches!(upstream, 401 | 403) {
        return anthropic_error(AiGatewayError::UpstreamError {
            model: model.to_string(),
            status: upstream,
            message: String::new(),
        });
    }
    let status = StatusCode::from_u16(reply.status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut builder = Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .header("x-content-type-options", "nosniff")
        .header("cache-control", "no-store")
        .header("x-temps-provider", provider_id)
        .header(
            "x-temps-credential-type",
            credential_type_str(credential_type),
        );
    for (name, value) in forwarded {
        builder = builder.header(name, value);
    }
    match builder.body(Body::from(reply.body)) {
        Ok(response) => response,
        Err(build_error) => {
            error!(error = %build_error, "Failed to build forwarded Anthropic response");
            anthropic_error(AiGatewayError::Internal {
                message: "Failed to build forwarded provider response".to_string(),
            })
        }
    }
}

// ============================================================================
// Handlers
// ============================================================================

#[utoipa::path(
    tag = "AI Gateway",
    post,
    path = "/ai/v1/messages",
    request_body = AnthropicMessagesRequest,
    params(
        ("anthropic-version" = Option<String>, Header, description = "Anthropic API version, forwarded. Defaults to 2023-06-01."),
        ("anthropic-beta" = Option<String>, Header, description = "Comma-separated Anthropic betas, forwarded."),
        ("x-api-key" = Option<String>, Header, description = "A Temps API key or deployment token, as Anthropic's SDKs send their key. `Authorization: Bearer` works too.")
    ),
    responses(
        (status = 200, description = "A message when stream is false; Anthropic's server-sent events when stream is true", content((AnthropicMessage = "application/json"), (AnthropicStreamEvent = "text/event-stream"))),
        (status = 400, description = "Invalid request, or the model is not served by Anthropic", body = AnthropicErrorResponse),
        (status = 401, description = "No valid Temps credential, answered as RFC 7807 Problem Details before the request is read; or Anthropic refused a caller's own key, forwarded in Anthropic's error shape", content((AnthropicAccessError = "application/problem+json"), (AnthropicAccessError = "application/json"))),
        (status = 403, description = "Missing ai_gateway:execute, answered as RFC 7807 Problem Details; or the model policy does not allow a model the request names, or Anthropic refused a caller's own key, in Anthropic's error shape", content((AnthropicAccessError = "application/problem+json"), (AnthropicAccessError = "application/json"))),
        (status = 404, description = "Model or provider not configured", body = AnthropicErrorResponse),
        (status = 413, description = "Request body larger than 32 MiB"),
        (status = 429, description = "Project rate limit or budget reached, or Anthropic rate limited the request", body = AnthropicErrorResponse),
        (status = 500, description = "Internal error", body = AnthropicErrorResponse),
        (status = 502, description = "Anthropic refused the shared key's credentials, or could not be reached", body = AnthropicErrorResponse),
        (status = 503, description = "On the shared key, the project's limits could not be read, or (with a monthly budget) usage of its earlier paid requests waits to be written; retry after Retry-After", body = AnthropicErrorResponse),
        (status = 529, description = "Anthropic is overloaded", body = AnthropicErrorResponse)
    ),
    security(("bearer_auth" = []))
)]
async fn create_message(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AiGatewayAppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, Problem> {
    permission_guard!(auth, AiGatewayExecute);

    let (request, byok) = match prepare(&auth, &headers, body) {
        Ok(prepared) => prepared,
        Err(error) => return Ok(anthropic_error(error)),
    };
    // Sized from the body only when a budget applies, by reading its bytes:
    // a large body is never built into a tree. It was parsed as JSON above,
    // so the fallback is not expected; it holds the most a request may.
    let reservation =
        match reserve_sized_project_budget(&app_state, &auth, &byok, &request.model, || {
            ExpectedTokens::of_json(&request.body, true).unwrap_or(ExpectedTokens::LARGEST)
        })
        .await
        {
            Ok(reservation) => reservation,
            Err(limit_error) => return Ok(anthropic_error(limit_error)),
        };
    // After the limits, so a refused caller costs no policy lookup; a refusal
    // here drops the hold.
    if let Err(error) = check_model_policy(&app_state, &auth, &request).await {
        return Ok(anthropic_error(error));
    }
    let call = MessageCall {
        app_state,
        request,
        byok,
        reservation,
        ai_context: extract_ai_context(&headers).attributed_to(&auth),
        user_id: auth.user_id_opt(),
    };
    // Sent from a task of its own: a caller that disconnects drops this
    // handler, but Anthropic still bills the reply, so it is read, recorded
    // and settled against the budget all the same.
    match tokio::spawn(call.send()).await {
        Ok(response) => Ok(response),
        Err(join_error) => {
            error!(error = %join_error, "AI gateway Anthropic Messages task failed");
            Ok(anthropic_error(AiGatewayError::Internal {
                message: "The Messages request failed unexpectedly".to_string(),
            }))
        }
    }
}

/// A Messages request admitted by the handler, with all it needs to be sent,
/// recorded and settled without the handler.
struct MessageCall {
    app_state: Arc<AiGatewayAppState>,
    request: MessagesRequest,
    byok: ByokOverride,
    reservation: Option<BudgetReservation>,
    ai_context: AiRequestContext,
    user_id: Option<i32>,
}

impl MessageCall {
    async fn send(self) -> Response {
        let MessageCall {
            app_state,
            request,
            byok,
            reservation,
            ai_context,
            user_id,
        } = self;
        let start = Instant::now();
        let model = request.model.clone();

        let (outcome, served_by) = match app_state
            .anthropic_messages_service
            .create_message(&request, &byok)
            .await
        {
            Ok(result) => result,
            Err(call_error) => {
                error!(model, error = %call_error, "AI gateway Anthropic Messages request failed");
                log_failed_request(
                    &app_state,
                    FailedRequest {
                        user_id,
                        model: &model,
                        byok: &byok,
                        start,
                        is_streaming: request.stream,
                        ai_context: &ai_context,
                    },
                    &call_error,
                );
                return anthropic_error(call_error);
            }
        };
        let credential_type = served_by.credential_type;
        let provider_id = served_by.provider_id;
        let is_byok = credential_type == CredentialType::Byok;

        app_state.telemetry.report_once(
            "ai_gateway_first_request",
            temps_core::telemetry::TelemetryEvent::new(
                temps_core::telemetry::TelemetryEventKind::AiGatewayFirstRequest,
            )
            .with("provider", provider_id),
        );

        match outcome {
            MessagesOutcome::Reply {
                reply,
                headers: forwarded,
                usage,
            } => {
                let latency_ms = start.elapsed().as_millis() as i32;
                // A reply with no usage still happened: it's logged with zero
                // tokens, never an estimate.
                let (input_tokens, output_tokens, cache) =
                    usage.map_or((0, 0, PromptTokensDetails::default()), |usage| {
                        (
                            usage.prompt_tokens,
                            usage.completion_tokens,
                            usage.prompt_tokens_details.unwrap_or_default(),
                        )
                    });
                let status = reply.status.as_u16();
                tokio::spawn({
                    let usage_service = app_state.usage_service.clone();
                    let entry = UsageEntry {
                        user_id,
                        provider: provider_id.to_string(),
                        model: model.clone(),
                        input_tokens,
                        output_tokens,
                        latency_ms,
                        status: status as i16,
                        // A streamed request Anthropic refused with an HTTP
                        // error was still asked for as a stream.
                        is_streaming: request.stream,
                        is_byok,
                        cache,
                        ai_context,
                    };
                    async move { record_usage(&usage_service, reservation, entry).await }
                });
                info!(
                    model,
                    user_id = ?user_id,
                    status,
                    latency_ms,
                    credential_type = credential_type_str(credential_type),
                    "AI gateway Anthropic Messages request completed"
                );
                reply_response(reply, forwarded, &model, provider_id, credential_type)
            }
            MessagesOutcome::Stream {
                stream,
                headers: forwarded,
            } => {
                info!(
                    model,
                    user_id = ?user_id,
                    streaming = true,
                    credential_type = credential_type_str(credential_type),
                    "AI gateway Anthropic Messages streaming request started"
                );
                // Anthropic bills the prompt of a request it accepted, even
                // when the caller leaves before `message_start` reports it.
                let prompt_estimate =
                    ExpectedTokens::of_json(&request.body, false).map(|expected| expected.input);
                let wrapped = wrap_stream_with_usage_estimate(
                    stream,
                    app_state.usage_service.clone(),
                    user_id,
                    provider_id.to_string(),
                    model,
                    start,
                    is_byok,
                    ai_context,
                    UsageKind::AnthropicMessages,
                    reservation,
                    prompt_estimate,
                );
                let mut builder = Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .header("cache-control", "no-store")
                    .header("x-content-type-options", "nosniff")
                    .header("x-temps-provider", provider_id)
                    .header(
                        "x-temps-credential-type",
                        credential_type_str(credential_type),
                    );
                for (name, value) in forwarded {
                    builder = builder.header(name, value);
                }
                match builder.body(Body::from_stream(wrapped)) {
                    Ok(response) => response,
                    Err(build_error) => {
                        error!(error = %build_error, "Failed to build Anthropic streaming response");
                        anthropic_error(AiGatewayError::Internal {
                            message: "Failed to build streaming response".to_string(),
                        })
                    }
                }
            }
        }
    }
}

#[utoipa::path(
    tag = "AI Gateway",
    post,
    path = "/ai/v1/messages/count_tokens",
    request_body = AnthropicCountTokensRequest,
    params(
        ("anthropic-version" = Option<String>, Header, description = "Anthropic API version, forwarded. Defaults to 2023-06-01."),
        ("anthropic-beta" = Option<String>, Header, description = "Comma-separated Anthropic betas, forwarded."),
        ("x-api-key" = Option<String>, Header, description = "A Temps API key or deployment token, as Anthropic's SDKs send their key. `Authorization: Bearer` works too.")
    ),
    responses(
        (status = 200, description = "Input tokens the request would use", body = AnthropicTokenCount),
        (status = 400, description = "Invalid request, or the model is not served by Anthropic", body = AnthropicErrorResponse),
        (status = 401, description = "No valid Temps credential, answered as RFC 7807 Problem Details before the request is read; or Anthropic refused a caller's own key, forwarded in Anthropic's error shape", content((AnthropicAccessError = "application/problem+json"), (AnthropicAccessError = "application/json"))),
        (status = 403, description = "Missing ai_gateway:execute, answered as RFC 7807 Problem Details; or the model policy does not allow a model the request names, or Anthropic refused a caller's own key, in Anthropic's error shape", content((AnthropicAccessError = "application/problem+json"), (AnthropicAccessError = "application/json"))),
        (status = 404, description = "Model or provider not configured", body = AnthropicErrorResponse),
        (status = 413, description = "Request body larger than 32 MiB"),
        (status = 429, description = "Project rate limit reached (a spent budget does not refuse a count)", body = AnthropicErrorResponse),
        (status = 500, description = "Internal error", body = AnthropicErrorResponse),
        (status = 502, description = "Anthropic refused the shared key's credentials, or could not be reached", body = AnthropicErrorResponse)
    ),
    security(("bearer_auth" = []))
)]
async fn count_tokens(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AiGatewayAppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, Problem> {
    permission_guard!(auth, AiGatewayExecute);

    let (request, byok) = match prepare(&auth, &headers, body) {
        Ok(prepared) => prepared,
        Err(error) => return Ok(anthropic_error(error)),
    };
    // Counting is free: it counts toward the rate limit, but a spent budget
    // does not refuse it, and it holds no budget and records no usage.
    if let Err(limit_error) = enforce_rate_limit(&app_state, &auth).await {
        return Ok(anthropic_error(limit_error));
    }
    if let Err(error) = check_model_policy(&app_state, &auth, &request).await {
        return Ok(anthropic_error(error));
    }
    match app_state
        .anthropic_messages_service
        .count_tokens(&request, &byok)
        .await
    {
        Ok((reply, forwarded, served_by)) => Ok(reply_response(
            reply,
            forwarded,
            &request.model,
            served_by.provider_id,
            served_by.credential_type,
        )),
        Err(call_error) => {
            error!(model = request.model, error = %call_error, "AI gateway Anthropic token count failed");
            Ok(anthropic_error(call_error))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use axum::Extension;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_authz::permissions::Role;
    use temps_entities::deployment_tokens::DeploymentTokenPermission;
    use temps_entities::users;
    use tower::ServiceExt;

    fn admin() -> AuthContext {
        let now = chrono::Utc::now();
        AuthContext::new_session(
            users::Model {
                id: 7,
                name: "Gateway Tester".to_string(),
                email: "gateway-tester@example.com".to_string(),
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
            Role::Admin,
        )
    }

    fn token(permissions: Vec<DeploymentTokenPermission>) -> AuthContext {
        AuthContext::new_deployment_token(7, None, None, 11, "app token".to_string(), permissions)
    }

    async fn send(
        auth: Option<AuthContext>,
        path: &str,
        headers: &[(&str, &str)],
        body: impl Into<Body>,
    ) -> (StatusCode, HeaderMap, serde_json::Value) {
        // The only query expected is the project's model policy, and none is
        // set: every request here is decided before the gateway looks up a key.
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<temps_entities::ai_gateway_config::Model>::new()])
                .into_connection(),
        );
        let state =
            crate::handlers::types::test_app_state(db, Arc::new(temps_core::NoopAuditLogger));
        let (status, headers, bytes) = call(state, auth, path, headers, body).await;
        let body = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, headers, body)
    }

    /// Send one request through the routes, returning the body as sent.
    async fn call(
        state: Arc<AiGatewayAppState>,
        auth: Option<AuthContext>,
        path: &str,
        headers: &[(&str, &str)],
        body: impl Into<Body>,
    ) -> (StatusCode, HeaderMap, Bytes) {
        let router = configure_anthropic_routes().with_state(state);
        let router = match auth {
            Some(auth) => router.layer(Extension(auth)),
            None => router,
        };
        let mut request = Request::builder().method("POST").uri(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = router
            .oneshot(request.body(body.into()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, headers, bytes)
    }

    fn assert_anthropic_error(body: &serde_json::Value, error_type: &str, contains: &str) {
        assert_eq!(body["type"], "error", "{body}");
        assert_eq!(body["error"]["type"], error_type, "{body}");
        let message = body["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains(contains), "{message}");
    }

    const CLAUDE: &str = r#"{"model":"claude-opus-5-5","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#;

    #[tokio::test]
    async fn both_routes_need_a_credential() {
        for path in ["/ai/v1/messages", "/ai/v1/messages/count_tokens"] {
            let (status, _, _) = send(None, path, &[], CLAUDE).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        }
    }

    #[tokio::test]
    async fn a_deployment_token_without_gateway_access_is_forbidden() {
        for path in ["/ai/v1/messages", "/ai/v1/messages/count_tokens"] {
            let (status, headers, body) = send(
                Some(token(vec![DeploymentTokenPermission::AnalyticsRead])),
                path,
                &[],
                CLAUDE,
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
            // The permission guard answers as the rest of the API does, which
            // is what the docs and the OpenAPI document say.
            assert_eq!(
                headers["content-type"], "application/problem+json",
                "{path}"
            );
            assert!(body["title"].is_string(), "{body}");
        }
    }

    #[test]
    fn auth_and_permission_failures_are_documented_in_both_of_their_shapes() {
        // Temps refusing the credential or permission answers with Problem
        // Details; the model policy, or Anthropic refusing a caller's own
        // key, in Anthropic's shape. Clients must be told it is either.
        let document = serde_json::to_value(AiGatewayAnthropicApiDoc::openapi()).unwrap();
        for path in ["/ai/v1/messages", "/ai/v1/messages/count_tokens"] {
            let responses = &document["paths"][path]["post"]["responses"];
            for status in ["401", "403"] {
                for media_type in ["application/problem+json", "application/json"] {
                    assert_eq!(
                        responses[status]["content"][media_type]["schema"]["$ref"],
                        "#/components/schemas/AnthropicAccessError",
                        "{path} {status} {media_type}"
                    );
                }
            }
            assert!(responses["502"].is_object(), "{path}");
        }
        let shapes: Vec<&str> = document["components"]["schemas"]["AnthropicAccessError"]["oneOf"]
            .as_array()
            .expect("a oneOf of the two shapes")
            .iter()
            .filter_map(|shape| shape["$ref"].as_str())
            .collect();
        assert_eq!(
            shapes,
            [
                "#/components/schemas/AnthropicErrorResponse",
                "#/components/schemas/ProblemDetails"
            ]
        );
        assert!(document["components"]["schemas"]["ProblemDetails"].is_object());
    }

    #[tokio::test]
    async fn an_invalid_body_is_an_anthropic_invalid_request_error() {
        for path in ["/ai/v1/messages", "/ai/v1/messages/count_tokens"] {
            let (status, _, body) = send(Some(admin()), path, &[], r#"{"max_tokens":16}"#).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
            assert_anthropic_error(&body, "invalid_request_error", "missing field `model`");
        }
    }

    #[tokio::test]
    async fn an_invalid_beta_header_is_refused_before_anything_is_sent() {
        let (status, _, body) = send(
            Some(admin()),
            "/ai/v1/messages",
            &[("anthropic-beta", "ok-2025-01-01, not ok")],
            CLAUDE,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_anthropic_error(&body, "invalid_request_error", "anthropic-beta");
    }

    #[tokio::test]
    async fn a_model_anthropic_does_not_serve_points_at_chat_completions() {
        for path in ["/ai/v1/messages", "/ai/v1/messages/count_tokens"] {
            let (status, _, body) = send(
                Some(admin()),
                path,
                &[("x-provider-api-key", "caller-openai-key")],
                r#"{"model":"gpt-4o","max_tokens":16,"messages":[]}"#,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
            assert_anthropic_error(
                &body,
                "invalid_request_error",
                "is only available for Anthropic models; model 'gpt-4o' is served by provider 'openai'",
            );
        }
    }

    #[tokio::test]
    async fn a_deployment_token_cannot_redirect_the_provider() {
        let (status, _, body) = send(
            Some(token(vec![DeploymentTokenPermission::AiGatewayExecute])),
            "/ai/v1/messages",
            &[
                ("x-provider-api-key", "caller-key"),
                ("x-provider-base-url", "https://elsewhere.example"),
            ],
            CLAUDE,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_anthropic_error(&body, "invalid_request_error", "X-Provider-Base-URL");
    }

    #[tokio::test]
    async fn bodies_up_to_anthropics_limit_are_read_and_larger_ones_refused() {
        // 3 MiB is over axum's 2 MiB default: the route must read it whole
        // (here, to find the model is not Anthropic's).
        let padding = "x".repeat(3 * 1024 * 1024);
        let large = format!(r#"{{"model":"gpt-4o","system":"{padding}","messages":[]}}"#);
        let (status, _, body) = send(
            Some(admin()),
            "/ai/v1/messages",
            &[("x-provider-api-key", "caller-key")],
            large,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_anthropic_error(
            &body,
            "invalid_request_error",
            "only available for Anthropic",
        );

        let too_large = vec![b' '; MAX_MESSAGES_BODY_BYTES + 1];
        let (status, _, _) = send(Some(admin()), "/ai/v1/messages", &[], too_large).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[test]
    fn gateway_errors_keep_their_status_and_retry_after_in_anthropics_shape() {
        let response = anthropic_error(AiGatewayError::RateLimited {
            project_id: 7,
            limit: 10,
            retry_after_secs: 12,
        });
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()["retry-after"], "12");

        for (status, error_type) in [
            (400, "invalid_request_error"),
            (401, "authentication_error"),
            (403, "permission_error"),
            (404, "not_found_error"),
            (409, "invalid_request_error"),
            (413, "request_too_large"),
            (429, "rate_limit_error"),
            (500, "api_error"),
            (502, "api_error"),
            (503, "api_error"),
            (504, "timeout_error"),
            (529, "overloaded_error"),
        ] {
            assert_eq!(
                anthropic_error_type(StatusCode::from_u16(status).unwrap()),
                error_type,
                "{status}"
            );
        }
    }

    #[test]
    fn openapi_registers_both_routes_and_their_wire_schemas() {
        let document = serde_json::to_value(AiGatewayAnthropicApiDoc::openapi()).unwrap();
        let ok = &document["paths"]["/ai/v1/messages"]["post"]["responses"]["200"]["content"];
        assert!(ok.get("application/json").is_some());
        assert!(ok.get("text/event-stream").is_some());
        assert!(document["paths"]["/ai/v1/messages/count_tokens"]["post"].is_object());
        for schema in [
            "AnthropicMessagesRequest",
            "AnthropicMessage",
            "AnthropicTokenCount",
            "AnthropicErrorResponse",
        ] {
            assert!(
                document["components"]["schemas"][schema].is_object(),
                "missing {schema}"
            );
        }
    }

    /// The routes end to end: a real database holds the shared Anthropic key,
    /// the project's budget and the usage rows, and a mock stands in for
    /// Anthropic. Skipped when no container runtime is available.
    mod live {
        use super::*;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
        use temps_entities::{ai_gateway_config, ai_usage_logs};
        use temps_test_utils::TestDatabase;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        use crate::services::{NewProviderKey, TrustRequest};

        /// The project [`token`] belongs to.
        const PROJECT: i32 = 7;
        const MODEL: &str = "claude-opus-5-5";

        const REPLY: &str = r#"{"id":"msg_test","type":"message","role":"assistant","model":"claude-opus-5-5","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":100,"cache_read_input_tokens":20,"cache_creation_input_tokens":5,"output_tokens":9}}"#;

        const EVENTS: &str = concat!(
            "event: message_start\n",
            r#"data: {"type":"message_start","message":{"id":"msg_test","type":"message","role":"assistant","model":"claude-opus-5-5","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":120,"cache_read_input_tokens":30,"cache_creation_input_tokens":10,"output_tokens":1}}}"#,
            "\n\n",
            "event: content_block_start\n",
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            "\n\n",
            "event: content_block_delta\n",
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}"#,
            "\n\n",
            "event: content_block_stop\n",
            r#"data: {"type":"content_block_stop","index":0}"#,
            "\n\n",
            "event: message_delta\n",
            r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":7}}"#,
            "\n\n",
            "event: message_stop\n",
            r#"data: {"type":"message_stop"}"#,
            "\n\n",
        );

        struct Live {
            _db: TestDatabase,
            state: Arc<AiGatewayAppState>,
            anthropic: MockServer,
        }

        /// A gateway whose shared Anthropic key points at a mock.
        async fn live() -> Option<Live> {
            live_at(None).await
        }

        /// A gateway whose shared Anthropic key points at `upstream`, or at
        /// the mock when there is none.
        async fn live_at(upstream: Option<&str>) -> Option<Live> {
            let db = match TestDatabase::with_migrations().await {
                Ok(db) => db,
                Err(error)
                    if temps_test_utils::is_container_runtime_unavailable(&format!(
                        "{error:#}"
                    )) =>
                {
                    println!(
                        "Skipping: no container runtime for the PostgreSQL test database: {error:#}"
                    );
                    return None;
                }
                Err(error) => panic!("test database setup failed: {error:#}"),
            };
            let state = crate::handlers::types::test_app_state(
                db.connection_arc(),
                Arc::new(temps_core::NoopAuditLogger),
            );
            let anthropic = MockServer::start().await;
            let base_url = upstream.map_or_else(|| anthropic.uri(), str::to_string);
            state
                .provider_key_service
                .create(NewProviderKey {
                    provider: "anthropic",
                    display_name: "Shared Anthropic key",
                    api_key: "operator-key",
                    base_url: Some(&base_url),
                    default_model: None,
                    // The mock listens on loopback; trust it for this key only.
                    trust: Some(TrustRequest { set_by: None }),
                    capabilities: None,
                })
                .await
                .unwrap();
            Some(Live {
                _db: db,
                state,
                anthropic,
            })
        }

        /// An Anthropic that holds every Messages request until the test
        /// opens it, so the budget tests decide when replies settle instead of
        /// racing a delay.
        struct Gate {
            url: String,
            arrived: Arc<AtomicUsize>,
            open: tokio::sync::watch::Sender<bool>,
        }

        impl Gate {
            async fn start() -> Self {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let url = format!("http://{}", listener.local_addr().unwrap());
                let arrived = Arc::new(AtomicUsize::new(0));
                let (open, opened) = tokio::sync::watch::channel(false);
                let counter = arrived.clone();
                let app = axum::Router::new().route(
                    "/v1/messages",
                    axum::routing::post(move || {
                        let counter = counter.clone();
                        let mut opened = opened.clone();
                        async move {
                            counter.fetch_add(1, Ordering::SeqCst);
                            let _ = opened.wait_for(|open| *open).await;
                            (
                                [(axum::http::header::CONTENT_TYPE, "application/json")],
                                REPLY,
                            )
                        }
                    }),
                );
                tokio::spawn(async move {
                    let _ = axum::serve(listener, app).await;
                });
                Self { url, arrived, open }
            }

            /// Requests that reached Anthropic, all still waiting.
            fn arrived(&self) -> usize {
                self.arrived.load(Ordering::SeqCst)
            }

            /// Wait until `done` holds, failing the test after ten seconds.
            async fn until(&self, what: &str, mut done: impl FnMut(&Self) -> bool) {
                for _ in 0..1_000 {
                    if done(self) {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                panic!("{what} never happened");
            }

            fn release(&self) {
                self.open.send_replace(true);
            }
        }

        impl Live {
            /// Anthropic answers every Messages request with `reply`.
            async fn answer(&self, reply: ResponseTemplate) {
                Mock::given(method("POST"))
                    .and(path("/v1/messages"))
                    .and(header("x-api-key", "operator-key"))
                    .and(header("anthropic-version", "2023-06-01"))
                    .respond_with(reply)
                    .mount(&self.anthropic)
                    .await;
            }

            async fn requests_sent(&self) -> usize {
                self.anthropic
                    .received_requests()
                    .await
                    .unwrap_or_default()
                    .len()
            }

            async fn message(
                &self,
                auth: AuthContext,
                body: &str,
            ) -> (StatusCode, HeaderMap, Bytes) {
                call(
                    self.state.clone(),
                    Some(auth),
                    "/ai/v1/messages",
                    &[("content-type", "application/json")],
                    body.to_string(),
                )
                .await
            }

            /// The project's monthly budget, in microcents.
            async fn budget(&self, microcents: i64) {
                self.configure(None, Some(microcents)).await;
            }

            /// The only models the project may use.
            async fn allow_only(&self, models: &[&str]) {
                self.configure(Some(serde_json::json!(models)), None).await;
            }

            /// The budget already spent this month, as one usage row.
            async fn spent(&self, microcents: i64) {
                ai_usage_logs::ActiveModel {
                    timestamp: Set(chrono::Utc::now()),
                    provider: Set("anthropic".to_string()),
                    model: Set("claude-sonnet-5-5".to_string()),
                    input_tokens: Set(10),
                    output_tokens: Set(10),
                    cache_read_tokens: Set(0),
                    cache_write_tokens: Set(0),
                    latency_ms: Set(10),
                    estimated_cost_microcents: Set(microcents),
                    status: Set(200),
                    is_streaming: Set(false),
                    is_byok: Set(false),
                    tags: Set(Vec::new()),
                    project_id: Set(Some(PROJECT)),
                    price_known: Set(Some(true)),
                    ..Default::default()
                }
                .insert(self.state.db.as_ref())
                .await
                .unwrap();
            }

            async fn configure(&self, allowed: Option<serde_json::Value>, budget: Option<i64>) {
                let now = chrono::Utc::now();
                ai_gateway_config::ActiveModel {
                    scope: Set(format!("project:{PROJECT}")),
                    allowed_models: Set(allowed),
                    max_requests_per_minute: Set(Some(0)),
                    max_cost_per_month_microcents: Set(budget),
                    created_at: Set(now),
                    updated_at: Set(now),
                    provider_type: Set("gateway".to_string()),
                    agent_cli_provider_id: Set(None),
                    interactive_bridge_enabled: Set(false),
                    summary_provider_id: Set(None),
                    summary_model: Set(None),
                    summary_thinking_level: Set(None),
                    ..Default::default()
                }
                .insert(self.state.db.as_ref())
                .await
                .unwrap();
            }

            /// What the gateway holds for one [`CLAUDE`] request.
            async fn estimate(&self) -> i64 {
                let expected = ExpectedTokens::of_json(CLAUDE.as_bytes(), true).unwrap();
                self.state
                    .usage_service
                    .expected_cost_microcents("anthropic", MODEL, expected.input, expected.output)
                    .await
            }

            /// The project's `(reserved, settled)` spend in the ledger.
            fn held(&self) -> (i64, i64) {
                let (_, reserved, settled) = self.state.limits_service.ledger_spend(PROJECT);
                (reserved, settled)
            }

            /// Usage rows, once `count` of them are written.
            async fn usage(&self, count: usize) -> Vec<ai_usage_logs::Model> {
                for _ in 0..100 {
                    let rows = ai_usage_logs::Entity::find()
                        .filter(ai_usage_logs::Column::Model.eq(MODEL))
                        .all(self.state.db.as_ref())
                        .await
                        .unwrap();
                    if rows.len() >= count {
                        return rows;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                panic!("{count} usage rows were never written");
            }

            /// Wait until no request holds any of the budget.
            async fn released(&self) -> (i64, i64) {
                for _ in 0..100 {
                    let held = self.held();
                    if held.0 == 0 {
                        return held;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                panic!("the budget was never released: {:?}", self.held());
            }
        }

        #[tokio::test]
        async fn a_message_is_relayed_as_anthropic_sent_it_and_its_usage_recorded() {
            let Some(live) = live().await else { return };
            live.answer(
                ResponseTemplate::new(200)
                    .insert_header("request-id", "req_test_1")
                    .set_body_raw(REPLY, "application/json"),
            )
            .await;

            let (status, headers, body) = live.message(admin(), CLAUDE).await;

            assert_eq!(status, StatusCode::OK, "{body:?}");
            assert_eq!(body, REPLY.as_bytes());
            assert_eq!(headers["request-id"], "req_test_1");
            assert_eq!(headers["x-temps-provider"], "anthropic");
            assert_eq!(headers["x-temps-credential-type"], "system");
            let sent = &live.anthropic.received_requests().await.unwrap()[0];
            assert_eq!(sent.body, CLAUDE.as_bytes());

            let row = live.usage(1).await.remove(0);
            assert_eq!(row.provider, "anthropic");
            assert_eq!(row.user_id, Some(7));
            // Input counts every prompt token; the cache split is kept.
            assert_eq!(
                (
                    row.input_tokens,
                    row.cache_read_tokens,
                    row.cache_write_tokens
                ),
                (125, 20, 5)
            );
            assert_eq!(row.output_tokens, 9);
            assert_eq!(
                (row.status, row.is_streaming, row.is_byok),
                (200, false, false)
            );
            assert!(row.estimated_cost_microcents > 0, "{row:?}");
        }

        #[tokio::test]
        async fn a_streamed_message_is_relayed_event_for_event_and_its_usage_recorded() {
            let Some(live) = live().await else { return };
            live.answer(
                ResponseTemplate::new(200)
                    .insert_header("request-id", "req_test_2")
                    .set_body_raw(EVENTS, "text/event-stream"),
            )
            .await;
            let streamed = CLAUDE.replace(r#""max_tokens":16"#, r#""max_tokens":16,"stream":true"#);

            let (status, headers, body) = live.message(admin(), &streamed).await;

            assert_eq!(status, StatusCode::OK, "{body:?}");
            assert_eq!(body, EVENTS.as_bytes());
            assert_eq!(headers["content-type"], "text/event-stream");
            assert_eq!(headers["request-id"], "req_test_2");
            assert_eq!(headers["x-temps-provider"], "anthropic");
            assert_eq!(headers["x-temps-credential-type"], "system");

            let row = live.usage(1).await.remove(0);
            assert_eq!(
                (
                    row.input_tokens,
                    row.cache_read_tokens,
                    row.cache_write_tokens
                ),
                (160, 30, 10)
            );
            assert_eq!(row.output_tokens, 7);
            assert_eq!(
                (row.status, row.is_streaming, row.is_byok),
                (200, true, false)
            );
        }

        #[tokio::test]
        async fn a_request_that_fits_the_budget_is_held_then_settled_at_its_cost() {
            let gate = Gate::start().await;
            let Some(live) = live_at(Some(&gate.url)).await else {
                return;
            };
            live.budget(1_000_000_000).await;
            let estimate = live.estimate().await;
            assert!(estimate > 0);

            let state = live.state.clone();
            let request = tokio::spawn(async move {
                call(
                    state,
                    Some(token(vec![DeploymentTokenPermission::AiGatewayExecute])),
                    "/ai/v1/messages",
                    &[],
                    CLAUDE,
                )
                .await
            });
            // While Anthropic is answering, the estimate is held.
            gate.until("the request reaching Anthropic", |gate| gate.arrived() == 1)
                .await;
            assert_eq!(live.held(), (estimate, 0));

            gate.release();
            let (status, _, body) = request.await.unwrap();
            assert_eq!(status, StatusCode::OK, "{body:?}");
            let row = live.usage(1).await.remove(0);
            assert_eq!((row.project_id, row.token_id), (Some(PROJECT), Some(11)));
            // The hold is replaced by what the reply cost.
            assert_eq!(live.released().await, (0, row.estimated_cost_microcents));
            assert_ne!(row.estimated_cost_microcents, estimate);
        }

        #[tokio::test]
        async fn a_spent_budget_refuses_the_request_before_anthropic_is_called() {
            let Some(live) = live().await else { return };
            live.budget(1_000).await;
            live.answer(ResponseTemplate::new(200).set_body_raw(REPLY, "application/json"))
                .await;
            live.spent(1_000).await;

            let (status, _, body) = live
                .message(
                    token(vec![DeploymentTokenPermission::AiGatewayExecute]),
                    CLAUDE,
                )
                .await;

            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_anthropic_error(&body, "rate_limit_error", "budget");
            assert_eq!(live.requests_sent().await, 0);
            assert_eq!(live.held(), (0, 0));
        }

        #[tokio::test]
        async fn concurrent_requests_cannot_spend_past_the_budget_together() {
            let gate = Gate::start().await;
            let Some(live) = live_at(Some(&gate.url)).await else {
                return;
            };
            // Room for two estimates and half of a third: admitting goes on
            // while anything is left, so three start and the rest are refused.
            let estimate = live.estimate().await;
            live.budget(estimate * 5 / 2).await;

            let requests: Vec<_> = (0..6)
                .map(|_| {
                    tokio::spawn(call(
                        live.state.clone(),
                        Some(token(vec![DeploymentTokenPermission::AiGatewayExecute])),
                        "/ai/v1/messages",
                        &[],
                        CLAUDE,
                    ))
                })
                .collect();
            // Every request is decided while none has settled: the admitted
            // wait at Anthropic, the refused have answered.
            gate.until("every request being admitted or refused", |gate| {
                gate.arrived() + requests.iter().filter(|r| r.is_finished()).count() == 6
            })
            .await;
            gate.release();
            let mut statuses = Vec::new();
            for request in requests {
                statuses.push(request.await.unwrap().0);
            }

            let admitted = statuses.iter().filter(|s| **s == StatusCode::OK).count();
            let refused = statuses
                .iter()
                .filter(|s| **s == StatusCode::TOO_MANY_REQUESTS)
                .count();
            assert_eq!((admitted, refused), (3, 3), "{statuses:?}");
            assert_eq!(gate.arrived(), 3);
            let rows = live.usage(3).await;
            let cost: i64 = rows.iter().map(|row| row.estimated_cost_microcents).sum();
            assert_eq!(live.released().await, (0, cost));
        }

        fn executor() -> AuthContext {
            token(vec![DeploymentTokenPermission::AiGatewayExecute])
        }

        async fn count(live: &Live, auth: AuthContext) -> (StatusCode, HeaderMap, Bytes) {
            call(
                live.state.clone(),
                Some(auth),
                "/ai/v1/messages/count_tokens",
                &[],
                CLAUDE,
            )
            .await
        }

        fn error_body(body: &Bytes) -> serde_json::Value {
            serde_json::from_slice(body).unwrap_or(serde_json::Value::Null)
        }

        #[tokio::test]
        async fn a_model_the_projects_policy_leaves_out_is_refused_before_anthropic_is_called() {
            let Some(live) = live().await else { return };
            live.allow_only(&["claude-sonnet-5-5"]).await;
            live.answer(ResponseTemplate::new(200).set_body_raw(REPLY, "application/json"))
                .await;

            let (status, _, body) = live.message(executor(), CLAUDE).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_anthropic_error(&error_body(&body), "permission_error", MODEL);
            let (status, _, body) = count(&live, executor()).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_anthropic_error(&error_body(&body), "permission_error", MODEL);
            assert_eq!(live.requests_sent().await, 0);

            // An allowed model goes through.
            let allowed = CLAUDE.replace(MODEL, "claude-sonnet-5-5");
            let (status, _, body) = live.message(executor(), &allowed).await;
            assert_eq!(status, StatusCode::OK, "{body:?}");
        }

        #[tokio::test]
        async fn every_model_a_callers_own_key_would_run_must_be_allowed_too() {
            let Some(live) = live().await else { return };
            // A session caller has no project, so the instance's policy applies.
            let now = chrono::Utc::now();
            ai_gateway_config::ActiveModel {
                scope: Set("instance".to_string()),
                allowed_models: Set(Some(serde_json::json!([MODEL]))),
                created_at: Set(now),
                updated_at: Set(now),
                provider_type: Set("gateway".to_string()),
                interactive_bridge_enabled: Set(false),
                ..Default::default()
            }
            .insert(live.state.db.as_ref())
            .await
            .unwrap();
            let base_url = live.anthropic.uri();
            let own_key = [
                ("x-provider-api-key", "callers-own-key"),
                ("x-provider-base-url", base_url.as_str()),
            ];
            let advisor = CLAUDE.replace(
                r#""max_tokens":16"#,
                r#""max_tokens":16,"tools":[{"type":"advisor_20260301","name":"advisor","model":"claude-fable-5-2"}]"#,
            );
            let fallback = CLAUDE.replace(
                r#""max_tokens":16"#,
                r#""max_tokens":16,"fallbacks":[{"model":"claude-fable-5-2"}]"#,
            );

            for body in [&advisor, &fallback] {
                for route in ["/ai/v1/messages", "/ai/v1/messages/count_tokens"] {
                    let (status, _, reply) = call(
                        live.state.clone(),
                        Some(admin()),
                        route,
                        &own_key,
                        body.clone(),
                    )
                    .await;
                    assert_eq!(status, StatusCode::FORBIDDEN, "{route}: {reply:?}");
                    assert_anthropic_error(
                        &error_body(&reply),
                        "permission_error",
                        "claude-fable-5-2",
                    );
                }
            }
            // A mode lets Anthropic pick a model no policy can check.
            let mode = CLAUDE.replace(
                r#""max_tokens":16"#,
                r#""max_tokens":16,"fallbacks":"default""#,
            );
            let (status, _, reply) = call(
                live.state.clone(),
                Some(admin()),
                "/ai/v1/messages",
                &own_key,
                mode,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{reply:?}");
            assert_anthropic_error(&error_body(&reply), "invalid_request_error", "fallbacks");
            assert_eq!(live.requests_sent().await, 0, "nothing reached Anthropic");
        }

        #[tokio::test]
        async fn anthropic_refusing_the_shared_key_never_shows_the_caller_its_reply() {
            let Some(live) = live().await else { return };
            // A body that echoes the key it refused.
            let echo = r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key: operator-key"}}"#;
            for (status, route) in [(401, "/v1/messages"), (403, "/v1/messages/count_tokens")] {
                Mock::given(method("POST"))
                    .and(path(route))
                    .respond_with(
                        ResponseTemplate::new(status).set_body_raw(echo, "application/json"),
                    )
                    .mount(&live.anthropic)
                    .await;
            }

            for (status, _, body) in [
                live.message(admin(), CLAUDE).await,
                count(&live, admin()).await,
            ] {
                assert_eq!(status, StatusCode::BAD_GATEWAY);
                assert!(
                    !String::from_utf8_lossy(&body).contains("operator-key"),
                    "{body:?}"
                );
                assert_anthropic_error(&error_body(&body), "api_error", "refused its credentials");
            }
        }

        #[tokio::test]
        async fn counting_tokens_is_not_refused_by_a_spent_budget() {
            let Some(live) = live().await else { return };
            live.budget(1_000).await;
            live.spent(1_000).await;
            Mock::given(method("POST"))
                .and(path("/v1/messages/count_tokens"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_raw(r#"{"input_tokens":12}"#, "application/json"),
                )
                .mount(&live.anthropic)
                .await;

            let (status, _, body) = count(&live, executor()).await;
            assert_eq!(status, StatusCode::OK, "{body:?}");
            assert_eq!(body, r#"{"input_tokens":12}"#.as_bytes());
            // Creating a message is still refused.
            let (status, _, _) = live.message(executor(), CLAUDE).await;
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        }

        #[tokio::test]
        async fn a_stream_that_reports_an_error_event_is_recorded_as_failed() {
            let Some(live) = live().await else { return };
            let failed = concat!(
                "event: message_start\n",
                r#"data: {"type":"message_start","message":{"id":"msg_test","type":"message","role":"assistant","model":"claude-opus-5-5","content":[],"usage":{"input_tokens":12,"output_tokens":1}}}"#,
                "\n\nevent: error\n",
                r#"data: {"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
                "\n\n",
            );
            live.answer(ResponseTemplate::new(200).set_body_raw(failed, "text/event-stream"))
                .await;
            let streamed = CLAUDE.replace(r#""max_tokens":16"#, r#""max_tokens":16,"stream":true"#);

            let (status, _, body) = live.message(admin(), &streamed).await;

            assert_eq!(status, StatusCode::OK);
            assert_eq!(body, failed.as_bytes());
            let row = live.usage(1).await.remove(0);
            assert_eq!((row.status, row.is_streaming), (502, true));
            assert_eq!(row.input_tokens, 12);
        }

        #[tokio::test]
        async fn a_streamed_request_anthropic_refuses_is_recorded_as_streamed() {
            let Some(live) = live().await else { return };
            let refused = r#"{"type":"error","error":{"type":"invalid_request_error","message":"max_tokens: too large"}}"#;
            live.answer(ResponseTemplate::new(400).set_body_raw(refused, "application/json"))
                .await;
            let streamed = CLAUDE.replace(r#""max_tokens":16"#, r#""max_tokens":16,"stream":true"#);

            let (status, _, body) = live.message(admin(), &streamed).await;

            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body, refused.as_bytes());
            let row = live.usage(1).await.remove(0);
            assert_eq!((row.status, row.is_streaming), (400, true));
        }

        #[tokio::test]
        async fn a_stream_the_caller_drops_unread_is_charged_its_prompt_and_not_recorded_as_served()
        {
            let Some(live) = live().await else { return };
            let streamed = concat!(
                "event: message_start\n",
                r#"data: {"type":"message_start","message":{"id":"msg_test","type":"message","role":"assistant","model":"claude-opus-5-5","content":[],"usage":{"input_tokens":12,"output_tokens":1}}}"#,
                "\n\n",
            );
            live.answer(ResponseTemplate::new(200).set_body_raw(streamed, "text/event-stream"))
                .await;
            let request = CLAUDE.replace(r#""max_tokens":16"#, r#""max_tokens":16,"stream":true"#);
            // No budget applies, so nothing reads the stream once its caller
            // is gone.
            let response = configure_anthropic_routes()
                .with_state(live.state.clone())
                .layer(Extension(admin()))
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/ai/v1/messages")
                        .body(Body::from(request))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);

            // The caller goes away before reading a byte of the reply.
            drop(response);

            let row = live.usage(1).await.remove(0);
            assert_eq!(row.status, 499, "the reply was never served");
            assert!(
                row.input_tokens > 0 && row.estimated_cost_microcents > 0,
                "Anthropic accepted the prompt, so it is charged: {row:?}"
            );
            assert_eq!(row.output_tokens, 0);
        }

        #[tokio::test]
        async fn a_caller_that_disconnects_mid_reply_still_has_it_recorded_and_settled() {
            let gate = Gate::start().await;
            let Some(live) = live_at(Some(&gate.url)).await else {
                return;
            };
            live.budget(1_000_000_000).await;
            let request = tokio::spawn(call(
                live.state.clone(),
                Some(executor()),
                "/ai/v1/messages",
                &[],
                CLAUDE,
            ));
            gate.until("the request reaching Anthropic", |gate| gate.arrived() == 1)
                .await;
            // The caller goes away while Anthropic is still answering.
            request.abort();
            assert!(request.await.unwrap_err().is_cancelled());

            gate.release();
            let row = live.usage(1).await.remove(0);
            assert_eq!((row.status, row.project_id), (200, Some(PROJECT)));
            assert_eq!(live.released().await, (0, row.estimated_cost_microcents));
        }
    }
}
