// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Public webhook ingestion handler. Mounted OUTSIDE the authenticated
//! tree — the only thing that proves the request is legitimate is the
//! signing-secret verification performed by the provider adapter.
//!
//! Design notes:
//!   * No `RequireAuth` extractor — Stripe can't send a bearer token.
//!   * The `path_token` in the URL is unguessable (256 bits of entropy)
//!     but it is not the auth mechanism — it just routes the request
//!     to the right integration. Signature verification is what really
//!     authenticates the call.
//!   * Body is read as raw `Bytes` (not parsed as JSON) because the HMAC
//!     is computed over the exact byte sequence Stripe sent. We cap at
//!     1 MiB to keep a rogue sender from OOM-ing the server.
//!   * We always return 2xx (or 4xx for a broken secret) so Stripe does
//!     not retry forever. Duplicates and unknown event types count as
//!     success.
//!   * An integration whose signing secret is not saved yet answers 409 and
//!     stores nothing. Providers treat any non-2xx as a failed delivery and
//!     retry it (Stripe: up to three days in live mode), so events sent
//!     before the secret is saved still arrive. It is not a 5xx because
//!     nothing failed here, and an unauthenticated caller must not be able
//!     to raise server errors at will. It tells whoever holds the 256-bit
//!     URL only that setup is unfinished, which is what the person reading
//!     the provider's delivery log needs to know.

use std::sync::Arc;

use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::post,
    Json, Router,
};
use bytes::Bytes;
use serde::Serialize;
use temps_core::error_builder::ErrorBuilder;
use temps_core::problemdetails::Problem;
use tracing::{debug, error, warn};

use crate::error::RevenueError;
use crate::providers::ProviderError;
use crate::service::ingestion::IngestOutcome;
use crate::service::RevenueIngestionService;

/// 1 MiB. Stripe webhook payloads are a few kB; the cap is purely a
/// defensive guard.
const MAX_BODY_BYTES: usize = 1024 * 1024;

pub struct PublicState {
    pub ingestion: Arc<RevenueIngestionService>,
}

impl PublicState {
    pub fn new(ingestion: Arc<RevenueIngestionService>) -> Self {
        Self { ingestion }
    }
}

#[derive(Debug, Serialize)]
struct WebhookAck {
    status: &'static str,
    ingested: usize,
}

/// Receive a provider webhook. URL shape:
/// `POST /webhooks/revenue/{provider}/{path_token}`
async fn receive_webhook(
    State(state): State<Arc<PublicState>>,
    Path((provider, path_token)): Path<(String, String)>,
    req: Request<Body>,
) -> impl IntoResponse {
    let (parts, body) = req.into_parts();
    let headers: HeaderMap = parts.headers;

    let body_bytes = match read_capped_body(body).await {
        Ok(b) => b,
        Err(status) => return status.into_response(),
    };

    match state
        .ingestion
        .ingest(&provider, &path_token, headers, body_bytes)
        .await
    {
        Ok(IngestOutcome::Ingested(n)) => (
            StatusCode::OK,
            Json(WebhookAck {
                status: "ingested",
                ingested: n,
            }),
        )
            .into_response(),
        Ok(IngestOutcome::Duplicate) => (
            StatusCode::OK,
            Json(WebhookAck {
                status: "duplicate",
                ingested: 0,
            }),
        )
            .into_response(),
        Ok(IngestOutcome::Ignored) => (
            StatusCode::ACCEPTED,
            Json(WebhookAck {
                status: "ignored",
                ingested: 0,
            }),
        )
            .into_response(),
        Err(err) => webhook_error_response(err),
    }
}

async fn read_capped_body(body: Body) -> Result<Bytes, StatusCode> {
    match axum::body::to_bytes(body, MAX_BODY_BYTES).await {
        Ok(b) => Ok(b),
        Err(e) => {
            warn!(error = %e, "rejected oversized webhook body");
            Err(StatusCode::PAYLOAD_TOO_LARGE)
        }
    }
}

fn webhook_error_response(err: RevenueError) -> axum::response::Response {
    match &err {
        // 404: wrong or rotated token — Stripe will eventually stop
        // retrying after enough failures.
        RevenueError::IntegrationNotFoundByToken | RevenueError::IntegrationNotFound { .. } => {
            StatusCode::NOT_FOUND.into_response()
        }
        // 410 Gone — disabled integration. Stripe interprets this as
        // "stop retrying".
        RevenueError::IntegrationDisabled { .. } => StatusCode::GONE.into_response(),
        // 409: nothing can be verified until the signing secret is saved.
        RevenueError::SigningSecretMissing { integration_id } => {
            debug!(integration_id, "refused a webhook: no signing secret yet");
            signing_secret_missing_problem().into_response()
        }
        // 400: mismatched provider in URL vs stored integration.
        RevenueError::ProviderMismatch { .. } => StatusCode::BAD_REQUEST.into_response(),
        // 400: unknown provider (e.g. old URL after we removed an adapter).
        RevenueError::UnknownProvider { .. } => StatusCode::BAD_REQUEST.into_response(),
        // Provider-layer errors map to the most appropriate HTTP code.
        RevenueError::Provider { source, .. } => provider_status(source).into_response(),
        // Internal — log and 500. The management-only variants cannot come
        // out of ingestion; they are listed so a new variant forces a choice.
        RevenueError::DuplicateIntegration { .. }
        | RevenueError::IntegrationAwaitingSecret { .. }
        | RevenueError::Validation { .. }
        | RevenueError::EncryptionFailed { .. }
        | RevenueError::DecryptionFailed { .. }
        | RevenueError::RandomnessFailed { .. }
        | RevenueError::Database(_) => {
            error!("webhook internal error: {}", err);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Carries no integration or project identifier: the caller is not
/// authenticated.
fn signing_secret_missing_problem() -> Problem {
    ErrorBuilder::new(StatusCode::CONFLICT)
        .type_("https://temps.sh/probs/revenue-signing-secret-missing")
        .title("Signing Secret Not Set")
        .detail(
            "This webhook URL has no signing secret yet, so the delivery cannot be verified and \
             was not recorded. Save the provider's signing secret in Temps, then send it again.",
        )
        .build()
}

fn provider_status(err: &ProviderError) -> StatusCode {
    match err {
        ProviderError::MissingHeader { .. }
        | ProviderError::MalformedHeader
        | ProviderError::MalformedPayload { .. }
        | ProviderError::ReplayExpired => StatusCode::BAD_REQUEST,
        ProviderError::InvalidSignature => StatusCode::UNAUTHORIZED,
        ProviderError::EmptySigningSecret => StatusCode::CONFLICT,
    }
}

pub fn configure_public_routes() -> Router<Arc<PublicState>> {
    Router::new().route(
        "/webhooks/revenue/{provider}/{path_token}",
        post(receive_webhook),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn answer(err: RevenueError) -> (StatusCode, String, String) {
        let response = webhook_error_response(err);
        let status = response.status();
        let content_type = response
            .headers()
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            content_type,
            String::from_utf8_lossy(&body).into_owned(),
        )
    }

    #[tokio::test]
    async fn a_missing_secret_answers_a_typed_409_without_identifiers() {
        let (status, content_type, body) = answer(RevenueError::SigningSecretMissing {
            integration_id: 98765,
        })
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(content_type.contains("problem+json"), "{content_type}");
        assert!(body.contains("revenue-signing-secret-missing"), "{body}");
        assert!(!body.contains("98765"), "{body}");
    }

    #[tokio::test]
    async fn a_provider_handed_an_empty_secret_is_refused_too() {
        let (status, _, _) = answer(RevenueError::Provider {
            integration_id: 1,
            source: ProviderError::EmptySigningSecret,
        })
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn a_wrong_signature_still_answers_401() {
        let (status, _, body) = answer(RevenueError::Provider {
            integration_id: 1,
            source: ProviderError::InvalidSignature,
        })
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(body.is_empty());
    }
}
