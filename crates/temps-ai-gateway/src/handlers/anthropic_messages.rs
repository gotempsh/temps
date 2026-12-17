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
    credential_type_str, enforce_project_limits, error_parts, extract_ai_context, extract_byok,
    log_failed_request, reject_deployment_token_base_url, reserve_project_budget, settle,
    wrap_stream_with_usage_tracking, FailedRequest,
};
use crate::handlers::types::AiGatewayAppState;
use crate::providers::anthropic_native::ReplyHeaders;
use crate::providers::openai_native::UpstreamReply;
use crate::services::anthropic_messages::{
    anthropic_headers, MessagesOutcome, MessagesRequest, MAX_MESSAGES_BODY_BYTES,
};
use crate::services::gateway_service::{ByokOverride, CredentialType};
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

/// Forward a complete provider reply: its status and bytes, as JSON that is
/// never sniffed or cached, with the reply headers the SDKs read.
fn reply_response(
    reply: UpstreamReply,
    forwarded: ReplyHeaders,
    provider_id: &'static str,
    credential_type: CredentialType,
) -> Response {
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
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Missing ai_gateway:execute, or model not allowed", body = AnthropicErrorResponse),
        (status = 404, description = "Model or provider not configured", body = AnthropicErrorResponse),
        (status = 413, description = "Request body larger than 32 MiB"),
        (status = 429, description = "Project rate limit or budget reached, or Anthropic rate limited the request", body = AnthropicErrorResponse),
        (status = 500, description = "Internal error", body = AnthropicErrorResponse),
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
    // Sized from the body only when a budget applies; borrowing it as raw
    // JSON builds nothing until then.
    let sized = match serde_json::from_slice::<&serde_json::value::RawValue>(&request.body) {
        Ok(raw) => raw,
        Err(parse_error) => {
            return Ok(anthropic_error(AiGatewayError::Validation {
                message: format!("Invalid Messages request body: {parse_error}"),
            }))
        }
    };
    let reservation = match reserve_project_budget(
        &app_state,
        &auth,
        &byok,
        &request.model,
        &sized,
        true,
    )
    .await
    {
        Ok(reservation) => reservation,
        Err(limit_error) => return Ok(anthropic_error(limit_error)),
    };
    let ai_context = extract_ai_context(&headers).attributed_to(&auth);
    let start = Instant::now();
    let user_id = auth.user_id_opt();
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
            return Ok(anthropic_error(call_error));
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
            let status = reply.status.as_u16() as i16;
            let usage_service = app_state.usage_service.clone();
            let logged_model = model.clone();
            tokio::spawn(async move {
                match usage_service
                    .log_usage_with_context(
                        user_id,
                        provider_id,
                        &logged_model,
                        input_tokens,
                        output_tokens,
                        latency_ms,
                        0,
                        status,
                        false,
                        is_byok,
                        cache,
                        &ai_context,
                    )
                    .await
                {
                    Ok(cost) => settle(reservation, cost),
                    Err(log_error) => {
                        error!(error = %log_error, "Failed to log AI Anthropic Messages usage");
                    }
                }
            });
            info!(
                model,
                user_id = ?user_id,
                status = reply.status.as_u16(),
                latency_ms,
                credential_type = credential_type_str(credential_type),
                "AI gateway Anthropic Messages request completed"
            );
            Ok(reply_response(
                reply,
                forwarded,
                provider_id,
                credential_type,
            ))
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
            let wrapped = wrap_stream_with_usage_tracking(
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
                Ok(response) => Ok(response),
                Err(build_error) => {
                    error!(error = %build_error, "Failed to build Anthropic streaming response");
                    Ok(anthropic_error(AiGatewayError::Internal {
                        message: "Failed to build streaming response".to_string(),
                    }))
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
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Missing ai_gateway:execute, or model not allowed", body = AnthropicErrorResponse),
        (status = 404, description = "Model or provider not configured", body = AnthropicErrorResponse),
        (status = 413, description = "Request body larger than 32 MiB"),
        (status = 429, description = "Project rate limit reached", body = AnthropicErrorResponse),
        (status = 500, description = "Internal error", body = AnthropicErrorResponse)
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
    // Counting is free: it counts toward the rate limit but holds no budget
    // and records no usage.
    if let Err(limit_error) =
        enforce_project_limits(&app_state, &auth, byok.is_caller_funded()).await
    {
        return Ok(anthropic_error(limit_error));
    }
    match app_state
        .anthropic_messages_service
        .count_tokens(&request, &byok)
        .await
    {
        Ok((reply, forwarded, served_by)) => Ok(reply_response(
            reply,
            forwarded,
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
        // No query is expected: every request here is decided before the
        // gateway looks up a key.
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let state =
            crate::handlers::types::test_app_state(db, Arc::new(temps_core::NoopAuditLogger));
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
        let body = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, headers, body)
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
            let (status, _, _) = send(
                Some(token(vec![DeploymentTokenPermission::AnalyticsRead])),
                path,
                &[],
                CLAUDE,
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        }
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
}
