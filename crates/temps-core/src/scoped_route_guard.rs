// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One check, before any management handler runs, that the project or node a
//! route is addressed to exists.
//!
//! Every `/projects/{id}/...` and `/nodes/{id}/...` handler used to decide on
//! its own whether to look its parent up first. Those that did not answered a
//! mistyped or deleted id with `200` and an empty list, or, on create, with a
//! `500` carrying the database's foreign-key error. Doing the lookup once, in
//! a layer in front of every route, gives all of them, and every route added
//! later, the same `404` naming the id.
//!
//! The layer sits on the admin router after authentication (see
//! `PluginManager::build_split_application`), and the decision of who is told
//! that a resource does not exist belongs to the [`ScopedRouteGuard`]
//! implementation, which can see the caller's credentials: an unauthenticated
//! caller still gets its `401` from the handler, and a credential confined to
//! another project its `403`, never a hint about which ids exist.

use std::sync::Arc;

use async_trait::async_trait;
use axum::{
    extract::Request,
    http::Extensions,
    middleware::Next,
    response::{IntoResponse, Response},
};

use crate::problemdetails::Problem;

/// The parent resource named by the first two segments of a management route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopedResource {
    /// `/projects/{id}/...`
    Project(i32),
    /// `/nodes/{id}/...`. Node `0` is the control plane, which has no row.
    Node(i32),
}

impl ScopedResource {
    /// The resource a request path is addressed to, if any.
    ///
    /// Accepts the path with or without the `/api` prefix, since the layer
    /// sees it stripped when the router is nested and in-process callers
    /// (AI tools, plugins) build their own. A second segment that is not an
    /// `i32` (`/projects/by-slug/...`, `/nodes/metrics/...`) is not an id and
    /// yields `None`; so does an id too large for `i32`, which the handler's
    /// own `Path` extractor already rejects with a 400. The id is
    /// percent-decoded first, as `Path` decodes it, so `%39%39` is id `99`.
    pub fn from_path(path: &str) -> Option<Self> {
        let path = path
            .strip_prefix("/api")
            .filter(|rest| rest.starts_with('/'))
            .unwrap_or(path);
        let mut segments = path.strip_prefix('/')?.split('/');
        let collection = segments.next()?;
        let id = percent_decoded(segments.next()?)?.parse::<i32>().ok()?;
        match collection {
            "projects" => Some(Self::Project(id)),
            "nodes" => Some(Self::Node(id)),
            _ => None,
        }
    }
}

/// `segment` with its `%XX` escapes decoded, or `None` when an escape is
/// malformed or the result is not UTF-8 (the handler's `Path` refuses those).
fn percent_decoded(segment: &str) -> Option<std::borrow::Cow<'_, str>> {
    if !segment.contains('%') {
        return Some(std::borrow::Cow::Borrowed(segment));
    }
    let bytes = segment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = segment
                .get(index + 1..index + 3)
                .filter(|hex| hex.bytes().all(|byte| byte.is_ascii_hexdigit()))?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok().map(std::borrow::Cow::Owned)
}

/// Decides whether a request addressed to a [`ScopedResource`] may reach its
/// handler.
///
/// Registered once in the service registry; when nothing is registered the
/// layer is not installed and every route behaves as its handler decides.
#[async_trait]
pub trait ScopedRouteGuard: Send + Sync {
    /// `Some(problem)` to answer the request with instead of running the
    /// handler (a `404` for a resource that does not exist), `None` to let it
    /// through. `extensions` are the request's, after authentication.
    async fn check(&self, resource: ScopedResource, extensions: &Extensions) -> Option<Problem>;
}

/// Middleware running `guard` for every request whose path names a
/// [`ScopedResource`]. Other requests pass straight through.
pub async fn guard_scoped_routes(
    guard: Arc<dyn ScopedRouteGuard>,
    request: Request,
    next: Next,
) -> Response {
    let Some(resource) = ScopedResource::from_path(request.uri().path()) else {
        return next.run(request).await;
    };
    match guard.check(resource, request.extensions()).await {
        Some(problem) => problem.into_response(),
        None => next.run(request).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::StatusCode, routing::get, Router};
    use tower::ServiceExt;

    #[test]
    fn project_and_node_ids_are_read_from_the_first_two_segments() {
        assert_eq!(
            ScopedResource::from_path("/projects/7/surveys"),
            Some(ScopedResource::Project(7))
        );
        assert_eq!(
            ScopedResource::from_path("/api/projects/7/surveys"),
            Some(ScopedResource::Project(7))
        );
        assert_eq!(
            ScopedResource::from_path("/projects/7"),
            Some(ScopedResource::Project(7))
        );
        assert_eq!(
            ScopedResource::from_path("/nodes/0/metrics/latest"),
            Some(ScopedResource::Node(0))
        );
        assert_eq!(
            ScopedResource::from_path("/api/nodes/12/metrics"),
            Some(ScopedResource::Node(12))
        );
    }

    #[test]
    fn a_percent_encoded_id_is_decoded_as_the_handler_decodes_it() {
        assert_eq!(
            ScopedResource::from_path("/projects/%39%39%39%39%39%39/surveys"),
            Some(ScopedResource::Project(999_999))
        );
        assert_eq!(
            ScopedResource::from_path("/api/nodes/4%32/metrics"),
            Some(ScopedResource::Node(42))
        );
        // Malformed escapes and non-numbers are left to the handler.
        for path in [
            "/projects/%3/x",
            "/projects/%zz1/x",
            "/projects/%+1/x",
            "/projects/%FF/x",
        ] {
            assert_eq!(ScopedResource::from_path(path), None, "{path}");
        }
    }

    #[test]
    fn paths_without_a_numeric_id_are_not_scoped() {
        for path in [
            "/projects",
            "/projects/",
            "/projects/by-slug/my-app",
            "/projects/statistics",
            "/nodes/metrics/cluster",
            "/nodes/ssh/enrollments",
            "/internal/nodes/3/heartbeat",
            "/apiprojects/3",
            "/projects/99999999999/surveys",
            "/environments/3",
            "",
        ] {
            assert_eq!(ScopedResource::from_path(path), None, "{path}");
        }
    }

    struct MissingProject(i32);

    #[async_trait]
    impl ScopedRouteGuard for MissingProject {
        async fn check(&self, resource: ScopedResource, _: &Extensions) -> Option<Problem> {
            (resource == ScopedResource::Project(self.0)).then(|| {
                crate::problemdetails::new(StatusCode::NOT_FOUND)
                    .with_detail(format!("Project {} not found", self.0))
            })
        }
    }

    async fn status(router: &Router, path: &str) -> StatusCode {
        router
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn the_guard_answers_before_the_handler_only_when_it_objects() {
        let guard: Arc<dyn ScopedRouteGuard> = Arc::new(MissingProject(404));
        let router = Router::new()
            .route("/projects/{id}/items", get(|| async { "ok" }))
            .route("/health", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn(move |req, next| {
                guard_scoped_routes(guard.clone(), req, next)
            }));

        assert_eq!(
            status(&router, "/projects/404/items").await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(status(&router, "/projects/1/items").await, StatusCode::OK);
        assert_eq!(status(&router, "/health").await, StatusCode::OK);
    }
}
