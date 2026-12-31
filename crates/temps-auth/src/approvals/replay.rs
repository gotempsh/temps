// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Runs an approved request by sending the stored request through the API
//! router again.
//!
//! The request is the one the requester sent: same method, same path, same
//! body bytes. It carries the approver's [`AuthContext`], so every permission
//! check in the handler runs against the person who approved it, and an
//! [`ApprovedChange`] that opens the approval gate for that one action.
//! Neither can be supplied by an HTTP client; both travel as request
//! extensions set here.

use std::sync::OnceLock;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use temps_core::{ApprovedChange, IssuedCredential, ReplayableRequest};
use tower::ServiceExt as _;

use crate::context::AuthContext;

/// Most of a failed run's response that is read to explain the failure.
const MAX_FAILURE_BODY_BYTES: usize = 64 * 1024;
/// Longest failure explanation kept on the request.
const MAX_ERROR_CHARS: usize = 1000;

/// The API router approvals are run through, set once the server has built
/// it. Until then an approval answers that it cannot run yet.
#[derive(Default)]
pub struct ApprovalReplayHandle {
    router: OnceLock<Router>,
}

impl ApprovalReplayHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// Connect the router. The first call wins; the router is built once.
    pub fn set(&self, router: Router) {
        if self.router.set(router).is_err() {
            tracing::warn!("Approval replay router was already set; keeping the first one");
        }
    }

    pub(crate) fn router(&self) -> Option<Router> {
        self.router.get().cloned()
    }
}

/// How a run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReplayOutcome {
    /// What the request answered. `None` when it did not answer in time, so
    /// whether the change took effect is not known.
    pub status: Option<StatusCode>,
    /// Why it failed, from the response's problem details. `None` on success.
    pub error: Option<String>,
    /// A credential the change made, for the approver alone.
    pub issued: Option<IssuedCredential>,
}

impl ReplayOutcome {
    pub fn succeeded(&self) -> bool {
        self.status.is_some_and(|status| status.is_success())
    }
}

/// Send `stored` through `router` as `approver`, carrying `approved`.
pub(crate) async fn run_approved_request(
    router: Router,
    stored: &ReplayableRequest,
    approver: AuthContext,
    approved: ApprovedChange,
) -> ReplayOutcome {
    let mut builder = Request::builder()
        .method(stored.method.clone())
        .uri(stored.uri.as_str());
    if !stored.body.is_empty() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    let mut request = match builder.body(Body::from(stored.body.clone())) {
        Ok(request) => request,
        Err(error) => {
            return ReplayOutcome {
                status: Some(StatusCode::BAD_REQUEST),
                error: Some(format!("The stored request could not be rebuilt: {error}")),
                issued: None,
            };
        }
    };
    request.extensions_mut().insert(approver);
    request.extensions_mut().insert(approved);

    let mut response = match router.oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    };
    let status = response.status();
    if status.is_success() {
        return ReplayOutcome {
            status: Some(status),
            error: None,
            issued: response.extensions_mut().remove::<IssuedCredential>(),
        };
    }
    let error = match axum::body::to_bytes(response.into_body(), MAX_FAILURE_BODY_BYTES).await {
        Ok(body) => failure_text(status, &body),
        Err(_) => format!("The change answered HTTP {}", status.as_u16()),
    };
    ReplayOutcome {
        status: Some(status),
        error: Some(error),
        issued: None,
    }
}

/// The title and detail of a problem-details body, or the status alone.
fn failure_text(status: StatusCode, body: &[u8]) -> String {
    #[derive(serde::Deserialize)]
    struct ProblemText {
        title: Option<String>,
        detail: Option<String>,
    }
    let text = match serde_json::from_slice::<ProblemText>(body) {
        Ok(ProblemText {
            title: Some(title),
            detail: Some(detail),
        }) => format!("{title}: {detail}"),
        Ok(ProblemText {
            title: Some(text),
            detail: None,
        })
        | Ok(ProblemText {
            title: None,
            detail: Some(text),
        }) => text,
        Ok(ProblemText {
            title: None,
            detail: None,
        })
        | Err(_) => String::new(),
    };
    let text = if text.trim().is_empty() {
        format!("The change answered HTTP {}", status.as_u16())
    } else {
        format!("{text} (HTTP {})", status.as_u16())
    };
    text.chars().take(MAX_ERROR_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_text_prefers_the_problem_title_and_detail() {
        let body = br#"{"title":"Policy changed","detail":"Refresh and retry","status":409}"#;
        assert_eq!(
            failure_text(StatusCode::CONFLICT, body),
            "Policy changed: Refresh and retry (HTTP 409)"
        );
    }

    #[test]
    fn failure_text_falls_back_to_the_status() {
        assert_eq!(
            failure_text(StatusCode::BAD_GATEWAY, b"<html>bad gateway</html>"),
            "The change answered HTTP 502"
        );
        assert_eq!(
            failure_text(StatusCode::FORBIDDEN, b"{}"),
            "The change answered HTTP 403"
        );
    }

    #[test]
    fn failure_text_is_bounded() {
        let body = serde_json::to_vec(&serde_json::json!({
            "title": "t",
            "detail": "d".repeat(5000),
        }))
        .unwrap();
        assert_eq!(
            failure_text(StatusCode::BAD_REQUEST, &body).chars().count(),
            MAX_ERROR_CHARS
        );
    }
}
