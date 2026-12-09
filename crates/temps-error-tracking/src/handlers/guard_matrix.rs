// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Test helper: send every route of a handler module through its real router
//! with one credential, and check each answers with the expected status and,
//! for a refusal, an RFC 7807 Problem Details body. One table per module
//! covers 401 without a credential, 403 with the wrong role or permission,
//! and 403 with a credential scoped to another project.

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use temps_authz::{ApiKeyScope, AuthContext, Permission, Role};
use tower::ServiceExt;

use crate::handlers::group_workflow_handler::tests::{metadata, test_user};

/// One request: its method, URI and JSON body (`{}` when it takes none).
#[derive(Clone)]
pub(crate) struct Call {
    pub method: &'static str,
    pub uri: String,
    pub body: &'static str,
}

impl Call {
    pub(crate) fn new(method: &'static str, uri: impl Into<String>, body: &'static str) -> Self {
        Self {
            method,
            uri: uri.into(),
            body,
        }
    }
}

/// Send each call with `auth` (none when `None`) and check every response has
/// `status`. A 401 or 403 must be Problem Details with a title (and the
/// same status, when the body names one).
pub(crate) async fn expect_each(
    router: &Router,
    calls: &[Call],
    auth: Option<&AuthContext>,
    status: StatusCode,
) {
    for call in calls {
        let mut request = Request::builder()
            .method(call.method)
            .uri(&call.uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(call.body))
            .expect("a valid request");
        if let Some(auth) = auth {
            request.extensions_mut().insert(auth.clone());
        }
        request.extensions_mut().insert(metadata());
        let response = router
            .clone()
            .oneshot(request)
            .await
            .expect("the router answers");
        let what = format!("{} {}", call.method, call.uri);
        assert_eq!(response.status(), status, "{what}");
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            let content_type = response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string();
            assert!(
                content_type.starts_with("application/problem+json"),
                "{what}: content type {content_type:?}"
            );
            let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .expect("a body");
            let problem: serde_json::Value =
                serde_json::from_slice(&bytes).expect("a JSON problem");
            // `status` is optional in RFC 7807; when present it must agree.
            if !problem["status"].is_null() {
                assert_eq!(problem["status"], status.as_u16(), "{what}: {problem}");
            }
            assert!(problem["title"].is_string(), "{what}: {problem}");
        }
    }
}

/// An API key holding only `permissions`, scoped to `project` when given.
pub(crate) fn api_key(permissions: Vec<Permission>, project: Option<i32>) -> AuthContext {
    let user = test_user(41, Role::Admin)
        .user
        .clone()
        .expect("a session has a user");
    AuthContext::new_api_key(
        user,
        None,
        Some(permissions),
        "guard-matrix".to_string(),
        41,
    )
    .with_api_key_scope(project.map(|project_id| ApiKeyScope {
        project_id,
        environment_id: None,
    }))
}

/// A key that may read and write error tracking, but only in `project`.
pub(crate) fn other_project_key(project: i32) -> AuthContext {
    api_key(
        vec![
            Permission::ErrorTrackingRead,
            Permission::ErrorTrackingWrite,
            Permission::SystemRead,
        ],
        Some(project),
    )
}

/// A key without any error-tracking permission.
pub(crate) fn no_error_tracking_key() -> AuthContext {
    api_key(vec![Permission::ProjectsRead], None)
}

/// A signed-in reader: may read error tracking, not change it.
pub(crate) fn reader() -> AuthContext {
    test_user(42, Role::Reader)
}
