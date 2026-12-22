// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! This worker's host policy (ADR-135) on the agent routes that perform a
//! governed action.
//!
//! The control plane checks its own policy before it asks a worker for
//! anything. The worker checks its own here, so a control plane, or anyone
//! holding the agent's token, cannot make this machine do what its operator
//! denied. A refusal is a `403` whose body carries `host_policy_denied`,
//! which the control plane turns back into the same typed refusal it gives
//! for its own policy. A header repeats it for the terminal, whose refused
//! handshake may lose the body.

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;
use temps_host_policy::{
    HostCapability, HostPolicyDenialBody, HostPolicyDenied, LocalHostPolicy,
    HOST_POLICY_DENIED_HEADER,
};

/// The capability a group of routes performs, on this worker's policy.
#[derive(Clone)]
pub struct HostPolicyGate {
    policy: LocalHostPolicy,
    capability: HostCapability,
}

impl HostPolicyGate {
    pub fn new(policy: LocalHostPolicy, capability: HostCapability) -> Self {
        Self { policy, capability }
    }

    /// `Err` when this worker's policy denies the gate's capability.
    pub fn check(&self) -> Result<(), HostPolicyDenied> {
        self.policy.ensure_allowed(self.capability)
    }
}

/// The refusal a route answers when this worker's policy denies what it
/// was asked to do: a `403` in the agent's envelope, with the typed
/// `host_policy_denied` field the control plane reads back.
pub fn refusal(denied: &HostPolicyDenied, path: &str) -> Response {
    tracing::warn!(
        capability = denied.capability.as_str(),
        node = %denied.node,
        path = %path,
        "Refused by this worker's host policy"
    );
    let denial = HostPolicyDenialBody::from(denied);
    let header = denial.header_value();
    let mut response = (
        StatusCode::FORBIDDEN,
        Json(DeniedResponse {
            success: false,
            data: None,
            error: denied.to_string(),
            host_policy_denied: denial,
        }),
    )
        .into_response();
    if let Some(value) = header {
        response
            .headers_mut()
            .insert(HOST_POLICY_DENIED_HEADER, value);
    }
    response
}

/// The agent's error envelope, with the refusal in a field of its own.
#[derive(Serialize)]
struct DeniedResponse {
    success: bool,
    data: Option<()>,
    error: String,
    host_policy_denied: HostPolicyDenialBody,
}

/// Middleware: refuse before the route runs when this worker denies the
/// gate's capability.
pub async fn refuse_when_denied(
    State(gate): State<HostPolicyGate>,
    request: Request,
    next: Next,
) -> Response {
    match gate.check() {
        Ok(()) => next.run(request).await,
        Err(denied) => refusal(&denied, request.uri().path()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::routing::post;
    use axum::Router;
    use std::sync::Arc;
    use temps_host_policy::{ComposePins, HostPolicy};
    use tower::ServiceExt;

    fn app(policy: LocalHostPolicy) -> Router {
        Router::new().route(
            "/agent/containers/{id}/exec",
            post(|| async { "ran" }).layer(axum::middleware::from_fn_with_state(
                HostPolicyGate::new(policy, HostCapability::ContainerExec),
                refuse_when_denied,
            )),
        )
    }

    async fn call(app: Router) -> (StatusCode, String) {
        let response = app
            .oneshot(
                Request::post("/agent/containers/abc/exec")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).to_string())
    }

    #[tokio::test]
    async fn a_worker_without_the_file_runs_the_route() {
        let (status, body) = call(app(LocalHostPolicy::new(
            Arc::new(HostPolicy::unrestricted()),
            "worker-1",
        )))
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "ran");
    }

    #[tokio::test]
    async fn a_worker_that_denies_the_capability_refuses_with_a_typed_body() {
        let policy = LocalHostPolicy::new(
            Arc::new(HostPolicy::from_denials(
                [HostCapability::ContainerExec],
                ComposePins::default(),
            )),
            "worker-1",
        );
        let response = app(policy.clone())
            .oneshot(
                Request::post("/agent/containers/abc/exec")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let in_header = HostPolicyDenialBody::from_headers(response.headers())
            .and_then(HostPolicyDenialBody::into_denied)
            .expect("the refusal is in the header too");
        let (status, body) = call(app(policy)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["success"], false);
        let denial: HostPolicyDenialBody =
            serde_json::from_value(body["host_policy_denied"].clone()).unwrap();
        let denied = denial.into_denied().unwrap();
        assert_eq!(denied, in_header);
        assert_eq!(denied.capability, HostCapability::ContainerExec);
        assert_eq!(denied.node, "worker-1");
        assert!(body["error"].as_str().unwrap().contains("worker-1"));
    }
}
