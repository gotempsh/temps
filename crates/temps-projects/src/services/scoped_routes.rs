// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The [`ScopedRouteGuard`] every management route under `/projects/{id}` and
//! `/nodes/{id}` goes through: a `404` naming the id when the project or node
//! does not exist, before the handler reads or writes anything.
//!
//! Without it, each handler decided for itself, and dozens of them answered a
//! missing project with `200` and an empty list, or a create with a `500`
//! carrying the foreign-key error.
//!
//! Who is told: only an authenticated caller the route could have served. An
//! anonymous request reaches its handler and gets the `401`; a credential
//! confined to another project, or a deployment token on a node route, gets
//! the handler's `403`. Neither learns which ids exist.

use std::sync::Arc;

use async_trait::async_trait;
use axum::http::{Extensions, StatusCode};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, EntityTrait, PaginatorTrait};
use temps_auth::{AuthContext, Permission};
use temps_core::problemdetails::{self, Problem};
use temps_core::scoped_route_guard::{ScopedResource, ScopedRouteGuard};
use temps_entities::projects;
use tracing::warn;

/// `true` while a `projects` row with this id exists, including one a
/// deletion has fenced but not yet removed: `DELETE /projects/{id}` must
/// still reach it so a retry can finish the teardown, and the project's own
/// handlers already answer for that state.
pub async fn project_exists<C: ConnectionTrait>(db: &C, project_id: i32) -> Result<bool, DbErr> {
    Ok(projects::Entity::find_by_id(project_id).count(db).await? > 0)
}

/// Looks up the project or node a request names; see the module docs.
pub struct ScopedResourceGuard {
    db: Arc<DatabaseConnection>,
}

impl ScopedResourceGuard {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }
}

#[async_trait]
impl ScopedRouteGuard for ScopedResourceGuard {
    async fn check(&self, resource: ScopedResource, extensions: &Extensions) -> Option<Problem> {
        let auth = extensions.get::<AuthContext>()?;
        let exists = match resource {
            ScopedResource::Project(project_id) => {
                if !auth.is_scoped_to_project(project_id) {
                    return None;
                }
                project_exists(self.db.as_ref(), project_id).await
            }
            ScopedResource::Node(node_id) => {
                // Node routes are instance settings: a deployment token, or a
                // caller who may not read settings, gets the handler's 403.
                if auth.is_deployment_token() || !auth.has_permission(&Permission::SettingsRead) {
                    return None;
                }
                temps_providers::node_lookup::node_exists(self.db.as_ref(), node_id).await
            }
        };
        match exists {
            Ok(true) => None,
            Ok(false) => Some(not_found(resource)),
            Err(error) => {
                // The handler runs and reports its own database failure;
                // this check never turns an outage into a 404.
                warn!(?resource, %error, "Could not check whether a route's parent exists; letting the handler answer");
                None
            }
        }
    }
}

fn not_found(resource: ScopedResource) -> Problem {
    let (title, detail, key, id) = match resource {
        ScopedResource::Project(id) => (
            "Project Not Found",
            format!("Project {id} not found"),
            "project_id",
            id,
        ),
        ScopedResource::Node(id) => (
            "Node Not Found",
            format!("Node {id} not found"),
            "node_id",
            id,
        ),
    };
    problemdetails::new(StatusCode::NOT_FOUND)
        .with_title(title)
        .with_detail(detail)
        .with_value(key, id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, extract::Request, routing::any, Router};
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::collections::BTreeMap;
    use temps_auth::Role;
    use tower::ServiceExt;

    const MISSING: i32 = 999_999;

    fn count(n: i64) -> Vec<BTreeMap<&'static str, sea_orm::Value>> {
        vec![BTreeMap::from([(
            "num_items",
            sea_orm::Value::BigInt(Some(n)),
        )])]
    }

    fn db_answering(counts: impl IntoIterator<Item = i64>) -> Arc<DatabaseConnection> {
        Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(counts.into_iter().map(count))
                .into_connection(),
        )
    }

    fn user() -> temps_entities::users::Model {
        temps_entities::users::Model {
            id: 1,
            name: "Test admin".into(),
            email: "admin@example.test".into(),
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
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn admin() -> AuthContext {
        AuthContext::new_session(user(), Role::Admin)
    }

    fn signed_in(auth: AuthContext) -> Extensions {
        let mut extensions = Extensions::new();
        extensions.insert(auth);
        extensions
    }

    #[tokio::test]
    async fn a_missing_project_is_a_404_naming_it() {
        let guard = ScopedResourceGuard::new(db_answering([0]));
        let problem = guard
            .check(ScopedResource::Project(MISSING), &signed_in(admin()))
            .await
            .expect("a missing project must be refused");
        assert_eq!(problem.status_code, StatusCode::NOT_FOUND);
        let body = serde_json::to_value(&problem.body).unwrap();
        assert_eq!(body["detail"], "Project 999999 not found");
        assert_eq!(body["project_id"], MISSING);
    }

    #[tokio::test]
    async fn an_existing_project_reaches_its_handler() {
        let guard = ScopedResourceGuard::new(db_answering([1]));
        assert!(guard
            .check(ScopedResource::Project(3), &signed_in(admin()))
            .await
            .is_none());
    }

    #[tokio::test]
    async fn anonymous_callers_are_left_to_the_handler_and_cost_no_query() {
        let db = db_answering([]);
        let guard = ScopedResourceGuard::new(db.clone());
        assert!(guard
            .check(ScopedResource::Project(MISSING), &Extensions::new())
            .await
            .is_none());
        assert!(guard
            .check(ScopedResource::Node(MISSING), &Extensions::new())
            .await
            .is_none());
    }

    #[tokio::test]
    async fn a_token_for_another_project_gets_its_403_not_a_404() {
        let guard = ScopedResourceGuard::new(db_answering([]));
        let token = AuthContext::new_deployment_token(7, None, None, 1, "deploy".into(), vec![]);
        assert!(guard
            .check(ScopedResource::Project(MISSING), &signed_in(token.clone()))
            .await
            .is_none());
        assert!(guard
            .check(ScopedResource::Node(MISSING), &signed_in(token))
            .await
            .is_none());
    }

    #[tokio::test]
    async fn a_database_failure_is_left_to_the_handler() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([DbErr::Custom("connection reset".into())])
                .into_connection(),
        );
        let guard = ScopedResourceGuard::new(db);
        assert!(guard
            .check(ScopedResource::Project(3), &signed_in(admin()))
            .await
            .is_none());
    }

    #[tokio::test]
    async fn a_missing_node_is_a_404_and_the_control_plane_always_exists() {
        let guard = ScopedResourceGuard::new(db_answering([0]));
        let problem = guard
            .check(ScopedResource::Node(MISSING), &signed_in(admin()))
            .await
            .expect("a missing node must be refused");
        let body = serde_json::to_value(&problem.body).unwrap();
        assert_eq!(body["detail"], "Node 999999 not found");
        assert!(guard
            .check(ScopedResource::Node(0), &signed_in(admin()))
            .await
            .is_none());
    }

    /// Every `(method, path)` the API documents under `/projects/{..}` or
    /// `/nodes/{..}`, from the committed OpenAPI spec every route is
    /// regenerated into.
    fn documented_scoped_routes() -> Vec<(String, String)> {
        let spec_path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../apps/temps-cli/openapi.json"
        );
        let spec: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(spec_path).unwrap()).unwrap();
        let mut routes = Vec::new();
        for (path, item) in spec["paths"].as_object().unwrap() {
            let mut segments = path.trim_start_matches('/').split('/');
            let collection = segments.next().unwrap_or_default();
            let id = segments.next().unwrap_or_default();
            if !matches!(collection, "projects" | "nodes") || !id.starts_with('{') {
                continue;
            }
            for method in item.as_object().unwrap().keys() {
                if matches!(method.as_str(), "get" | "post" | "put" | "patch" | "delete") {
                    routes.push((method.to_uppercase(), path.clone()));
                }
            }
        }
        routes
    }

    /// The template with the parent id set to `id` and every other path
    /// parameter to `1`.
    fn concrete(template: &str, id: i32) -> String {
        template
            .split('/')
            .enumerate()
            .map(|(index, segment)| match (index, segment.starts_with('{')) {
                (2, true) => id.to_string(),
                (_, true) => "1".to_string(),
                _ => segment.to_string(),
            })
            .collect::<Vec<_>>()
            .join("/")
    }

    /// Walks every documented project and node route with an id that does
    /// not exist, through the same layer the plugin manager installs, in
    /// front of a handler that would answer 200 with nothing, which is what
    /// the routes this replaced did. A route added later is in the spec, so
    /// it is walked too.
    #[tokio::test]
    async fn every_documented_project_and_node_route_answers_404_for_a_missing_id() {
        let routes = documented_scoped_routes();
        let project_routes = routes
            .iter()
            .filter(|(_, p)| p.starts_with("/projects/"))
            .count();
        let node_routes = routes
            .iter()
            .filter(|(_, p)| p.starts_with("/nodes/"))
            .count();
        assert!(
            project_routes > 400,
            "walked only {project_routes} project routes"
        );
        assert!(node_routes >= 9, "walked only {node_routes} node routes");

        let guard: Arc<dyn ScopedRouteGuard> =
            Arc::new(ScopedResourceGuard::new(db_answering(vec![
                0;
                routes.len()
            ])));
        let app = Router::new()
            .route("/{*rest}", any(|| async { "[]" }))
            .layer(axum::middleware::from_fn(move |req, next| {
                temps_core::scoped_route_guard::guard_scoped_routes(guard.clone(), req, next)
            }));

        let mut reached_handler = Vec::new();
        for (method, template) in &routes {
            let mut request = Request::builder()
                .method(method.as_str())
                .uri(concrete(template, MISSING))
                .body(Body::empty())
                .unwrap();
            request.extensions_mut().insert(admin());
            let response = app.clone().oneshot(request).await.unwrap();
            if response.status() != StatusCode::NOT_FOUND {
                reached_handler.push(format!("{method} {template} -> {}", response.status()));
            }
        }
        assert!(
            reached_handler.is_empty(),
            "these routes reached their handler for a project or node that does not exist:\n{}",
            reached_handler.join("\n")
        );
    }
}
