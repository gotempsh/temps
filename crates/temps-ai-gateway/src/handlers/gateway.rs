// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use bytes::Bytes;
use std::sync::Arc;
use std::time::Instant;
use temps_authz::permission_guard;
use temps_authz::RequireAuth;
use temps_core::problemdetails::Problem;
use tracing::{debug, error, info, warn};
use utoipa::OpenApi;

use super::sse_usage::{SseUsage, UsageKind};
use crate::error::AiGatewayError;
use crate::handlers::types::AiGatewayAppState;
use crate::services::budget_reservation::BudgetReservation;
use crate::services::gateway_service::{ByokOverride, CredentialType};
use crate::services::usage_service::AiRequestContext;
use crate::services::UsageService;
use crate::types::*;

/// How long a stream whose caller disconnected is read for its token counts.
const MAX_DRAIN: std::time::Duration = std::time::Duration::from_secs(300);

/// Attempts at writing a reply's usage row, and the wait before the first
/// retry (doubled for each next one). A short outage of the database is
/// ridden out; a longer one is logged and its spend kept in the ledger.
const USAGE_WRITE_ATTEMPTS: u32 = 4;
const USAGE_WRITE_FIRST_RETRY: std::time::Duration = std::time::Duration::from_millis(250);

pub(crate) use crate::services::usage_replay::UsageEntry;
use crate::services::usage_replay::UsageRecord;

/// Write a reply's usage row and settle its budget hold at what it cost.
///
/// The reply is already paid for, so its spend must count even when the row
/// cannot be written: the write is retried with backoff, and if every attempt
/// fails the row is kept and written once the database is back (see
/// [`crate::services::usage_replay`]). Until then its cost counts against the
/// project's budget and the project's paid requests are refused, so the
/// project cannot spend past its budget while its rows are missing.
pub(crate) async fn record_usage(
    usage_service: &UsageService,
    reservation: Option<BudgetReservation>,
    entry: UsageEntry,
) {
    let record = UsageRecord::now(entry);
    let retry = temps_core::retry::RetryConfig::new(USAGE_WRITE_ATTEMPTS)
        .with_base_delay(USAGE_WRITE_FIRST_RETRY)
        .with_max_delay(USAGE_WRITE_FIRST_RETRY * 8);
    let attempts = std::sync::atomic::AtomicU32::new(0);
    let written = retry
        .retry(|| {
            // An attempt that failed may still have committed the row.
            let retried = attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed) > 0;
            usage_service.write_record(&record, retried)
        })
        .await;
    match written {
        Ok(cost) => settle(reservation, cost),
        Err(write_error) => {
            let entry = &record.entry;
            let cost = usage_service
                .request_cost_microcents(
                    &entry.provider,
                    &entry.model,
                    entry.input_tokens,
                    entry.output_tokens,
                    entry.cache,
                )
                .await;
            error!(
                project_id = ?entry.ai_context.project_id,
                token_id = ?entry.ai_context.token_id,
                user_id = ?entry.user_id,
                request_id = ?entry.ai_context.request_id,
                provider = entry.provider,
                model = entry.model,
                input_tokens = entry.input_tokens,
                output_tokens = entry.output_tokens,
                cost_microcents = cost,
                attempts = USAGE_WRITE_ATTEMPTS,
                error = %write_error,
                "Could not record AI usage; keeping it to write once the database is back, \
                 and pausing the project's paid requests until then"
            );
            let spend = reservation.map(|reservation| reservation.keep_unrecorded(cost));
            usage_service.keep_unwritten(record, cost, spend);
        }
    }
}

/// Extract BYOK overrides from request headers.
pub(crate) fn extract_byok(headers: &HeaderMap) -> ByokOverride {
    ByokOverride {
        api_key: headers
            .get("x-provider-api-key")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string()),
        base_url: headers
            .get("x-provider-base-url")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string()),
        system_key_id: provider_key_id_header(headers),
    }
}

/// `X-Temps-Provider-Key-Id: <id>` selects one administrator-configured
/// provider key explicitly, e.g. when a model is served by more than one.
/// The key must still be active and serve the model; a malformed value is
/// ignored rather than treated as a selection.
fn provider_key_id_header(headers: &HeaderMap) -> Option<i32> {
    headers
        .get("x-temps-provider-key-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<i32>().ok())
        .filter(|id| *id > 0)
}

/// Extract AI request context (conversation, tags, trace) from request headers.
pub(crate) fn extract_ai_context(headers: &HeaderMap) -> AiRequestContext {
    AiRequestContext {
        conversation_id: headers
            .get("x-conversation-id")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string()),
        tags: headers
            .get("x-tags")
            .and_then(|v| v.to_str().ok())
            .map(|s| {
                s.split(',')
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
                    .collect()
            })
            .unwrap_or_default(),
        request_id: headers
            .get("x-request-id")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string()),
        trace_id: headers
            .get("traceparent")
            .and_then(|v| v.to_str().ok())
            .and_then(|tp| {
                // W3C traceparent: {version}-{trace-id}-{parent-id}-{flags}
                tp.split('-').nth(1).map(String::from)
            }),
        // Attribution comes from the authenticated principal, never headers.
        project_id: None,
        token_id: None,
    }
}

pub(crate) fn credential_type_str(ct: CredentialType) -> &'static str {
    match ct {
        CredentialType::System => "system",
        CredentialType::Byok => "byok",
    }
}

pub(crate) fn reject_deployment_token_base_url(
    auth: &temps_authz::AuthContext,
    byok: &ByokOverride,
) -> Option<AiGatewayError> {
    if auth.is_deployment_token() && byok.base_url.is_some() {
        return Some(AiGatewayError::InvalidProviderUrl {
            reason: "X-Provider-Base-URL is not allowed for deployment tokens".to_string(),
        });
    }

    None
}

// ============================================================================
// Streaming usage extraction
// ============================================================================

#[cfg(test)]
fn extract_usage_from_sse_line(line: &str) -> Option<(i64, i64)> {
    extract_line(line, UsageKind::ChatCompletions)
}

#[cfg(test)]
fn extract_responses_usage_from_sse_line(line: &str) -> Option<(i64, i64)> {
    extract_line(line, UsageKind::Responses)
}

#[cfg(test)]
fn extract_line(line: &str, kind: UsageKind) -> Option<(i64, i64)> {
    let mut parser = SseUsage::new(kind);
    parser.push(line.as_bytes(), |_, _, _| {});
    parser.finish_line()
}

/// Wraps an upstream SSE byte stream to transparently intercept usage data
/// from the final chunks, then logs it after the stream ends. Only usage fields
/// and bounded JSON structure are retained, even for very large output events.
///
/// `reservation` is the budget held for the request, settled once its usage is
/// logged. A caller with a budget that disconnects early does not end the
/// upstream stream: token counts come last, so ending it would leave a request
/// the operator is billed for unaccounted.
///
/// A stream that ends before the upstream finished it (the caller went away
/// and nothing drained it) is recorded with status 499, never as a success.
#[allow(clippy::too_many_arguments)]
pub(crate) fn wrap_stream_with_usage_tracking(
    inner: std::pin::Pin<
        Box<dyn tokio_stream::Stream<Item = Result<Bytes, AiGatewayError>> + Send>,
    >,
    usage_service: Arc<UsageService>,
    user_id: Option<i32>,
    provider: String,
    model: String,
    start: Instant,
    is_byok: bool,
    ai_context: AiRequestContext,
    usage_kind: UsageKind,
    reservation: Option<BudgetReservation>,
) -> std::pin::Pin<Box<dyn tokio_stream::Stream<Item = Result<Bytes, AiGatewayError>> + Send>> {
    wrap_stream_with_usage_estimate(
        inner,
        usage_service,
        user_id,
        provider,
        model,
        start,
        is_byok,
        ai_context,
        usage_kind,
        reservation,
        None,
    )
}

/// [`wrap_stream_with_usage_tracking`] for a provider that bills the prompt
/// once it accepted the request: a stream cut short before it reported any
/// usage is recorded with `prompt_estimate` input tokens, the size of the
/// request's own prompt, rather than as free.
#[allow(clippy::too_many_arguments)]
pub(crate) fn wrap_stream_with_usage_estimate(
    inner: std::pin::Pin<
        Box<dyn tokio_stream::Stream<Item = Result<Bytes, AiGatewayError>> + Send>,
    >,
    usage_service: Arc<UsageService>,
    user_id: Option<i32>,
    provider: String,
    model: String,
    start: Instant,
    is_byok: bool,
    ai_context: AiRequestContext,
    usage_kind: UsageKind,
    reservation: Option<BudgetReservation>,
    prompt_estimate: Option<i64>,
) -> std::pin::Pin<Box<dyn tokio_stream::Stream<Item = Result<Bytes, AiGatewayError>> + Send>> {
    use tokio_stream::StreamExt;

    let prompt_tokens = Arc::new(std::sync::atomic::AtomicI64::new(0));
    let completion_tokens = Arc::new(std::sync::atomic::AtomicI64::new(0));
    let cache_read_tokens = Arc::new(std::sync::atomic::AtomicI64::new(0));
    let cache_write_tokens = Arc::new(std::sync::atomic::AtomicI64::new(0));
    let pt = prompt_tokens.clone();
    let ct = completion_tokens.clone();
    let cr = cache_read_tokens.clone();
    let cw = cache_write_tokens.clone();
    let failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let failed_final = failed.clone();
    let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let finished_final = finished.clone();
    let completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let completed_final = completed.clone();
    let mapped = async_stream::stream! {
        let mut inner = inner;
        let mut parser = SseUsage::new(usage_kind);
        while let Some(result) = inner.next().await {
            if let Ok(ref bytes) = result {
                parser.push(bytes, |input, output, cache| {
                    pt.store(input, std::sync::atomic::Ordering::Relaxed);
                    ct.store(output, std::sync::atomic::Ordering::Relaxed);
                    cr.store(cache.cached_tokens, std::sync::atomic::Ordering::Relaxed);
                    cw.store(cache.cache_write_tokens, std::sync::atomic::Ordering::Relaxed);
                });
            }
            if result.is_err() || parser.errored() {
                failed.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            if parser.completed() {
                completed.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            yield result;
        }
        // Providers normally terminate SSE lines with LF. Retain accounting
        // for a complete final JSON event even when the last LF is omitted.
        if let Some((input, output)) = parser.finish_line() {
            let cache = parser.cache();
            pt.store(input, std::sync::atomic::Ordering::Relaxed);
            ct.store(output, std::sync::atomic::Ordering::Relaxed);
            cr.store(cache.cached_tokens, std::sync::atomic::Ordering::Relaxed);
            cw.store(cache.cache_write_tokens, std::sync::atomic::Ordering::Relaxed);
        }
        if parser.errored() {
            failed.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        if parser.completed() {
            completed.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        finished.store(true, std::sync::atomic::Ordering::Relaxed);
    };

    // When the stream ends, log usage
    let pt_final = prompt_tokens;
    let ct_final = completion_tokens;
    let cr_final = cache_read_tokens;
    let cw_final = cache_write_tokens;

    let with_cleanup = StreamWithCleanup {
        inner: Box::pin(mapped),
        drain_on_drop: reservation.is_some().then(|| DrainedRequest {
            project_id: ai_context.project_id,
            request_id: ai_context.request_id.clone(),
            model: model.clone(),
        }),
        on_drop: Some(Box::new(move || {
            let mut input = pt_final.load(std::sync::atomic::Ordering::Relaxed);
            let output = ct_final.load(std::sync::atomic::Ordering::Relaxed);
            let finished = finished_final.load(std::sync::atomic::Ordering::Relaxed);
            let cache = PromptTokensDetails {
                cached_tokens: cr_final.load(std::sync::atomic::Ordering::Relaxed),
                cache_write_tokens: cw_final.load(std::sync::atomic::Ordering::Relaxed),
            };
            let latency_ms = start.elapsed().as_millis() as i32;

            let completed = completed_final.load(std::sync::atomic::Ordering::Relaxed);
            // Judged by the stream's own events, not by how the transport
            // ended: a reply that sent its end event was served, even if the
            // caller stopped reading right after it (the console chat does);
            // one that ended without it was cut short upstream.
            let status = if failed_final.load(std::sync::atomic::Ordering::Relaxed) {
                502
            } else if completed {
                200
            } else if !finished {
                // The caller closed the stream before the reply ended.
                499
            } else {
                502
            };
            if !completed && input == 0 && output == 0 {
                if let Some(estimate) = prompt_estimate {
                    // The upstream accepted the request, so its prompt is
                    // billed even though no usage arrived to say so.
                    input = estimate;
                }
            }
            if input == 0 && output == 0 {
                // Logged all the same, as usage unknown: zero tokens. Only a
                // stream cut short is charged an estimate, of its prompt alone
                // (above): that much was billed, whatever came after.
                debug!(
                    model = model,
                    status, "Streaming request completed without usage data"
                );
            }
            tokio::spawn(async move {
                record_usage(
                    &usage_service,
                    reservation,
                    UsageEntry {
                        user_id,
                        provider,
                        model,
                        input_tokens: input,
                        output_tokens: output,
                        latency_ms,
                        status,
                        is_streaming: true,
                        is_byok,
                        cache,
                        ai_context,
                    },
                )
                .await;
            });
        })),
    };

    Box::pin(with_cleanup)
}

/// A stream wrapper that calls a cleanup function when the stream is dropped/exhausted.
struct StreamWithCleanup {
    inner:
        std::pin::Pin<Box<dyn tokio_stream::Stream<Item = Result<Bytes, AiGatewayError>> + Send>>,
    on_drop: Option<Box<dyn FnOnce() + Send>>,
    /// Set to read the rest of `inner` in the background before cleaning up.
    drain_on_drop: Option<DrainedRequest>,
}

/// The request whose stream is read after its caller disconnected, for logs.
struct DrainedRequest {
    project_id: Option<i32>,
    request_id: Option<String>,
    model: String,
}

impl tokio_stream::Stream for StreamWithCleanup {
    type Item = Result<Bytes, AiGatewayError>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let result = self.inner.as_mut().poll_next(cx);
        if let std::task::Poll::Ready(None) = &result {
            // Stream exhausted — fire cleanup
            if let Some(f) = self.on_drop.take() {
                f();
            }
        }
        result
    }
}

impl Drop for StreamWithCleanup {
    fn drop(&mut self) {
        // Also fire cleanup on early drop (client disconnect)
        let Some(cleanup) = self.on_drop.take() else {
            return;
        };
        match (
            tokio::runtime::Handle::try_current(),
            self.drain_on_drop.take(),
        ) {
            (Ok(runtime), Some(request)) => {
                use tokio_stream::StreamExt;
                let mut inner = std::mem::replace(&mut self.inner, Box::pin(tokio_stream::empty()));
                // Bounded in time here, and in number by the budget: the
                // request's reservation is held until this ends.
                runtime.spawn(async move {
                    let drained = tokio::time::timeout(MAX_DRAIN, async {
                        while inner.next().await.is_some() {}
                    });
                    if drained.await.is_err() {
                        warn!(
                            project_id = ?request.project_id,
                            request_id = ?request.request_id,
                            model = request.model,
                            seconds = MAX_DRAIN.as_secs(),
                            "AI stream of a disconnected caller did not end; its usage is unknown"
                        );
                    }
                    cleanup();
                });
            }
            _ => cleanup(),
        }
    }
}

// ============================================================================
// OpenAPI schema
// ============================================================================

#[derive(OpenApi)]
#[openapi(
    paths(chat_completions, list_models, embeddings),
    components(schemas(
        ChatCompletionRequest,
        ChatCompletionResponse,
        ChatCompletionChoice,
        ChatMessage,
        MessageContent,
        ContentPart,
        StopSequence,
        UsageInfo,
        ModelListResponse,
        ModelInfo,
        EmbeddingRequest,
        EmbeddingInput,
        EmbeddingResponse,
        EmbeddingData,
        EmbeddingUsage,
        OpenAiErrorResponse,
        OpenAiError,
    )),
    info(
        title = "AI Gateway API",
        description = "OpenAI-compatible AI gateway that routes requests to configured providers",
        version = "1.0.0"
    ),
    tags(
        (name = "AI Gateway", description = "OpenAI-compatible chat, embeddings, and model endpoints")
    )
)]
pub struct AiGatewayApiDoc;

pub fn configure_gateway_routes() -> Router<Arc<AiGatewayAppState>> {
    Router::new()
        .route("/ai/v1/chat/completions", post(chat_completions))
        .route("/ai/v1/models", get(list_models))
        .route("/ai/v1/embeddings", post(embeddings))
}

// ============================================================================
// Error conversion to OpenAI-compatible JSON errors
// ============================================================================

pub(crate) fn error_to_response(error: AiGatewayError) -> impl IntoResponse {
    let (status, headers, body) = error_parts(error);
    (status, headers, Json(body))
}

/// The status, headers and OpenAI-shaped body a gateway error is answered
/// with. Endpoints that speak another provider's API reshape the body.
pub(crate) fn error_parts(error: AiGatewayError) -> (StatusCode, HeaderMap, OpenAiErrorResponse) {
    let retry_after = match &error {
        AiGatewayError::RateLimited {
            retry_after_secs, ..
        }
        | AiGatewayError::BudgetExceeded {
            retry_after_secs, ..
        }
        | AiGatewayError::BudgetHeld {
            retry_after_secs, ..
        }
        | AiGatewayError::UsageUnrecorded {
            retry_after_secs, ..
        }
        | AiGatewayError::LimitsUnavailable {
            retry_after_secs, ..
        } => Some(*retry_after_secs),
        _ => None,
    };
    let (status, body) = match &error {
        AiGatewayError::RateLimited { .. } | AiGatewayError::BudgetHeld { .. } => (
            StatusCode::TOO_MANY_REQUESTS,
            OpenAiErrorResponse::rate_limit(error.to_string()),
        ),
        AiGatewayError::BudgetExceeded { .. } => (
            StatusCode::TOO_MANY_REQUESTS,
            OpenAiErrorResponse::new(
                error.to_string(),
                "insufficient_quota",
                Some("budget_exceeded"),
            ),
        ),
        AiGatewayError::UsageUnrecorded { .. } => (
            StatusCode::SERVICE_UNAVAILABLE,
            OpenAiErrorResponse::new(error.to_string(), "server_error", Some("usage_unrecorded")),
        ),
        AiGatewayError::LimitsUnavailable { .. } => (
            StatusCode::SERVICE_UNAVAILABLE,
            OpenAiErrorResponse::new(
                error.to_string(),
                "server_error",
                Some("limits_unavailable"),
            ),
        ),
        AiGatewayError::ProjectNotFound { .. } => (
            StatusCode::NOT_FOUND,
            OpenAiErrorResponse::invalid_request(error.to_string(), "not_found"),
        ),
        AiGatewayError::UploadTooLarge { .. } => (
            StatusCode::PAYLOAD_TOO_LARGE,
            OpenAiErrorResponse::invalid_request(error.to_string(), "file_too_large"),
        ),
        AiGatewayError::UploadCapacity => (
            StatusCode::TOO_MANY_REQUESTS,
            OpenAiErrorResponse::invalid_request(error.to_string(), "upload_capacity"),
        ),
        AiGatewayError::ModelNotFound { model } => (
            StatusCode::NOT_FOUND,
            OpenAiErrorResponse::invalid_request(
                format!(
                    "Model '{}' not found. No provider configured for this model.",
                    model
                ),
                "model_not_found",
            ),
        ),
        AiGatewayError::ProviderNotConfigured { provider } => (
            StatusCode::NOT_FOUND,
            OpenAiErrorResponse::invalid_request(
                format!(
                    "Provider '{}' requires an API key. Configure it in Settings -> AI Gateway.",
                    provider
                ),
                "model_not_found",
            ),
        ),
        AiGatewayError::ModelNotAllowed { model, .. } => (
            StatusCode::FORBIDDEN,
            OpenAiErrorResponse::invalid_request(
                format!("Model '{}' is not allowed for this scope.", model),
                "model_not_allowed",
            ),
        ),
        AiGatewayError::Validation { message } => (
            StatusCode::BAD_REQUEST,
            OpenAiErrorResponse::invalid_request(message, "invalid_request"),
        ),
        AiGatewayError::UpstreamError {
            model,
            status,
            message,
        } => {
            let http_status = StatusCode::from_u16(crate::error::upstream_failure_status(*status))
                .unwrap_or(StatusCode::BAD_GATEWAY);
            (
                http_status,
                OpenAiErrorResponse::server_error(
                    crate::error::upstream_failure_message(model, *status, message),
                    "upstream_error",
                ),
            )
        }
        AiGatewayError::UpstreamTimeout { .. } => (
            StatusCode::GATEWAY_TIMEOUT,
            OpenAiErrorResponse::server_error(
                "The AI provider did not respond in time",
                "upstream_timeout",
            ),
        ),
        AiGatewayError::HttpClient(_) => (
            StatusCode::BAD_GATEWAY,
            OpenAiErrorResponse::server_error(
                "The AI provider could not be reached",
                "upstream_unreachable",
            ),
        ),
        AiGatewayError::UpstreamMalformedResponse { provider, .. } => (
            StatusCode::BAD_GATEWAY,
            OpenAiErrorResponse::server_error(
                format!("Provider '{provider}' returned a response Temps could not read"),
                "upstream_malformed_response",
            ),
        ),
        // Covers both a caller-supplied X-Provider-Base-URL and a configured
        // key's base URL that is (no longer) allowed, e.g. a hostname that
        // now resolves to an untrusted private address.
        AiGatewayError::InvalidProviderUrl { .. } => (
            StatusCode::BAD_REQUEST,
            OpenAiErrorResponse::invalid_request(error.to_string(), "invalid_provider_url"),
        ),
        AiGatewayError::AmbiguousModel { .. } => (
            StatusCode::CONFLICT,
            OpenAiErrorResponse::invalid_request(error.to_string(), "ambiguous_model"),
        ),
        AiGatewayError::SelfHostedModelUnavailable { .. } => (
            StatusCode::SERVICE_UNAVAILABLE,
            OpenAiErrorResponse::invalid_request(error.to_string(), "model_unavailable"),
        ),
        AiGatewayError::CapabilityNotDeclared { .. } => (
            StatusCode::BAD_REQUEST,
            OpenAiErrorResponse::invalid_request(error.to_string(), "capability_not_declared"),
        ),
        AiGatewayError::UnsupportedEndpoint { .. } => (
            StatusCode::BAD_REQUEST,
            OpenAiErrorResponse::invalid_request(error.to_string(), "unsupported_endpoint"),
        ),
        AiGatewayError::ObjectNotFound { .. } => (
            StatusCode::NOT_FOUND,
            OpenAiErrorResponse::invalid_request(error.to_string(), "not_found"),
        ),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            OpenAiErrorResponse::server_error(error.to_string(), "internal_error"),
        ),
    };

    let mut headers = HeaderMap::new();
    if let Some(secs) = retry_after {
        headers.insert(axum::http::header::RETRY_AFTER, secs.into());
    }
    (status, headers, body)
}

/// The response for a failed provider call. A key the caller sent is theirs to fix,
/// so its refusal passes through as they'd expect from the provider, rather than as
/// a gateway failure pointing at settings that weren't used.
pub(crate) fn provider_error_to_response(
    error: AiGatewayError,
    byok: &ByokOverride,
) -> axum::response::Response {
    match error {
        AiGatewayError::UpstreamError {
            status: status @ (401 | 403),
            message,
            ..
        } if byok.api_key.is_some() => {
            let http_status = StatusCode::from_u16(status).unwrap_or(StatusCode::UNAUTHORIZED);
            (
                http_status,
                Json(OpenAiErrorResponse::server_error(
                    message,
                    "invalid_api_key",
                )),
            )
                .into_response()
        }
        other => error_to_response(other).into_response(),
    }
}

/// The request a failure is logged against.
pub(crate) struct FailedRequest<'a> {
    pub user_id: Option<i32>,
    pub model: &'a str,
    pub byok: &'a ByokOverride,
    pub start: Instant,
    pub is_streaming: bool,
    pub ai_context: &'a AiRequestContext,
}

/// Record a request a provider failed, so failures show up in usage instead of
/// only successes. A failure that never reached a provider isn't usage.
pub(crate) fn log_failed_request(
    app_state: &Arc<AiGatewayAppState>,
    request: FailedRequest<'_>,
    error: &AiGatewayError,
) {
    let FailedRequest {
        user_id,
        model,
        byok,
        start,
        is_streaming,
        ai_context,
    } = request;
    let Some(status) = crate::error::failed_request_status(error) else {
        return;
    };
    let usage_service = app_state.usage_service.clone();
    let gateway_service = app_state.gateway_service.clone();
    let model = model.to_string();
    let byok = byok.clone();
    let ai_context = ai_context.clone();
    let latency_ms = start.elapsed().as_millis() as i32;
    tokio::spawn(async move {
        let provider = gateway_service
            .resolve_credentials(&model, &byok)
            .await
            .map_or("unknown", |credentials| credentials.provider_id);
        if let Err(e) = usage_service
            .log_usage_with_context(
                user_id,
                provider,
                &model,
                0,
                0,
                latency_ms,
                0,
                status,
                is_streaming,
                byok.api_key.is_some(),
                PromptTokensDetails::default(),
                &ai_context,
            )
            .await
        {
            error!(error = %e, "Failed to log failed AI request");
        }
    });
}

/// Record what a request cost against the budget held for it.
pub(crate) fn settle(reservation: Option<BudgetReservation>, cost_microcents: i64) {
    if let Some(reservation) = reservation {
        reservation.settle(cost_microcents);
    }
}

/// Refuse a deployment-token request that is over its project's rate limit or
/// monthly budget. Human callers (sessions, API keys) are not limited here.
///
/// `caller_funded` marks a request made with the caller's own provider key:
/// it still counts toward the rate limit, but it spends none of the operator's
/// money, so the monthly budget does not apply to it.
pub(crate) async fn enforce_project_limits(
    app_state: &AiGatewayAppState,
    auth: &temps_authz::AuthContext,
    caller_funded: bool,
) -> Result<(), AiGatewayError> {
    match auth.deployment_token_info() {
        Some(token) => app_state
            .limits_service
            .enforce(token.project_id, caller_funded, async { 0 })
            .await
            .map(|_| ()),
        None => Ok(()),
    }
}

/// The rate limit alone, for a deployment token's request that spends nothing
/// (a token count): a spent or fully held budget does not refuse it.
pub(crate) async fn enforce_rate_limit(
    app_state: &AiGatewayAppState,
    auth: &temps_authz::AuthContext,
) -> Result<(), AiGatewayError> {
    // A request that costs the operator nothing is the caller-funded case:
    // the budget does not apply, the rate limit does.
    enforce_project_limits(app_state, auth, true).await
}

/// [`enforce_project_limits`] for a request sent to a model, whose estimated
/// cost is held against the project's budget until the reservation returned is
/// settled or dropped. `None` when no budget applies.
pub(crate) async fn reserve_project_budget<R: serde::Serialize>(
    app_state: &AiGatewayAppState,
    auth: &temps_authz::AuthContext,
    byok: &ByokOverride,
    model: &str,
    request: &R,
    generates: bool,
) -> Result<Option<BudgetReservation>, AiGatewayError> {
    let Some(token) = auth.deployment_token_info() else {
        return Ok(None);
    };
    app_state
        .limits_service
        .enforce_request(
            &app_state.gateway_service,
            token.project_id,
            byok,
            model,
            request,
            generates,
        )
        .await
}

/// [`reserve_project_budget`] for a request sized by `size`, which runs only
/// when a budget applies.
pub(crate) async fn reserve_sized_project_budget(
    app_state: &AiGatewayAppState,
    auth: &temps_authz::AuthContext,
    byok: &ByokOverride,
    model: &str,
    size: impl FnOnce() -> crate::services::budget_reservation::ExpectedTokens,
) -> Result<Option<BudgetReservation>, AiGatewayError> {
    let Some(token) = auth.deployment_token_info() else {
        return Ok(None);
    };
    app_state
        .limits_service
        .enforce_sized_request(
            &app_state.gateway_service,
            token.project_id,
            byok,
            model,
            size,
        )
        .await
}

// ============================================================================
// Handlers
// ============================================================================

#[utoipa::path(
    tag = "AI Gateway",
    post,
    path = "/ai/v1/chat/completions",
    request_body = ChatCompletionRequest,
    responses(
        (status = 200, description = "Chat completion response", body = ChatCompletionResponse),
        (status = 400, description = "Invalid request", body = OpenAiErrorResponse),
        (status = 401, description = "Unauthorized", body = OpenAiErrorResponse),
        (status = 404, description = "Model not found", body = OpenAiErrorResponse),
        (status = 500, description = "Internal error", body = OpenAiErrorResponse),
        (status = 503, description = "On the shared keys, the project's limits could not be read, or (with a monthly budget) usage of its earlier paid requests waits to be written; retry after Retry-After", body = OpenAiErrorResponse)
    ),
    security(("bearer_auth" = []))
)]
async fn chat_completions(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AiGatewayAppState>>,
    headers: HeaderMap,
    Json(request): Json<ChatCompletionRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, AiGatewayExecute);

    if request.model.is_empty() {
        return Ok(error_to_response(AiGatewayError::Validation {
            message: "model field is required".to_string(),
        })
        .into_response());
    }

    if request.messages.is_empty() {
        return Ok(error_to_response(AiGatewayError::Validation {
            message: "messages array cannot be empty".to_string(),
        })
        .into_response());
    }

    // Validate message count to prevent abuse
    if request.messages.len() > 500 {
        return Ok(error_to_response(AiGatewayError::Validation {
            message: format!(
                "messages array has {} items, maximum is 500",
                request.messages.len()
            ),
        })
        .into_response());
    }

    // Validate message roles
    let valid_roles = ["system", "user", "assistant", "tool"];
    for (i, msg) in request.messages.iter().enumerate() {
        if !valid_roles.contains(&msg.role.as_str()) {
            return Ok(error_to_response(AiGatewayError::Validation {
                message: format!(
                    "messages[{}].role '{}' is invalid. Must be one of: system, user, assistant, tool",
                    i, msg.role
                ),
            })
            .into_response());
        }
    }

    let byok = extract_byok(&headers);
    if let Some(error) = reject_deployment_token_base_url(&auth, &byok) {
        return Ok(error_to_response(error).into_response());
    }
    let reservation = match reserve_project_budget(
        &app_state,
        &auth,
        &byok,
        &request.model,
        &request,
        true,
    )
    .await
    {
        Ok(reservation) => reservation,
        Err(limit_error) => return Ok(error_to_response(limit_error).into_response()),
    };
    let ai_context = extract_ai_context(&headers).attributed_to(&auth);
    let start = Instant::now();
    let model = request.model.clone();
    let is_streaming = request.stream;
    // None for deployment tokens (machine callers) so usage rows store NULL
    // instead of falsely attributing all deployed-app traffic to user id 0.
    let user_id = auth.user_id_opt();

    if is_streaming {
        match app_state
            .gateway_service
            .chat_completion_stream(&request, &byok)
            .await
        {
            Ok((stream, served)) => {
                let provider_id = served.provider_id;
                let cred_type = served.credential_type;

                info!(
                    model = model,
                    user_id = ?user_id,
                    streaming = true,
                    credential_type = credential_type_str(cred_type),
                    "AI gateway streaming request started"
                );

                // Once-per-instance: "the AI gateway has been used here", not
                // "an AI request happened". Guard so it fires once (carrying the
                // provider of that first request), not on every request.
                app_state.telemetry.report_once(
                    "ai_gateway_first_request",
                    temps_core::telemetry::TelemetryEvent::new(
                        temps_core::telemetry::TelemetryEventKind::AiGatewayFirstRequest,
                    )
                    .with("provider", provider_id),
                );

                let wrapped = wrap_stream_with_usage_tracking(
                    stream,
                    app_state.usage_service.clone(),
                    user_id,
                    provider_id.to_string(),
                    model.clone(),
                    start,
                    cred_type == CredentialType::Byok,
                    ai_context.clone(),
                    UsageKind::ChatCompletions,
                    reservation,
                );
                let body = Body::from_stream(wrapped);

                let resp = axum::response::Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .header("cache-control", "no-cache")
                    .header("connection", "keep-alive")
                    .header("x-temps-provider", provider_id)
                    .header("x-temps-credential-type", credential_type_str(cred_type))
                    .body(body);
                match resp {
                    Ok(r) => Ok(r.into_response()),
                    Err(e) => {
                        error!(error = %e, "Failed to build streaming response");
                        Ok(error_to_response(AiGatewayError::Internal {
                            message: "Failed to build streaming response".to_string(),
                        })
                        .into_response())
                    }
                }
            }
            Err(e) => {
                error!(model = model, error = %e, "AI gateway streaming request failed");
                log_failed_request(
                    &app_state,
                    FailedRequest {
                        user_id,
                        model: &model,
                        byok: &byok,
                        start,
                        is_streaming: true,
                        ai_context: &ai_context,
                    },
                    &e,
                );
                Ok(provider_error_to_response(e, &byok))
            }
        }
    } else {
        match app_state
            .gateway_service
            .chat_completion(&request, &byok)
            .await
        {
            Ok((response, served)) => {
                let latency = start.elapsed();
                let provider_id = served.provider_id;
                let cred_type = served.credential_type;

                // Log usage asynchronously (don't block the response). A provider
                // that reports none gets a zero-token row, as usage unknown: the
                // request still happened, and estimated tokens would be invented
                // billing data.
                let (input, output, cache) = response.usage.as_ref().map_or(
                    (0, 0, PromptTokensDetails::default()),
                    |usage| {
                        (
                            usage.prompt_tokens,
                            usage.completion_tokens,
                            usage.prompt_tokens_details.unwrap_or_default(),
                        )
                    },
                );
                let usage_service = app_state.usage_service.clone();
                let model_clone = model.clone();
                let provider_clone = provider_id.to_string();
                let latency_ms = latency.as_millis() as i32;
                let is_byok = cred_type == CredentialType::Byok;
                let ctx = ai_context.clone();
                tokio::spawn(async move {
                    record_usage(
                        &usage_service,
                        reservation,
                        UsageEntry {
                            user_id,
                            provider: provider_clone,
                            model: model_clone,
                            input_tokens: input,
                            output_tokens: output,
                            latency_ms,
                            status: 200,
                            is_streaming: false,
                            is_byok,
                            cache,
                            ai_context: ctx,
                        },
                    )
                    .await;
                });

                info!(
                    model = model,
                    user_id = ?user_id,
                    latency_ms = latency.as_millis() as u64,
                    credential_type = credential_type_str(cred_type),
                    "AI gateway request completed"
                );

                // Once-per-instance: "the AI gateway has been used here", not
                // "an AI request happened". Guard so it fires once (carrying the
                // provider of that first request), not on every request.
                app_state.telemetry.report_once(
                    "ai_gateway_first_request",
                    temps_core::telemetry::TelemetryEvent::new(
                        temps_core::telemetry::TelemetryEventKind::AiGatewayFirstRequest,
                    )
                    .with("provider", provider_id),
                );

                let mut response_builder = axum::response::Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .header("x-temps-provider", provider_id)
                    .header("x-temps-credential-type", credential_type_str(cred_type));

                if let Some(ref usage) = response.usage {
                    response_builder = response_builder.header(
                        "x-temps-tokens-used",
                        format!(
                            "prompt={},completion={},total={}",
                            usage.prompt_tokens, usage.completion_tokens, usage.total_tokens
                        ),
                    );
                }

                let body = match serde_json::to_vec(&response) {
                    Ok(b) => b,
                    Err(e) => {
                        error!(error = %e, "Failed to serialize chat completion response");
                        return Ok(error_to_response(AiGatewayError::Internal {
                            message: "Failed to serialize response".to_string(),
                        })
                        .into_response());
                    }
                };
                match response_builder.body(Body::from(body)) {
                    Ok(r) => Ok(r.into_response()),
                    Err(e) => {
                        error!(error = %e, "Failed to build response");
                        Ok(error_to_response(AiGatewayError::Internal {
                            message: "Failed to build response".to_string(),
                        })
                        .into_response())
                    }
                }
            }
            Err(e) => {
                let latency = start.elapsed();
                error!(
                    model = model,
                    latency_ms = latency.as_millis() as u64,
                    error = %e,
                    "AI gateway request failed"
                );
                log_failed_request(
                    &app_state,
                    FailedRequest {
                        user_id,
                        model: &model,
                        byok: &byok,
                        start,
                        is_streaming: false,
                        ai_context: &ai_context,
                    },
                    &e,
                );
                Ok(provider_error_to_response(e, &byok))
            }
        }
    }
}

#[utoipa::path(
    tag = "AI Gateway",
    get,
    path = "/ai/v1/models",
    responses(
        (status = 200, description = "List of available models", body = ModelListResponse),
        (status = 401, description = "Unauthorized", body = OpenAiErrorResponse)
    ),
    security(("bearer_auth" = []))
)]
async fn list_models(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AiGatewayAppState>>,
) -> Result<impl IntoResponse, Problem> {
    // Operators (`ai_gateway:read`) see the whole catalog. A caller that may
    // only run models (`ai_gateway:execute`, as every deployment token that
    // uses the gateway holds) sees what its project may use, so an app can
    // pick a model without operator rights.
    let catalog = if auth.has_permission(&temps_authz::Permission::AiGatewayRead) {
        app_state.provider_model_service.list_active_catalog().await
    } else {
        permission_guard!(auth, AiGatewayExecute);
        app_state
            .provider_model_service
            .list_catalog_for_project(auth.project_id())
            .await
    };

    match catalog {
        Ok(models) => Ok((
            StatusCode::OK,
            Json(ModelListResponse {
                object: "list".to_string(),
                data: models,
            }),
        )
            .into_response()),
        Err(e) => Ok(error_to_response(e).into_response()),
    }
}

#[utoipa::path(
    tag = "AI Gateway",
    post,
    path = "/ai/v1/embeddings",
    request_body = EmbeddingRequest,
    responses(
        (status = 200, description = "Embedding response", body = EmbeddingResponse),
        (status = 400, description = "Invalid request", body = OpenAiErrorResponse),
        (status = 401, description = "Unauthorized", body = OpenAiErrorResponse),
        (status = 404, description = "Model not found", body = OpenAiErrorResponse),
        (status = 503, description = "On the shared keys, the project's limits could not be read, or (with a monthly budget) usage of its earlier paid requests waits to be written; retry after Retry-After", body = OpenAiErrorResponse)
    ),
    security(("bearer_auth" = []))
)]
async fn embeddings(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AiGatewayAppState>>,
    headers: HeaderMap,
    Json(request): Json<EmbeddingRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, AiGatewayExecute);

    if request.model.is_empty() {
        return Ok(error_to_response(AiGatewayError::Validation {
            message: "model field is required".to_string(),
        })
        .into_response());
    }

    match &request.input {
        EmbeddingInput::Single(s) if s.is_empty() => {
            return Ok(error_to_response(AiGatewayError::Validation {
                message: "input cannot be empty".to_string(),
            })
            .into_response());
        }
        EmbeddingInput::Multiple(items) if items.is_empty() => {
            return Ok(error_to_response(AiGatewayError::Validation {
                message: "input array cannot be empty".to_string(),
            })
            .into_response());
        }
        EmbeddingInput::Multiple(items) if items.len() > 2048 => {
            return Ok(error_to_response(AiGatewayError::Validation {
                message: format!("input array has {} items, maximum is 2048", items.len()),
            })
            .into_response());
        }
        _ => {}
    }

    let byok = extract_byok(&headers);
    if let Some(error) = reject_deployment_token_base_url(&auth, &byok) {
        return Ok(error_to_response(error).into_response());
    }
    let reservation =
        match reserve_project_budget(&app_state, &auth, &byok, &request.model, &request, false)
            .await
        {
            Ok(reservation) => reservation,
            Err(limit_error) => return Ok(error_to_response(limit_error).into_response()),
        };
    let ai_context = extract_ai_context(&headers).attributed_to(&auth);
    let start = Instant::now();
    let user_id = auth.user_id_opt();

    match app_state.gateway_service.embeddings(&request, &byok).await {
        Ok((response, served)) => {
            let latency = start.elapsed();
            let provider_id = served.provider_id;
            let cred_type = served.credential_type;

            // Log usage asynchronously (don't block the response). Embeddings
            // only consume prompt tokens; there is no completion output.
            {
                let usage_service = app_state.usage_service.clone();
                let model = request.model.clone();
                let provider = provider_id.to_string();
                let input_tokens = response.usage.prompt_tokens;
                let latency_ms = latency.as_millis() as i32;
                let is_byok = cred_type == CredentialType::Byok;
                let ctx = ai_context.clone();
                tokio::spawn(async move {
                    record_usage(
                        &usage_service,
                        reservation,
                        UsageEntry {
                            user_id,
                            provider,
                            model,
                            input_tokens,
                            output_tokens: 0,
                            latency_ms,
                            status: 200,
                            is_streaming: false,
                            is_byok,
                            cache: PromptTokensDetails::default(),
                            ai_context: ctx,
                        },
                    )
                    .await;
                });
            }

            info!(
                model = request.model,
                user_id = ?user_id,
                latency_ms = latency.as_millis() as u64,
                credential_type = credential_type_str(cred_type),
                "AI gateway embedding request completed"
            );

            let resp = axum::response::Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .header("x-temps-credential-type", credential_type_str(cred_type));

            let body = match serde_json::to_vec(&response) {
                Ok(b) => b,
                Err(e) => {
                    error!(error = %e, "Failed to serialize embedding response");
                    return Ok(error_to_response(AiGatewayError::Internal {
                        message: "Failed to serialize response".to_string(),
                    })
                    .into_response());
                }
            };
            match resp.body(Body::from(body)) {
                Ok(r) => Ok(r.into_response()),
                Err(e) => {
                    error!(error = %e, "Failed to build embedding response");
                    Ok(error_to_response(AiGatewayError::Internal {
                        message: "Failed to build response".to_string(),
                    })
                    .into_response())
                }
            }
        }
        Err(e) => {
            error!(model = %request.model, error = %e, "AI gateway embeddings request failed");
            log_failed_request(
                &app_state,
                FailedRequest {
                    user_id,
                    model: &request.model,
                    byok: &byok,
                    start,
                    is_streaming: false,
                    ai_context: &ai_context,
                },
                &e,
            );
            Ok(provider_error_to_response(e, &byok))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage_entry() -> UsageEntry {
        UsageEntry {
            user_id: None,
            provider: "anthropic".to_string(),
            model: "claude-opus-5-5".to_string(),
            input_tokens: 1_000,
            output_tokens: 500,
            latency_ms: 10,
            status: 200,
            is_streaming: false,
            is_byok: false,
            cache: PromptTokensDetails::default(),
            ai_context: AiRequestContext {
                project_id: Some(7),
                token_id: Some(11),
                ..AiRequestContext::default()
            },
        }
    }

    fn usage_row(cost: i64) -> temps_entities::ai_usage_logs::Model {
        temps_entities::ai_usage_logs::Model {
            id: 1,
            timestamp: chrono::Utc::now(),
            user_id: None,
            provider: "anthropic".to_string(),
            model: "claude-opus-5-5".to_string(),
            input_tokens: 1_000,
            output_tokens: 500,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            latency_ms: 10,
            estimated_cost_microcents: cost,
            status: 200,
            is_streaming: false,
            is_byok: false,
            conversation_id: None,
            tags: Vec::new(),
            request_id: None,
            trace_id: None,
            project_id: Some(7),
            token_id: Some(11),
            price_known: Some(true),
            write_id: None,
        }
    }

    fn inserts(log: &[sea_orm::Transaction]) -> usize {
        log.iter()
            .filter(|entry| format!("{entry:?}").contains("INSERT INTO"))
            .count()
    }

    /// Wait, on paused time, until the replay task let go of the database.
    async fn replay_finished(db: &Arc<sea_orm::DatabaseConnection>) {
        for _ in 0..600 {
            if Arc::strong_count(db) == 1 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        panic!("the replay never finished");
    }

    #[tokio::test(start_paused = true)]
    async fn a_paid_reply_whose_usage_cannot_be_written_is_written_once_the_database_is_back() {
        let failing = || sea_orm::DbErr::Custom("connection reset".to_string());
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                // Every attempt fails: a price lookup and an insert, then three
                // looks for a row an attempt may have written, then the price
                // of the cost kept unrecorded. Then a first replay fails.
                .append_query_errors((0..7).map(|_| failing()))
                // The database is back: no row was written, so it is priced
                // and written.
                .append_query_results([Vec::<temps_entities::ai_usage_logs::Model>::new()])
                .append_query_results([Vec::<temps_entities::ai_provider_models::Model>::new()])
                .append_query_results([vec![usage_row(0)]])
                .into_connection(),
        );
        let waiting = Arc::new(crate::services::usage_replay::WaitingUsage::default());
        let usage_service = UsageService::with_waiting(db.clone(), waiting.clone());
        let ledger = Arc::new(crate::services::budget_reservation::SpendLedger::default());
        ledger.finish_read(7, 0, 0);
        let reservation = ledger.reserve(7, 1_000_000_000, 10).unwrap();

        record_usage(&usage_service, Some(reservation), usage_entry()).await;
        drop(usage_service);

        // Until the row is written its cost counts, and the project's paid
        // requests wait: the rows they would be admitted on are short.
        assert_eq!(waiting.len(), 1);
        let kept = ledger.unrecorded_of(7);
        assert!(kept > 0, "the cost was lost");
        assert_eq!(ledger.spend_of(7).1, 0, "the hold is released");
        assert_eq!(
            ledger.reserve(7, 1_000_000_000, 10).unwrap_err(),
            crate::services::budget_reservation::Refused::Unrecorded { awaiting_rows: 1 }
        );

        replay_finished(&db).await;

        assert_eq!(waiting.len(), 0);
        let log = Arc::try_unwrap(db).unwrap().into_transaction_log();
        assert_eq!(
            inserts(&log),
            2,
            "the first attempt and the replay insert; the retries only looked for the row"
        );
        // The row now carries the cost, so it is settled until the next read
        // of the rows, no longer kept apart, and requests resume.
        assert_eq!(ledger.unrecorded_of(7), 0);
        assert_eq!(ledger.spend_of(7), (0, 0, kept));
        assert!(ledger.reserve(7, 1_000_000_000, 10).is_ok());
    }

    #[tokio::test]
    async fn a_usage_write_that_succeeds_on_a_retry_settles_normally() {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                // Price lookup, then a failed insert. The retry finds no row,
                // so it prices the request and writes it.
                .append_query_results([Vec::<temps_entities::ai_provider_models::Model>::new()])
                .append_query_errors([sea_orm::DbErr::Custom("connection reset".to_string())])
                .append_query_results([Vec::<temps_entities::ai_usage_logs::Model>::new()])
                .append_query_results([Vec::<temps_entities::ai_provider_models::Model>::new()])
                .append_query_results([vec![usage_row(0)]])
                .into_connection(),
        );
        let usage_service = UsageService::new(db.clone());
        let ledger = Arc::new(crate::services::budget_reservation::SpendLedger::default());
        ledger.finish_read(7, 0, 0);
        let reservation = ledger.reserve(7, 1_000_000_000, 10).unwrap();

        record_usage(&usage_service, Some(reservation), usage_entry()).await;

        let (_, reserved, settled) = ledger.spend_of(7);
        assert_eq!(reserved, 0);
        assert!(settled > 0);
        assert_eq!(ledger.unrecorded_of(7), 0);
        drop(usage_service);
        let log = Arc::try_unwrap(db).unwrap().into_transaction_log();
        assert_eq!(inserts(&log), 2);
    }

    #[tokio::test]
    async fn a_retried_usage_write_whose_first_insert_committed_is_not_written_twice() {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                // The insert commits but its reply is lost. The retry finds
                // the row and takes its cost.
                .append_query_results([Vec::<temps_entities::ai_provider_models::Model>::new()])
                .append_query_errors([sea_orm::DbErr::Custom("connection reset".to_string())])
                .append_query_results([vec![usage_row(4_321)]])
                .into_connection(),
        );
        let usage_service = UsageService::new(db.clone());
        let ledger = Arc::new(crate::services::budget_reservation::SpendLedger::default());
        ledger.finish_read(7, 0, 0);
        let reservation = ledger.reserve(7, 1_000_000_000, 10).unwrap();

        record_usage(&usage_service, Some(reservation), usage_entry()).await;

        assert_eq!(ledger.spend_of(7), (0, 0, 4_321));
        drop(usage_service);
        let log = Arc::try_unwrap(db).unwrap().into_transaction_log();
        assert_eq!(inserts(&log), 1, "the row was written once");
        let looked_up = &log[2].statements()[0].sql;
        assert!(
            looked_up.contains(r#""timestamp" = "#) && looked_up.contains(r#""write_id" = "#),
            "the retry looks the row up by its time and write id: {looked_up}"
        );
    }

    // Helper to build a chat completion request
    fn sample_chat_request() -> ChatCompletionRequest {
        ChatCompletionRequest {
            model: "gpt-4o".to_string(),
            messages: vec![ChatMessage {
                role: "user".to_string(),
                content: Some(MessageContent::Text("Hello".to_string())),
                name: None,
                tool_calls: None,
                tool_call_id: None,
            }],
            stream: false,
            temperature: None,
            max_tokens: None,
            top_p: None,
            stop: None,
            n: None,
            tools: None,
            tool_choice: None,
            response_format: None,
            frequency_penalty: None,
            presence_penalty: None,
            seed: None,
            user: None,
            extra: None,
        }
    }

    #[test]
    fn rate_limited_response_is_429_with_retry_after() {
        let response = error_to_response(AiGatewayError::RateLimited {
            project_id: 7,
            limit: 300,
            retry_after_secs: 12,
        })
        .into_response();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response
                .headers()
                .get(axum::http::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("12")
        );
    }

    #[test]
    fn budget_exceeded_response_is_429_with_retry_after() {
        let response = error_to_response(AiGatewayError::BudgetExceeded {
            project_id: 7,
            limit_microcents: 5_000_000,
            used_microcents: 5_000_001,
            retry_after_secs: 86_400,
        })
        .into_response();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response
                .headers()
                .get(axum::http::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("86400")
        );
    }

    #[test]
    fn ordinary_errors_carry_no_retry_after() {
        let response = error_to_response(AiGatewayError::Validation {
            message: "bad".to_string(),
        })
        .into_response();
        assert!(response
            .headers()
            .get(axum::http::header::RETRY_AFTER)
            .is_none());
    }

    #[tokio::test]
    async fn rate_limit_body_names_the_project_and_limit() {
        use http_body_util::BodyExt;
        let response = error_to_response(AiGatewayError::RateLimited {
            project_id: 7,
            limit: 300,
            retry_after_secs: 3,
        })
        .into_response();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["type"], "rate_limit_error");
        let message = body["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("Project 7") && message.contains("300"),
            "{message}"
        );
    }

    #[test]
    fn deployment_token_requests_are_attributed_to_their_project_and_token() {
        let auth = temps_authz::AuthContext::new_deployment_token(
            7,
            None,
            None,
            11,
            "deployment-token".to_string(),
            vec![temps_entities::deployment_tokens::DeploymentTokenPermission::AiGatewayExecute],
        );
        let ctx = extract_ai_context(&HeaderMap::new()).attributed_to(&auth);
        assert_eq!(ctx.project_id, Some(7));
        assert_eq!(ctx.token_id, Some(11));
    }

    /// The token a workspace attached to a project gets (a deployed
    /// container's permissions, no deployment) may call the gateway, is
    /// attributed to its project and its own token, and is held to its
    /// project's limits.
    #[tokio::test]
    async fn a_workspace_token_uses_the_gateway_within_its_projects_limits() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        let limits = temps_entities::ai_gateway_config::Model {
            id: 1,
            scope: "project:7".to_string(),
            allowed_models: None,
            max_requests_per_minute: Some(1),
            max_cost_per_month_microcents: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            provider_type: "gateway".to_string(),
            agent_cli_provider_id: None,
            interactive_bridge_enabled: false,
            summary_provider_id: None,
            summary_model: None,
            summary_thinking_level: None,
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![limits]])
            .into_connection();
        let state = crate::handlers::types::test_app_state(
            Arc::new(db),
            Arc::new(temps_core::NoopAuditLogger),
        );
        let auth = temps_authz::AuthContext::new_deployment_token(
            7,
            Some(3),
            None,
            11,
            "Workspace sbx_example".to_string(),
            vec![temps_entities::deployment_tokens::DeploymentTokenPermission::FullAccess],
        );

        assert!(auth.has_permission(&temps_authz::Permission::AiGatewayExecute));
        let ctx = extract_ai_context(&HeaderMap::new()).attributed_to(&auth);
        assert_eq!((ctx.project_id, ctx.token_id), (Some(7), Some(11)));
        enforce_project_limits(&state, &auth, false)
            .await
            .expect("within the project's limit");
        match enforce_project_limits(&state, &auth, false).await {
            Err(AiGatewayError::RateLimited {
                project_id, limit, ..
            }) => assert_eq!((project_id, limit), (7, 1)),
            other => panic!("expected the project's rate limit, got {other:?}"),
        }
    }

    #[test]
    fn attribution_cannot_be_spoofed_through_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("x-project-id", "999".parse().unwrap());
        headers.insert("x-token-id", "999".parse().unwrap());
        let ctx = extract_ai_context(&headers);
        assert_eq!(ctx.project_id, None);
        assert_eq!(ctx.token_id, None);
    }

    #[test]
    fn test_error_to_response_model_not_found() {
        let err = AiGatewayError::ModelNotFound {
            model: "unknown-model".to_string(),
        };
        // Just verify it doesn't panic
        let _ = error_to_response(err);
    }

    #[test]
    fn test_error_to_response_provider_not_configured() {
        let err = AiGatewayError::ProviderNotConfigured {
            provider: "openai".to_string(),
        };
        let _ = error_to_response(err);
    }

    async fn upstream_response(status: u16, message: &str) -> (StatusCode, String) {
        let response = error_to_response(AiGatewayError::UpstreamError {
            model: "gpt-4o".to_string(),
            status,
            message: message.to_string(),
        })
        .into_response();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    #[tokio::test]
    async fn an_upstream_status_never_reads_as_the_callers_own_key_being_wrong() {
        for upstream in [401, 403] {
            let (status, body) = upstream_response(upstream, "bad key sk-echoed").await;
            assert_eq!(status, StatusCode::BAD_GATEWAY);
            assert!(!body.contains("sk-echoed"), "{body}");
            assert!(body.contains(&upstream.to_string()), "{body}");
        }
    }

    #[tokio::test]
    async fn upstream_failures_map_to_gateway_statuses() {
        for (upstream, expected) in [
            (429, StatusCode::TOO_MANY_REQUESTS),
            (400, StatusCode::BAD_REQUEST),
            (500, StatusCode::BAD_GATEWAY),
            (503, StatusCode::BAD_GATEWAY),
            (408, StatusCode::GATEWAY_TIMEOUT),
            (504, StatusCode::GATEWAY_TIMEOUT),
        ] {
            let (status, body) = upstream_response(upstream, "provider said no").await;
            assert_eq!(status, expected, "upstream {upstream}");
            assert!(body.contains("provider said no"), "{body}");
        }
    }

    #[tokio::test]
    async fn a_malformed_reply_is_a_502_that_keeps_the_reason_private() {
        let response = error_to_response(AiGatewayError::UpstreamMalformedResponse {
            provider: "openai".to_string(),
            reason: "error decoding near private text".to_string(),
        })
        .into_response();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(!body.contains("private text"), "{body}");
    }

    #[test]
    fn only_a_failure_that_reached_a_provider_is_recorded() {
        let upstream = |status| AiGatewayError::UpstreamError {
            model: "gpt-4o".to_string(),
            status,
            message: String::new(),
        };
        assert_eq!(
            crate::error::failed_request_status(&upstream(401)),
            Some(401)
        );
        assert_eq!(
            crate::error::failed_request_status(&upstream(500)),
            Some(500)
        );
        let malformed = AiGatewayError::UpstreamMalformedResponse {
            provider: "openai".to_string(),
            reason: String::new(),
        };
        assert_eq!(crate::error::failed_request_status(&malformed), Some(502));
        let refused = AiGatewayError::Validation {
            message: "model is required".to_string(),
        };
        assert_eq!(crate::error::failed_request_status(&refused), None);
    }

    #[test]
    fn test_error_to_response_validation() {
        let err = AiGatewayError::Validation {
            message: "model is required".to_string(),
        };
        let _ = error_to_response(err);
    }

    #[test]
    fn test_openai_error_response_format() {
        let err = OpenAiErrorResponse::invalid_request("bad request", "invalid_model");
        let json = serde_json::to_string(&err).unwrap();
        assert!(json.contains("invalid_request_error"));
        assert!(json.contains("bad request"));
        assert!(json.contains("invalid_model"));
    }

    #[test]
    fn test_sample_chat_request_serialization() {
        let req = sample_chat_request();
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("gpt-4o"));
        assert!(json.contains("Hello"));
        // Should not contain None fields
        assert!(!json.contains("temperature"));
        assert!(!json.contains("max_tokens"));
    }

    #[test]
    fn test_chat_request_deserialization_minimal() {
        let json = r#"{"model":"gpt-4o","messages":[{"role":"user","content":"Hi"}]}"#;
        let req: ChatCompletionRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.model, "gpt-4o");
        assert_eq!(req.messages.len(), 1);
        assert!(!req.stream); // defaults to false
    }

    #[test]
    fn test_chat_request_deserialization_full() {
        let json = r#"{
            "model": "gpt-4o",
            "messages": [
                {"role": "system", "content": "You are helpful."},
                {"role": "user", "content": "Hello"}
            ],
            "stream": true,
            "temperature": 0.7,
            "max_tokens": 500,
            "top_p": 0.9,
            "stop": ["\n"],
            "n": 1
        }"#;
        let req: ChatCompletionRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.model, "gpt-4o");
        assert_eq!(req.messages.len(), 2);
        assert!(req.stream);
        assert_eq!(req.temperature, Some(0.7));
        assert_eq!(req.max_tokens, Some(500));
    }

    #[test]
    fn test_chat_response_serialization() {
        let response = ChatCompletionResponse {
            id: "chatcmpl-123".to_string(),
            object: "chat.completion".to_string(),
            created: 1710028800,
            model: "gpt-4o".to_string(),
            choices: vec![ChatCompletionChoice {
                index: 0,
                message: ChatMessage {
                    role: "assistant".to_string(),
                    content: Some(MessageContent::Text("Hello!".to_string())),
                    name: None,
                    tool_calls: None,
                    tool_call_id: None,
                },
                finish_reason: Some("stop".to_string()),
            }],
            usage: Some(UsageInfo {
                prompt_tokens: 10,
                completion_tokens: 5,
                total_tokens: 15,
                prompt_tokens_details: None,
            }),
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("chat.completion"));
        assert!(json.contains("Hello!"));
        assert!(json.contains("\"stop\""));
        assert!(json.contains("prompt_tokens"));
    }

    #[test]
    fn test_multipart_content_deserialization() {
        let json = r#"{
            "model": "gpt-4o",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "What's in this image?"},
                    {"type": "image_url", "image_url": {"url": "https://example.com/img.png"}}
                ]
            }]
        }"#;

        let req: ChatCompletionRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.messages.len(), 1);
        match &req.messages[0].content {
            Some(MessageContent::Parts(parts)) => {
                assert_eq!(parts.len(), 2);
                assert_eq!(parts[0].r#type, "text");
                assert_eq!(parts[0].text, Some("What's in this image?".to_string()));
            }
            _ => panic!("Expected Parts content"),
        }
    }

    #[test]
    fn test_embedding_request_deserialization() {
        let json = r#"{"model":"text-embedding-3-small","input":"Hello world"}"#;
        let req: EmbeddingRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.model, "text-embedding-3-small");
    }

    #[test]
    fn test_embedding_request_array_input() {
        let json = r#"{"model":"text-embedding-3-small","input":["Hello","World"]}"#;
        let req: EmbeddingRequest = serde_json::from_str(json).unwrap();
        match req.input {
            EmbeddingInput::Multiple(v) => assert_eq!(v.len(), 2),
            _ => panic!("Expected multiple inputs"),
        }
    }

    #[test]
    fn test_model_list_response() {
        let response = ModelListResponse {
            object: "list".to_string(),
            data: vec![ModelInfo {
                id: "gpt-4o".to_string(),
                object: "model".to_string(),
                owned_by: "openai".to_string(),
            }],
        };
        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("\"list\""));
        assert!(json.contains("gpt-4o"));
    }

    #[test]
    fn test_stop_sequence_single() {
        let json = r#"{"model":"gpt-4o","messages":[{"role":"user","content":"Hi"}],"stop":"\n"}"#;
        let req: ChatCompletionRequest = serde_json::from_str(json).unwrap();
        assert!(matches!(req.stop, Some(StopSequence::Single(_))));
    }

    #[test]
    fn test_stop_sequence_multiple() {
        let json = r####"{"model":"gpt-4o","messages":[{"role":"user","content":"Hi"}],"stop":["\n","###"]}"####;
        let req: ChatCompletionRequest = serde_json::from_str(json).unwrap();
        match req.stop {
            Some(StopSequence::Multiple(v)) => assert_eq!(v.len(), 2),
            _ => panic!("Expected multiple stop sequences"),
        }
    }

    #[test]
    fn test_extract_byok_no_headers() {
        let headers = HeaderMap::new();
        let byok = extract_byok(&headers);
        assert!(byok.api_key.is_none());
        assert!(byok.base_url.is_none());
    }

    #[test]
    fn test_extract_byok_with_api_key() {
        let mut headers = HeaderMap::new();
        headers.insert("x-provider-api-key", "sk-user-key-123".parse().unwrap());
        let byok = extract_byok(&headers);
        assert_eq!(byok.api_key.as_deref(), Some("sk-user-key-123"));
        assert!(byok.base_url.is_none());
    }

    #[test]
    fn test_extract_byok_with_both_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("x-provider-api-key", "sk-user-key-123".parse().unwrap());
        headers.insert(
            "x-provider-base-url",
            "https://custom.openai.azure.com".parse().unwrap(),
        );
        let byok = extract_byok(&headers);
        assert_eq!(byok.api_key.as_deref(), Some("sk-user-key-123"));
        assert_eq!(
            byok.base_url.as_deref(),
            Some("https://custom.openai.azure.com")
        );
    }

    #[test]
    fn test_credential_type_str_values() {
        assert_eq!(credential_type_str(CredentialType::System), "system");
        assert_eq!(credential_type_str(CredentialType::Byok), "byok");
    }
    #[test]
    fn test_deployment_token_rejects_custom_byok_base_url() {
        let auth = temps_authz::AuthContext::new_deployment_token(
            7,
            None,
            None,
            1,
            "deployment-token".to_string(),
            vec![temps_entities::deployment_tokens::DeploymentTokenPermission::AiGatewayExecute],
        );
        let byok = ByokOverride {
            api_key: Some("sk-user-key-123".to_string()),
            base_url: Some("https://custom.openai.azure.com".to_string()),
            system_key_id: None,
        };

        let error = reject_deployment_token_base_url(&auth, &byok)
            .expect("deployment tokens must not set provider base URLs");
        assert!(matches!(error, AiGatewayError::InvalidProviderUrl { .. }));
    }

    #[test]
    fn test_deployment_token_allows_byok_without_custom_base_url() {
        let auth = temps_authz::AuthContext::new_deployment_token(
            7,
            None,
            None,
            1,
            "deployment-token".to_string(),
            vec![temps_entities::deployment_tokens::DeploymentTokenPermission::AiGatewayExecute],
        );
        let byok = ByokOverride {
            api_key: Some("sk-user-key-123".to_string()),
            base_url: None,
            system_key_id: None,
        };

        assert!(reject_deployment_token_base_url(&auth, &byok).is_none());
    }

    #[test]
    fn test_extract_usage_from_sse_openai_final_chunk() {
        let line = r#"data: {"id":"chatcmpl-abc","object":"chat.completion.chunk","choices":[],"usage":{"prompt_tokens":42,"completion_tokens":18,"total_tokens":60}}"#;
        let result = extract_usage_from_sse_line(line);
        assert_eq!(result, Some((42, 18)));
    }

    #[test]
    fn test_extract_usage_from_sse_anthropic_message_delta() {
        let line = r#"data: {"id":"msg_abc","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":0,"completion_tokens":25,"total_tokens":25}}"#;
        let result = extract_usage_from_sse_line(line);
        assert_eq!(result, Some((0, 25)));
    }

    #[test]
    fn test_extract_usage_from_sse_done_line() {
        let line = "data: [DONE]";
        assert_eq!(extract_usage_from_sse_line(line), None);
    }

    #[test]
    fn test_extract_usage_from_sse_no_usage() {
        let line = r#"data: {"id":"chatcmpl-abc","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"Hello"}}]}"#;
        assert_eq!(extract_usage_from_sse_line(line), None);
    }

    #[test]
    fn test_extract_usage_from_sse_not_data_line() {
        let line = "event: message";
        assert_eq!(extract_usage_from_sse_line(line), None);
    }

    #[test]
    fn test_extract_usage_from_sse_zero_tokens_ignored() {
        let line = r#"data: {"usage":{"prompt_tokens":0,"completion_tokens":0,"total_tokens":0}}"#;
        assert_eq!(extract_usage_from_sse_line(line), None);
    }

    #[test]
    fn test_extract_responses_usage_from_completed_event() {
        let line = r#"data: {"type":"response.completed","sequence_number":9,"response":{"id":"resp_1","object":"response","status":"completed","usage":{"input_tokens":120,"input_tokens_details":{"cached_tokens":64},"output_tokens":30,"output_tokens_details":{"reasoning_tokens":0},"total_tokens":150}}}"#;
        assert_eq!(extract_responses_usage_from_sse_line(line), Some((120, 30)));
    }

    #[test]
    fn test_extract_responses_usage_from_incomplete_event() {
        let line = r#"data: {"type":"response.incomplete","response":{"usage":{"input_tokens":50,"output_tokens":4096}}}"#;
        assert_eq!(
            extract_responses_usage_from_sse_line(line),
            Some((50, 4096))
        );
    }

    #[test]
    fn test_extract_responses_usage_ignores_deltas_and_other_lines() {
        assert_eq!(
            extract_responses_usage_from_sse_line(
                r#"data: {"type":"response.output_text.delta","delta":"usage"}"#
            ),
            None
        );
        // An in-progress snapshot has usage: null and is not terminal.
        assert_eq!(
            extract_responses_usage_from_sse_line(
                r#"data: {"type":"response.created","response":{"usage":null}}"#
            ),
            None
        );
        assert_eq!(
            extract_responses_usage_from_sse_line("event: response.completed"),
            None
        );
    }

    #[tokio::test]
    async fn test_usage_tracker_forwards_bytes_split_inside_a_character() {
        use tokio_stream::StreamExt;
        // "é" is two bytes; split the stream between them, mid-line. The
        // tracker buffers bytes, so the caller still gets every byte.
        let line = "data: {\"type\":\"response.completed\",\"response\":{\"output_text\":\"r\u{e9}sum\u{e9}\",\"usage\":{\"input_tokens\":7,\"output_tokens\":3}}}\n\n";
        let bytes = line.as_bytes();
        let split = line.find('\u{e9}').expect("accented character") + 1;
        assert_eq!(
            extract_responses_usage_from_sse_line(line.lines().next().unwrap_or("")),
            Some((7, 3))
        );

        let chunks: Vec<Result<Bytes, AiGatewayError>> = vec![
            Ok(Bytes::copy_from_slice(&bytes[..split])),
            Ok(Bytes::copy_from_slice(&bytes[split..])),
        ];
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let wrapped = wrap_stream_with_usage_tracking(
            Box::pin(tokio_stream::iter(chunks)),
            Arc::new(UsageService::new(db)),
            None,
            "openai".into(),
            "gpt-6-luna".into(),
            Instant::now(),
            false,
            AiRequestContext::default(),
            UsageKind::Responses,
            None,
        );
        let forwarded: Vec<u8> = wrapped
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .flat_map(|chunk| chunk.expect("chunk").to_vec())
            .collect();
        assert_eq!(forwarded, bytes);
    }

    /// Whether a stream dropped after its first chunk is read to its end, and
    /// what the request then cost the budget that was held for it.
    async fn read_after_disconnect(with_budget: bool) -> (bool, bool) {
        use crate::services::budget_reservation::SpendLedger;
        use sea_orm::{DatabaseBackend, MockDatabase};
        use std::sync::atomic::{AtomicBool, Ordering};
        use temps_entities::{ai_provider_models, ai_usage_logs};
        use tokio_stream::StreamExt;

        let reached_end = Arc::new(AtomicBool::new(false));
        let end = reached_end.clone();
        let source = async_stream::stream! {
            yield Ok(Bytes::from_static(b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n"));
            tokio::task::yield_now().await;
            end.store(true, Ordering::SeqCst);
            yield Ok(Bytes::from_static(
                b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1000000,\"completion_tokens\":1000000}}\n\n",
            ));
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<ai_provider_models::Model>::new()])
                .append_query_results([vec![ai_usage_logs::Model {
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    id: 1,
                    timestamp: chrono::Utc::now(),
                    user_id: None,
                    provider: "openai".into(),
                    model: "gpt-4o".into(),
                    input_tokens: 0,
                    output_tokens: 0,
                    latency_ms: 0,
                    estimated_cost_microcents: 0,
                    status: 200,
                    is_streaming: true,
                    is_byok: false,
                    conversation_id: None,
                    tags: vec![],
                    request_id: None,
                    trace_id: None,
                    project_id: None,
                    token_id: None,
                    price_known: None,
                    write_id: None,
                }]])
                .into_connection(),
        );
        let ledger = Arc::new(SpendLedger::default());
        let reservation = with_budget.then(|| ledger.reserve(1, 100, 100).expect("room"));
        let mut wrapped = wrap_stream_with_usage_tracking(
            Box::pin(source),
            Arc::new(UsageService::new(db.clone())),
            None,
            "openai".into(),
            "gpt-4o".into(),
            Instant::now(),
            false,
            AiRequestContext::default(),
            UsageKind::ChatCompletions,
            reservation,
        );
        wrapped.next().await.expect("first chunk").expect("bytes");
        drop(wrapped);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while Arc::strong_count(&db) > 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("usage is logged");
        let spent = ledger.reserve(1, 100, 1).is_err();
        (reached_end.load(Ordering::SeqCst), spent)
    }

    /// Token counts come last, so a caller with a budget that disconnects
    /// before them would otherwise leave the request unaccounted.
    #[tokio::test]
    async fn a_disconnect_does_not_leave_a_budgeted_request_unaccounted() {
        assert_eq!(read_after_disconnect(true).await, (true, true));
    }

    #[tokio::test]
    async fn a_disconnect_without_a_budget_ends_the_upstream_stream() {
        assert_eq!(read_after_disconnect(false).await, (false, false));
    }

    /// Endpoints that answer with Problem Details tell the caller when to retry
    /// too.
    #[test]
    fn limit_refusals_as_problems_carry_retry_after() {
        for (error, seconds) in [
            (
                AiGatewayError::RateLimited {
                    project_id: 7,
                    limit: 1,
                    retry_after_secs: 12,
                },
                12,
            ),
            (
                AiGatewayError::BudgetExceeded {
                    project_id: 7,
                    limit_microcents: 1,
                    used_microcents: 2,
                    retry_after_secs: 3_600,
                },
                3_600,
            ),
            (
                AiGatewayError::BudgetHeld {
                    project_id: 7,
                    limit_microcents: 2,
                    used_microcents: 1,
                    held_microcents: 1,
                    retry_after_secs: 5,
                },
                5,
            ),
        ] {
            let problem = Problem::from(error);
            assert_eq!(problem.status_code, StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(problem.retry_after_secs(), Some(seconds));
        }
    }

    #[test]
    fn a_held_budget_is_a_429_to_retry_soon() {
        let response = error_to_response(AiGatewayError::BudgetHeld {
            project_id: 7,
            limit_microcents: 100_000_000,
            used_microcents: 90_000_000,
            held_microcents: 10_000_000,
            retry_after_secs: 5,
        })
        .into_response();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()["retry-after"], "5");
    }

    #[test]
    fn usage_waiting_to_be_written_is_a_503_to_retry_later_in_every_shape() {
        let waiting = || AiGatewayError::UsageUnrecorded {
            project_id: 7,
            awaiting_rows: 2,
            retry_after_secs: 30,
        };
        let response = error_to_response(waiting()).into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()["retry-after"], "30");
        let problem = Problem::from(waiting());
        assert_eq!(problem.status_code, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(problem.retry_after_secs(), Some(30));
        assert!(waiting()
            .to_string()
            .contains("Project 7 has 2 usage record(s)"));
    }

    #[test]
    fn a_refused_caller_key_is_passed_through_and_a_refused_stored_key_is_not() {
        let refused = || AiGatewayError::UpstreamError {
            model: "m".into(),
            status: 401,
            message: "invalid x-api-key".into(),
        };
        let byok = ByokOverride {
            api_key: Some("caller-key".into()),
            ..Default::default()
        };
        assert_eq!(
            provider_error_to_response(refused(), &byok).status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            provider_error_to_response(refused(), &ByokOverride::default()).status(),
            StatusCode::BAD_GATEWAY
        );
    }

    /// `Responses` and embeddings failures went missing from usage the same way
    /// chat's did.
    #[test]
    fn every_inference_route_logs_its_failures() {
        let gateway = include_str!("gateway.rs");
        let embeddings = gateway
            .split("async fn embeddings(")
            .nth(1)
            .and_then(|rest| rest.split("#[cfg(test)]").next())
            .expect("the handler");
        assert!(embeddings.contains("log_failed_request("));
        let responses = include_str!("native.rs")
            .split(".create_response(&request, &byok)")
            .nth(1)
            .and_then(|rest| rest.split("match outcome").next())
            .expect("the failure arm");
        assert!(responses.contains("log_failed_request("));
        // The streaming and non-streaming routes share this handler.
        assert!(responses.contains("is_streaming: request.stream"));
    }

    /// A provider's 4xx or 5xx comes back as a reply with no usage, and must not be
    /// logged as a success.
    #[test]
    fn a_responses_reply_logs_the_status_the_provider_gave() {
        let reply_arm = include_str!("native.rs")
            .split("ResponsesOutcome::Reply { reply, usage } =>")
            .nth(1)
            .and_then(|rest| rest.split("ResponsesOutcome::Stream").next())
            .expect("the reply arm");
        assert!(reply_arm.contains("reply.status.as_u16()"));
        assert!(!reply_arm.contains("200,"), "{reply_arm}");
    }

    /// Every way a stream ends without usage: the provider never reported it
    /// but ended the reply, the connection closed before the reply's end
    /// event, and the provider failed partway. None may lose the request from
    /// the log, and only the reply that reached its end event is a success.
    #[tokio::test]
    async fn a_stream_that_reports_no_usage_still_logs_one_row() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        use temps_entities::ai_usage_logs;
        use tokio_stream::StreamExt;

        for (ending, status) in [
            ("[DONE]", 200),
            ("finish_reason", 200),
            ("closed", 502),
            ("failed", 502),
        ] {
            let mut chunks: Vec<Result<Bytes, AiGatewayError>> =
                vec![Ok(Bytes::from_static(b"data: {}\n\n"))];
            match ending {
                "[DONE]" => chunks.push(Ok(Bytes::from_static(b"data: [DONE]\n\n"))),
                // The last choice finished, then the connection closed
                // without `[DONE]`.
                "finish_reason" => chunks.push(Ok(Bytes::from_static(
                    b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                ))),
                "failed" => chunks.push(Err(AiGatewayError::UpstreamMalformedResponse {
                    provider: "openai".into(),
                    reason: "stream cut short".into(),
                })),
                _ => {}
            }
            // No tokens means no price lookup: the row is the only query.
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![ai_usage_logs::Model {
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                        id: 1,
                        timestamp: chrono::Utc::now(),
                        user_id: None,
                        provider: "openai".into(),
                        model: "streaming-test-model".into(),
                        input_tokens: 0,
                        output_tokens: 0,
                        latency_ms: 0,
                        estimated_cost_microcents: 0,
                        status,
                        is_streaming: true,
                        is_byok: false,
                        conversation_id: None,
                        tags: vec![],
                        request_id: None,
                        trace_id: None,
                        project_id: None,
                        token_id: None,
                        price_known: None,
                        write_id: None,
                    }]])
                    .into_connection(),
            );
            let wrapped = wrap_stream_with_usage_tracking(
                Box::pin(tokio_stream::iter(chunks)),
                Arc::new(UsageService::new(db.clone())),
                None,
                "openai".into(),
                "streaming-test-model".into(),
                Instant::now(),
                false,
                AiRequestContext::default(),
                UsageKind::ChatCompletions,
                None,
            );
            let _ = wrapped.collect::<Vec<_>>().await;
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while Arc::strong_count(&db) > 1 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("usage is logged");

            let log = Arc::try_unwrap(db)
                .expect("the logger dropped its connection clone")
                .into_transaction_log();
            let sql = format!("{log:?}");
            assert_eq!(sql.matches("INSERT INTO").count(), 1, "{ending}: {sql}");
            assert!(
                sql.contains(&format!("Int(Some({status}))")),
                "{ending}: {sql}"
            );
        }
    }

    /// A reply is judged by its last event, not by how the connection ends: a
    /// caller that stops reading once it has the end event (the console chat
    /// does) got the whole reply.
    #[tokio::test]
    async fn a_stream_whose_end_event_was_read_is_a_success_when_the_caller_then_leaves() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        use tokio_stream::StreamExt;

        for (kind, reply, end) in [
            (
                UsageKind::ChatCompletions,
                &b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n"[..],
                &b"data: [DONE]\n\n"[..],
            ),
            (
                UsageKind::AnthropicMessages,
                &b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n"[..],
                &b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"[..],
            ),
        ] {
            let (reply, end) = (Bytes::from_static(reply), Bytes::from_static(end));
            // The connection stays open after the end event, as a proxy's may.
            let source = async_stream::stream! {
                yield Ok(reply);
                yield Ok(end);
                std::future::pending::<()>().await;
            };
            // No tokens means no price lookup: the row is the only query.
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![usage_row(0)]])
                    .into_connection(),
            );
            let mut wrapped = wrap_stream_with_usage_tracking(
                Box::pin(source),
                Arc::new(UsageService::new(db.clone())),
                None,
                "openai".into(),
                "streaming-test-model".into(),
                Instant::now(),
                false,
                AiRequestContext::default(),
                kind,
                None,
            );
            wrapped.next().await.expect("reply").expect("bytes");
            wrapped.next().await.expect("end event").expect("bytes");
            drop(wrapped);
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while Arc::strong_count(&db) > 1 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("usage is logged");

            let log = Arc::try_unwrap(db)
                .expect("the logger dropped its connection clone")
                .into_transaction_log();
            let sql = format!("{log:?}");
            assert_eq!(sql.matches("INSERT INTO").count(), 1, "{sql}");
            assert!(sql.contains("Int(Some(200))"), "{sql}");
        }
    }

    #[tokio::test]
    async fn oversized_terminal_events_forward_unchanged_and_log_usage_once() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        use temps_entities::{ai_provider_models, ai_usage_logs};
        use tokio_stream::StreamExt;

        for (index, event_type) in [
            "response.completed",
            "response.incomplete",
            "response.failed",
        ]
        .into_iter()
        .enumerate()
        {
            for is_byok in [false, true] {
                let usage = "\"usage\":{\"input_tokens\":74122,\"output_tokens\":32989}";
                // Exercise counts both before and after >32 MiB of output.
                let prefix = if index == 1 {
                    format!("data: {{\"response\":{{{usage},\"output_text\":\"")
                } else {
                    format!("data: {{\"type\":\"{event_type}\",\"response\":{{\"output_text\":\"")
                };
                let suffix = if index == 1 {
                    format!("\"}},\"type\":\"{event_type}\"}}\r\n\n")
                } else {
                    // Also handle a complete final event without a trailing LF.
                    format!("\",{usage}}}}}")
                };
                let prefix = Bytes::from(prefix);
                let suffix = Bytes::from(suffix);
                let repeated = Bytes::from(vec![b'x'; 4096]);
                let chunks = 8193;
                let source_prefix = prefix.clone();
                let source_suffix = suffix.clone();
                let source_repeated = repeated.clone();
                let source = async_stream::stream! {
                    yield Ok(source_prefix);
                    for _ in 0..chunks {
                        yield Ok(source_repeated.clone());
                    }
                    yield Ok(source_suffix);
                };
                // A request is priced from the catalogue first; the test model
                // has no catalogue row.
                let db = Arc::new(
                    MockDatabase::new(DatabaseBackend::Postgres)
                        .append_query_results([Vec::<ai_provider_models::Model>::new()])
                        .append_query_results([vec![ai_usage_logs::Model {
                            cache_read_tokens: 0,
                            cache_write_tokens: 0,
                            id: 1,
                            timestamp: chrono::Utc::now(),
                            user_id: Some(42),
                            provider: "openai".into(),
                            model: "streaming-test-model".into(),
                            input_tokens: 74122,
                            output_tokens: 32989,
                            latency_ms: 0,
                            estimated_cost_microcents: 0,
                            status: 200,
                            is_streaming: true,
                            is_byok,
                            conversation_id: None,
                            tags: vec![],
                            request_id: None,
                            trace_id: None,
                            project_id: None,
                            token_id: None,
                            price_known: None,
                            write_id: None,
                        }]])
                        .into_connection(),
                );
                let mut wrapped = wrap_stream_with_usage_tracking(
                    Box::pin(source),
                    Arc::new(UsageService::new(db.clone())),
                    Some(42),
                    "openai".into(),
                    "streaming-test-model".into(),
                    Instant::now(),
                    is_byok,
                    AiRequestContext::default(),
                    UsageKind::Responses,
                    None,
                );
                let mut forwarded = 0;
                while let Some(chunk) = wrapped.next().await {
                    let chunk = chunk.expect("upstream bytes");
                    let expected = if forwarded == 0 {
                        &prefix
                    } else if forwarded <= chunks {
                        &repeated
                    } else {
                        &suffix
                    };
                    assert_eq!(&chunk, expected, "{event_type}, BYOK={is_byok}");
                    forwarded += 1;
                }
                assert_eq!(forwarded, chunks + 2);
                drop(wrapped);
                tokio::time::timeout(std::time::Duration::from_secs(2), async {
                    while Arc::strong_count(&db) > 1 {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("usage insert finished");
                let transactions = Arc::try_unwrap(db).unwrap().into_transaction_log();
                let inserts: Vec<_> = transactions
                    .iter()
                    .flat_map(|transaction| transaction.statements())
                    .filter(|statement| statement.sql.starts_with("INSERT"))
                    .collect();
                assert_eq!(inserts.len(), 1, "exactly one usage insert");
                let statement = inserts[0];
                assert!(statement.sql.starts_with("INSERT INTO \"ai_usage_logs\""));
                let values = &statement.values.as_ref().expect("insert bindings").0;
                assert_eq!(values[4], sea_orm::Value::BigInt(Some(74122)));
                assert_eq!(values[5], sea_orm::Value::BigInt(Some(32989)));
                // Cache read and write follow the token counts.
                assert_eq!(values[6], sea_orm::Value::BigInt(Some(0)));
                assert_eq!(values[7], sea_orm::Value::BigInt(Some(0)));
                assert_eq!(values[11], sea_orm::Value::Bool(Some(true)));
                assert_eq!(values[12], sea_orm::Value::Bool(Some(is_byok)));
            }
        }
    }

    #[test]
    fn test_extract_ai_context_empty_headers() {
        let headers = HeaderMap::new();
        let ctx = extract_ai_context(&headers);
        assert!(ctx.conversation_id.is_none());
        assert!(ctx.tags.is_empty());
        assert!(ctx.request_id.is_none());
        assert!(ctx.trace_id.is_none());
    }

    #[test]
    fn test_extract_ai_context_conversation_id() {
        let mut headers = HeaderMap::new();
        headers.insert("x-conversation-id", "conv_abc123".parse().unwrap());
        let ctx = extract_ai_context(&headers);
        assert_eq!(ctx.conversation_id.as_deref(), Some("conv_abc123"));
    }

    #[test]
    fn test_extract_ai_context_tags() {
        let mut headers = HeaderMap::new();
        headers.insert("x-tags", "agent:support, env:prod".parse().unwrap());
        let ctx = extract_ai_context(&headers);
        assert_eq!(ctx.tags, vec!["agent:support", "env:prod"]);
    }

    #[test]
    fn test_extract_ai_context_tags_trims_whitespace() {
        let mut headers = HeaderMap::new();
        headers.insert("x-tags", " foo , bar , baz ".parse().unwrap());
        let ctx = extract_ai_context(&headers);
        assert_eq!(ctx.tags, vec!["foo", "bar", "baz"]);
    }

    #[test]
    fn test_extract_ai_context_tags_filters_empty() {
        let mut headers = HeaderMap::new();
        headers.insert("x-tags", "foo,,bar,".parse().unwrap());
        let ctx = extract_ai_context(&headers);
        assert_eq!(ctx.tags, vec!["foo", "bar"]);
    }

    #[test]
    fn test_extract_ai_context_request_id() {
        let mut headers = HeaderMap::new();
        headers.insert("x-request-id", "req_xyz789".parse().unwrap());
        let ctx = extract_ai_context(&headers);
        assert_eq!(ctx.request_id.as_deref(), Some("req_xyz789"));
    }

    #[test]
    fn test_extract_ai_context_traceparent() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "traceparent",
            "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"
                .parse()
                .unwrap(),
        );
        let ctx = extract_ai_context(&headers);
        assert_eq!(
            ctx.trace_id.as_deref(),
            Some("0af7651916cd43dd8448eb211c80319c")
        );
    }

    #[test]
    fn test_extract_ai_context_invalid_traceparent() {
        let mut headers = HeaderMap::new();
        headers.insert("traceparent", "not-valid".parse().unwrap());
        let ctx = extract_ai_context(&headers);
        // "not-valid" split by '-': ["not", "valid"] -> nth(1) = "valid"
        assert_eq!(ctx.trace_id.as_deref(), Some("valid"));
    }

    #[test]
    fn test_extract_ai_context_all_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("x-conversation-id", "conv_123".parse().unwrap());
        headers.insert("x-tags", "agent:bot,tier:premium".parse().unwrap());
        headers.insert("x-request-id", "req_456".parse().unwrap());
        headers.insert(
            "traceparent",
            "00-abcdef1234567890abcdef1234567890-1234567890abcdef-01"
                .parse()
                .unwrap(),
        );
        let ctx = extract_ai_context(&headers);
        assert_eq!(ctx.conversation_id.as_deref(), Some("conv_123"));
        assert_eq!(ctx.tags, vec!["agent:bot", "tier:premium"]);
        assert_eq!(ctx.request_id.as_deref(), Some("req_456"));
        assert_eq!(
            ctx.trace_id.as_deref(),
            Some("abcdef1234567890abcdef1234567890")
        );
    }
}

#[cfg(test)]
mod list_models_tests;
#[cfg(test)]
mod usage_durability_tests;
