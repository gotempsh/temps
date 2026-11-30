// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Where the console frames a plugin's page.
use super::*;

/// The address of a plugin's page, for the browser session that asked.
#[derive(Debug, Serialize, ToSchema)]
pub struct PluginPageResponse {
    /// The path to frame. It carries a ticket that stands in for the
    /// caller's session below this plugin only, because the page runs with
    /// an origin of its own and gets no session cookie. It is valid for
    /// some hours and ends when the session does.
    #[schema(example = "/api/x/reports/~Zm9v.../ui/")]
    pub path: String,
}

/// The browser session a page is opened for.
///
/// A page is something a person looks at in the console. An API key or a
/// token calls the plugin's routes directly and has no session a ticket
/// could stand in for.
fn require_browser_session(auth: &temps_auth::AuthContext, name: &str) -> Result<i32, Problem> {
    auth.session_id().ok_or_else(|| {
        temps_core::problemdetails::new(StatusCode::FORBIDDEN)
            .with_title("Browser Session Required")
            .with_detail(format!(
                "The page of plugin '{name}' is opened from a signed-in browser. An API key or a token calls the plugin's routes directly, below /api/x/{name}/"
            ))
    })
}

/// The address to frame a plugin's page at.
///
/// Anyone signed in may open a plugin's page, as anyone signed in may call a
/// plugin's routes; what they may do there is the plugin's to decide. A
/// plugin that cannot serve its page now is answered with why, so the
/// console says that in place of the frame.
///
/// Nothing is written and the answer is a credential, so it is neither
/// audited nor cached.
#[utoipa::path(
    tag = "External Plugins",
    post,
    path = "/x/plugins/{name}/page",
    operation_id = "open_plugin_page",
    params(("name" = String, Path, description = "The plugin's name")),
    responses(
        (status = 200, description = "Where to frame the plugin's page", body = PluginPageResponse),
        (status = 400, description = "Invalid plugin name", body = temps_core::ProblemDetails),
        (status = 401, description = "Unauthorized", body = temps_core::ProblemDetails),
        (status = 403, description = "The caller is not a browser session", body = temps_core::ProblemDetails),
        (status = 500, description = "The address could not be prepared", body = temps_core::ProblemDetails),
        (status = 503, description = "The plugin cannot serve its page now: it is disabled, waits for an update to be approved, is not added or cannot be reached", body = temps_core::ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
pub(super) async fn open_plugin_page(
    RequireAuth(auth): RequireAuth,
    State(state): State<ExternalPluginsAppState>,
    Path(name): Path<String>,
) -> Result<impl axum::response::IntoResponse, Problem> {
    let session_id = require_browser_session(&auth, &name)?;
    let path = state
        .service
        .page_path(&name, session_id)
        .await
        .map_err(|error| {
            if matches!(error, ExternalPluginsError::PageTicket(_)) {
                tracing::error!(plugin = %name, error = %error, "Could not prepare the address of a plugin's page");
            }
            service_problem(&error)
        })?;
    Ok((
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(PluginPageResponse { path }),
    ))
}

#[cfg(test)]
mod tests {
    use super::super::services::add_service_plugin;
    use super::super::services::tests::{add, state_on};
    use super::super::tests::{metadata, test_state, test_user, user_auth, RecordingAuditLogger};
    use super::*;
    use crate::manager::services::tests::{platform, serve_plugin, SECRET};
    use axum::response::IntoResponse;
    use temps_auth::permissions::Role;
    use tower::ServiceExt;

    async fn problem_of(problem: Problem) -> (StatusCode, serde_json::Value) {
        let response = problem.into_response();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("problem body");
        (status, serde_json::from_slice(&body).expect("problem json"))
    }

    fn page_key() -> Arc<temps_core::CookieCrypto> {
        Arc::new(temps_core::CookieCrypto::from_bytes(&[7u8; 32]))
    }

    async fn refused(
        auth: RequireAuth,
        state: ExternalPluginsAppState,
        name: &str,
    ) -> (StatusCode, serde_json::Value) {
        match open_plugin_page(auth, State(state), Path(name.to_string())).await {
            Ok(_) => panic!("the page of '{name}' must not be opened"),
            Err(problem) => problem_of(problem).await,
        }
    }

    #[test]
    fn the_page_route_and_its_schema_are_in_the_openapi_document() {
        let spec = serde_json::to_value(ExternalPluginsApiDoc::openapi()).expect("spec");
        let page = &spec["paths"]["/x/plugins/{name}/page"]["post"];
        for status in ["200", "400", "401", "403", "500", "503"] {
            assert!(page["responses"][status].is_object(), "{status}");
        }
        assert!(
            spec["components"]["schemas"]["PluginPageResponse"]["properties"]["path"].is_object()
        );
    }

    #[tokio::test]
    async fn opening_a_page_requires_a_caller() {
        let response = configure_routes()
            .with_state(test_state())
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/x/plugins/reports/page")
                    .body(axum::body::Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_page_is_opened_for_a_browser_session_only() {
        let state = test_state();
        state.service.set_actor_crypto(page_key()).await;

        // An API key has no session a ticket could stand in for, whatever
        // its role.
        let api_key = RequireAuth(temps_auth::AuthContext::new_api_key(
            test_user(1),
            Some(Role::PlatformAdmin),
            None,
            "ci".to_string(),
            9,
        ));
        let (status, problem) = refused(api_key, state.clone(), "reports").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
        assert!(
            problem["detail"].as_str().is_some_and(
                |detail| detail.contains("'reports'") && detail.contains("signed-in browser")
            ),
            "{problem}"
        );
    }

    #[tokio::test]
    async fn a_page_that_cannot_be_opened_says_why() {
        // Before the console installed the key pages are opened with.
        let starting = test_state();
        let (status, problem) = refused(user_auth(Role::User), starting, "reports").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{problem}");
        assert_eq!(problem["title"], "Temps Is Still Starting");

        let state = test_state();
        state.service.set_actor_crypto(page_key()).await;

        // A plugin Temps cannot reach: the reason is the one a request to
        // the plugin would be answered with.
        let (status, problem) = refused(user_auth(Role::User), state.clone(), "reports").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{problem}");
        assert_eq!(problem["title"], "Plugin Unavailable");
        assert_eq!(problem["detail"], "Plugin 'reports' is not installed.");

        let (status, _) = refused(user_auth(Role::User), state, "Not A Name").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_member_gets_the_address_of_a_running_plugin_s_page() {
        let Some(platform) = platform("opening a plugin's page over the API").await else {
            return;
        };
        let plugin = serve_plugin("reports", SECRET);
        let binding = platform.service("reports-service").await;
        platform.deploy(binding, plugin.port).await;
        platform.user(1).await;
        let state = state_on(&platform, Arc::new(RecordingAuditLogger::default())).await;
        state.service.set_actor_crypto(page_key()).await;
        let (status, _) = add_service_plugin(
            user_auth(Role::PlatformAdmin),
            State(state.clone()),
            metadata(),
            add(binding),
        )
        .await
        .expect("a deployed plugin service is added");
        assert_eq!(status, StatusCode::CREATED);

        let response = open_plugin_page(
            user_auth(Role::User),
            State(state),
            Path("reports".to_string()),
        )
        .await
        .expect("the page of a running plugin is opened")
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[axum::http::header::CACHE_CONTROL],
            "no-store",
            "the address is a credential"
        );
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("body");
        let page: serde_json::Value = serde_json::from_slice(&body).expect("json");
        let path = page["path"].as_str().expect("a path");
        assert_eq!(
            temps_auth::plugin_page::ticket_in_path(path).map(|(plugin, _)| plugin),
            Some("reports"),
            "{path}"
        );
        assert!(path.ends_with("/ui/"), "{path}");
    }
}
