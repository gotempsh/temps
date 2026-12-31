// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Tests of the authentication middleware.

use std::sync::{Arc, Mutex};

use axum::extract::Extension;
use axum::http::StatusCode;
use axum::middleware::from_fn;
use axum::routing::get;
use axum::Router;
use chrono::Utc;
use temps_core::problemdetails::PermissionDenialKind;
use temps_core::{AuditLogger, AuditOperation};
use temps_entities::deployment_tokens::DeploymentTokenPermission;
use temps_entities::users;
use tower::ServiceExt;

use super::*;
use crate::permissions::{Permission, Role};

#[derive(Default)]
struct WorkflowRecordingLogger {
    records: Mutex<Vec<serde_json::Value>>,
}

#[async_trait::async_trait]
impl AuditLogger for WorkflowRecordingLogger {
    async fn create_audit_log(
        &self,
        operation: &dyn AuditOperation,
    ) -> temps_core::AuditResult<()> {
        self.records
            .lock()
            .map_err(|_| {
                temps_core::AuditError::write(
                    operation.operation_type(),
                    "workflow logger lock poisoned",
                )
            })?
            .push(
                serde_json::from_str(&operation.serialize()?)
                    .expect("audit operation serializes to valid JSON"),
            );
        Ok(())
    }
}

fn test_user() -> users::Model {
    let now = Utc::now();
    users::Model {
        id: 42,
        name: "User-chosen name must not leak".to_string(),
        email: "private@example.com".to_string(),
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
    }
}

fn event_from(response: &Response) -> Option<PermissionDenialEvent> {
    permission_denial_event(
        response,
        SafePrincipal::anonymous(),
        "GET".to_string(),
        "/projects/{project_id}".to_string(),
        Some("203.0.113.5".to_string()),
        "test-agent".to_string(),
    )
}

#[test]
fn denial_user_agent_is_utf8_safely_byte_bounded() {
    let oversized = format!("{}{}", "a".repeat(MAX_AUDIT_USER_AGENT_BYTES - 1), "éé");
    let bounded = bounded_audit_user_agent(&oversized);

    assert!(bounded.len() <= MAX_AUDIT_USER_AGENT_BYTES);
    assert!(bounded.is_char_boundary(bounded.len()));
    assert_eq!(bounded, "a".repeat(MAX_AUDIT_USER_AGENT_BYTES - 1));
}

#[test]
fn marked_guard_403_becomes_an_audit_event() {
    let response = temps_core::error_builder::ErrorBuilder::new(StatusCode::FORBIDDEN)
        .permission_denial(
            PermissionDenialKind::InsufficientPermission,
            Some("projects:write".to_string()),
        )
        .build()
        .into_response();

    let event = event_from(&response).expect("marked guard denial should be audited");
    assert_eq!(event.denial_kind, "insufficient_permission");
    assert_eq!(event.required_permission.as_deref(), Some("projects:write"));
    assert_eq!(event.route, "/projects/{project_id}");
}

#[test]
fn delegated_auth_context_is_used_for_denial_attribution() {
    let auth = crate::context::AuthContext::new_api_key(
        test_user(),
        Some(Role::User),
        Some(vec![Permission::ProjectsRead]),
        "delegated-plugin-key".to_string(),
        99,
    );
    let mut request = Request::new(axum::body::Body::empty());
    request.extensions_mut().insert(auth);

    let principal = safe_principal_for_request(&request, None);
    let response = temps_core::error_builder::ErrorBuilder::new(StatusCode::FORBIDDEN)
        .permission_denial(
            PermissionDenialKind::InsufficientPermission,
            Some("projects:write".to_string()),
        )
        .build()
        .into_response();
    let event = permission_denial_event(
        &response,
        principal,
        "POST".to_string(),
        "/projects".to_string(),
        None,
        "plugin-channel".to_string(),
    )
    .expect("delegated permission denial should be audited");

    assert_eq!(event.principal.user_id, Some(42));
    assert_eq!(event.principal.source, AuthSourceKind::ApiKey);
    assert_eq!(event.principal.credential_id, Some(99));
}

#[test]
fn authenticated_credential_takes_precedence_over_delegated_context() {
    let mut delegated_user = test_user();
    delegated_user.id = 7;
    let delegated = crate::context::AuthContext::new_api_key(
        delegated_user,
        Some(Role::User),
        Some(vec![Permission::ProjectsRead]),
        "delegated-key".to_string(),
        70,
    );
    let authenticated = crate::context::AuthContext::new_session(test_user(), Role::Admin);
    let mut request = Request::new(axum::body::Body::empty());
    request.extensions_mut().insert(delegated);

    let principal = safe_principal_for_request(&request, Some(&authenticated));

    assert_eq!(principal.user_id, Some(42));
    assert_eq!(principal.source, AuthSourceKind::Session);
    assert_eq!(principal.credential_id, None);
}

#[tokio::test(start_paused = true)]
async fn guard_response_flows_through_middleware_recorder_to_audit_logger() {
    async fn guarded_handler(
        Extension(auth): Extension<crate::context::AuthContext>,
    ) -> Result<StatusCode, temps_core::problemdetails::Problem> {
        crate::permission_guard!(auth, ProjectsWrite);
        Ok(StatusCode::OK)
    }

    let auth = crate::context::AuthContext::new_api_key(
        test_user(),
        Some(Role::User),
        Some(vec![Permission::ProjectsRead]),
        "workflow-key".to_string(),
        99,
    );
    let principal = safe_principal(&auth);
    let response = Router::new()
        .route("/projects/{project_id}", get(guarded_handler))
        .layer(Extension(auth))
        .oneshot(
            Request::builder()
                .uri("/projects/7")
                .body(axum::body::Body::empty())
                .expect("workflow request should build"),
        )
        .await
        .expect("guarded router should respond");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let logger = Arc::new(WorkflowRecordingLogger::default());
    let recorder = PermissionDenialRecorder::new(logger.clone());
    record_permission_denial_response(
        recorder.as_ref(),
        &response,
        principal,
        "GET".to_string(),
        "/projects/{project_id}".to_string(),
        Some("203.0.113.5".to_string()),
        "workflow-agent".to_string(),
    );

    // Let the worker arm its aggregation window, then advance to its flush.
    tokio::task::yield_now().await;
    tokio::time::advance(std::time::Duration::from_secs(61)).await;
    tokio::task::yield_now().await;

    let records = logger.records.lock().expect("workflow logger lock");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["denial_kind"], "insufficient_permission");
    assert_eq!(records[0]["required_permission"], "projects:write");
    assert_eq!(records[0]["route"], "/projects/{project_id}");
}

#[test]
fn generic_business_403_is_ignored() {
    let response = StatusCode::FORBIDDEN.into_response();
    assert!(event_from(&response).is_none());
}

#[test]
fn marked_non_403_is_ignored() {
    let response = temps_core::problemdetails::new(StatusCode::BAD_REQUEST)
        .with_permission_denial(PermissionDenialKind::ProjectAccess, None)
        .into_response();
    assert!(event_from(&response).is_none());
}

#[test]
fn safe_principal_keeps_only_source_kind_and_opaque_ids() {
    let api_key = crate::context::AuthContext::new_api_key(
        test_user(),
        Some(Role::User),
        Some(vec![Permission::ProjectsRead]),
        "user-chosen key name".to_string(),
        99,
    );
    let principal = safe_principal(&api_key);
    assert_eq!(principal.user_id, Some(42));
    assert_eq!(principal.source, AuthSourceKind::ApiKey);
    assert_eq!(principal.credential_id, Some(99));

    let token = crate::context::AuthContext::new_deployment_token(
        7,
        None,
        None,
        123,
        "user-chosen deployment token name".to_string(),
        vec![DeploymentTokenPermission::AnalyticsRead],
    );
    let principal = safe_principal(&token);
    assert_eq!(principal.user_id, None);
    assert_eq!(principal.source, AuthSourceKind::DeploymentToken);
    assert_eq!(principal.credential_id, Some(123));
}

#[test]
fn missing_matched_path_never_falls_back_to_raw_uri() {
    let request = Request::builder()
        .uri("/projects/secret-project?token=secret")
        .body(axum::body::Body::empty())
        .expect("test request should build");
    assert_eq!(matched_route_template(&request), "unmatched");
}

#[tokio::test]
async fn matched_route_uses_axum_template_instead_of_concrete_uri() {
    #[derive(Clone)]
    struct CapturedRoute(String);

    async fn capture_route(req: Request, next: Next) -> Response {
        let route = matched_route_template(&req);
        let mut response = next.run(req).await;
        response.extensions_mut().insert(CapturedRoute(route));
        response
    }

    let app = Router::new()
        .route("/projects/{project_id}", get(|| async { "ok" }))
        .layer(from_fn(capture_route));
    let response = app
        .oneshot(
            Request::builder()
                .uri("/projects/secret-project?token=secret")
                .body(axum::body::Body::empty())
                .expect("test request should build"),
        )
        .await
        .expect("test router should respond");

    assert_eq!(
        response
            .extensions()
            .get::<CapturedRoute>()
            .expect("capture middleware should attach route")
            .0,
        "/projects/{project_id}"
    );
}

/// The console's CSRF boundary, driven through the real routes behind
/// this middleware. `/logout` stands in for the ~150 session-reachable
/// writes: the decision is made here, before routing, so it does not
/// depend on the handler, its body or its content type.
/// A credential the database could not be asked about is a 503, not the
/// 401 a client reads as "your key is wrong".
mod database_unavailable {
    use super::super::{
        classify_api_key_lookup, classify_deployment_token_lookup, classify_session_lookup,
        CredentialLookup, LookupTimedOut, CREDENTIAL_CHECK_UNAVAILABLE_PROBLEM_TYPE,
    };
    use crate::http_test_support::{auth_state, router};
    use axum::http::StatusCode;
    use sea_orm::{DatabaseBackend, DbErr, MockDatabase, RuntimeErr};
    use std::sync::Arc;

    fn unreachable_db() -> Arc<sea_orm::DatabaseConnection> {
        let error = || DbErr::Conn(RuntimeErr::Internal("connection refused".to_string()));
        Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors(vec![error(), error(), error(), error()])
                .into_connection(),
        )
    }

    fn empty_db() -> Arc<sea_orm::DatabaseConnection> {
        Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![Vec::<temps_entities::api_keys::Model>::new()])
                .append_query_results(vec![Vec::<temps_entities::deployment_tokens::Model>::new()])
                .append_query_results(vec![Vec::<temps_entities::sessions::Model>::new()])
                .into_connection(),
        )
    }

    async fn get_me(
        db: Arc<sea_orm::DatabaseConnection>,
        header: (&str, &str),
    ) -> (StatusCode, serde_json::Value, Option<String>) {
        let app = router(auth_state(db.clone()), db);
        let request = axum::http::Request::builder()
            .method("GET")
            .uri("/user/me")
            .header(header.0, header.1)
            .body(axum::body::Body::empty())
            .expect("request");
        let response = tower::ServiceExt::oneshot(app, request)
            .await
            .expect("router answers");
        let status = response.status();
        let retry_after = response
            .headers()
            .get(axum::http::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body");
        let body = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, body, retry_after)
    }

    fn assert_unavailable(
        status: StatusCode,
        body: &serde_json::Value,
        retry_after: Option<String>,
        credential: &str,
    ) {
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(body["type"], CREDENTIAL_CHECK_UNAVAILABLE_PROBLEM_TYPE);
        let detail = body["detail"].as_str().expect("detail");
        assert!(detail.contains(credential), "{detail}");
        assert!(
            !detail.contains("connection refused"),
            "the database error stays in the log: {detail}"
        );
        assert_eq!(retry_after.as_deref(), Some("5"));
    }

    #[tokio::test]
    async fn an_api_key_the_database_cannot_check_is_a_503_with_retry_after() {
        let (status, body, retry_after) = get_me(
            unreachable_db(),
            (
                "authorization",
                "Bearer tk_0123456789abcdef0123456789abcdef",
            ),
        )
        .await;
        assert_unavailable(status, &body, retry_after, "API key");
    }

    #[tokio::test]
    async fn a_deployment_token_the_database_cannot_check_is_a_503() {
        let (status, body, retry_after) = get_me(
            unreachable_db(),
            (
                "authorization",
                "Bearer dt_0123456789abcdef0123456789abcdef",
            ),
        )
        .await;
        assert_unavailable(status, &body, retry_after, "deployment token");
    }

    #[tokio::test]
    async fn a_session_the_database_cannot_check_is_a_503() {
        let db = unreachable_db();
        let state = auth_state(db.clone());
        let sealed = state
            .cookie_crypto
            .encrypt("some-session-token")
            .expect("seal");
        let (status, body, retry_after) =
            get_me(db, ("cookie", &format!("session={sealed}"))).await;
        assert_unavailable(status, &body, retry_after, "session");
    }

    #[tokio::test]
    async fn an_unknown_api_key_is_still_a_401() {
        let (status, _, retry_after) = get_me(
            empty_db(),
            (
                "authorization",
                "Bearer tk_0123456789abcdef0123456789abcdef",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(retry_after, None);
    }

    #[test]
    fn refused_credentials_are_rejected_not_unavailable() {
        use crate::apikey_service::ApiKeyServiceError;
        use crate::auth_service::AuthError;
        use crate::deployment_token_service::DeploymentTokenValidationError;

        assert!(matches!(
            classify_api_key_lookup::<()>(Ok(Err(ApiKeyServiceError::Unauthorized(
                "API key has expired".into()
            )))),
            CredentialLookup::Rejected
        ));
        assert!(matches!(
            classify_deployment_token_lookup::<()>(Ok(Err(
                DeploymentTokenValidationError::TokenInactive
            ))),
            CredentialLookup::Rejected
        ));
        assert!(matches!(
            classify_session_lookup::<()>(Ok(Err(AuthError::NotFound(
                "Session not found or expired".into()
            )))),
            CredentialLookup::Rejected
        ));
    }

    #[test]
    fn a_lookup_that_timed_out_is_unavailable() {
        assert!(matches!(
            classify_api_key_lookup::<()>(Err(LookupTimedOut)),
            CredentialLookup::Unavailable(_)
        ));
        assert!(matches!(
            classify_session_lookup::<()>(Err(LookupTimedOut)),
            CredentialLookup::Unavailable(_)
        ));
        assert!(matches!(
            classify_session_lookup::<()>(Ok(Err(crate::auth_service::AuthError::DatabaseError {
                reason: "pool timed out".into()
            }))),
            CredentialLookup::Unavailable(_)
        ));
    }
}

/// Anthropic's SDKs send their key as `x-api-key`; on the AI gateway's
/// Anthropic-native routes, and nowhere else, a Temps credential sent that
/// way authenticates.
mod anthropic_x_api_key {
    use crate::apikey_service::CreateApiKeyRequest;
    use crate::http_test_support::{
        auth_state, behind_middleware, insert_user, router, send_with_headers,
    };
    use axum::http::StatusCode;
    use axum::routing::post;
    use sea_orm::{DatabaseBackend, DbErr, MockDatabase, RuntimeErr};
    use std::sync::Arc;
    use temps_test_utils::TestDatabase;

    const API_KEY: &str = "tk_0123456789abcdef0123456789abcdef";

    fn unreachable_db() -> Arc<sea_orm::DatabaseConnection> {
        let error = || DbErr::Conn(RuntimeErr::Internal("connection refused".to_string()));
        Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors(vec![error(), error(), error(), error()])
                .into_connection(),
        )
    }

    /// The two gateway routes, each answering 200 only when the request
    /// was authenticated.
    fn gateway(db: Arc<sea_orm::DatabaseConnection>) -> axum::Router {
        async fn authenticated(
            auth: Option<axum::Extension<crate::context::AuthContext>>,
        ) -> StatusCode {
            if auth.is_some() {
                StatusCode::OK
            } else {
                StatusCode::UNAUTHORIZED
            }
        }
        let routes = axum::Router::new()
            .route("/ai/v1/messages", post(authenticated))
            .route("/ai/v1/messages/count_tokens", post(authenticated))
            .route("/ai/v1/chat/completions", post(authenticated));
        behind_middleware(routes, auth_state(db.clone()), db, false)
    }

    #[tokio::test]
    async fn an_x_api_key_on_the_messages_routes_is_looked_up() {
        for (path, key, credential) in [
            ("/ai/v1/messages", API_KEY, "API key"),
            ("/ai/v1/messages/count_tokens", API_KEY, "API key"),
            (
                "/ai/v1/messages",
                "dt_0123456789abcdef0123456789abcdef",
                "deployment token",
            ),
        ] {
            // The database cannot be asked, so a 503 naming the
            // credential proves the header was read as one.
            let (status, body) = send_with_headers(
                &gateway(unreachable_db()),
                "POST",
                path,
                &[("x-api-key", key)],
                None,
            )
            .await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {body}");
            let detail = body["detail"].as_str().unwrap_or_default();
            assert!(detail.contains(credential), "{path}: {detail}");
        }
    }

    #[tokio::test]
    async fn an_x_api_key_elsewhere_is_not_a_credential() {
        let (status, _) = send_with_headers(
            &gateway(unreachable_db()),
            "POST",
            "/ai/v1/chat/completions",
            &[("x-api-key", API_KEY)],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let db = unreachable_db();
        let (status, _) = send_with_headers(
            &router(auth_state(db.clone()), db),
            "GET",
            "/user/me",
            &[("x-api-key", API_KEY)],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn only_the_messages_routes_read_x_api_key_with_or_without_the_api_prefix() {
        let read = |path: &str, key: &str| {
            let request = axum::extract::Request::builder()
                .uri(path)
                .header("x-api-key", key)
                .body(axum::body::Body::empty())
                .expect("request");
            super::super::anthropic_api_key_as_bearer(&request)
                .map(|value| value.to_str().expect("ascii").to_string())
        };
        let bearer = Some(format!("Bearer {API_KEY}"));
        assert_eq!(read("/ai/v1/messages", API_KEY), bearer);
        assert_eq!(read("/api/ai/v1/messages", API_KEY), bearer);
        assert_eq!(read("/api/ai/v1/messages/count_tokens", API_KEY), bearer);
        assert_eq!(read("/api/ai/v1/messages?beta=true", API_KEY), bearer);
        for path in [
            "/api/ai/v1/chat/completions",
            "/api/ai/v1/messages/",
            "/api/ai/v1/messages/batches",
            "/api/user/me",
            "/x/ai/v1/messages",
        ] {
            assert_eq!(read(path, API_KEY), None, "{path}");
        }
        assert_eq!(read("/api/ai/v1/messages", "  "), None);
    }

    #[tokio::test]
    async fn a_real_key_sent_as_x_api_key_authenticates_and_a_wrong_one_does_not() {
        let db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping test: {error}");
                return;
            }
            Err(error) => panic!("test database setup failed: {error}"),
        };
        let connection = db.connection_arc();
        let user = insert_user(
            connection.as_ref(),
            &format!("x-api-key-{}@example.com", uuid::Uuid::new_v4()),
        )
        .await;
        let created = auth_state(connection.clone())
            .api_key_service
            .create_api_key(
                user.id,
                CreateApiKeyRequest {
                    allowed_cidrs: None,
                    project_id: None,
                    environment_id: None,
                    name: "claude code".to_string(),
                    role_type: "admin".to_string(),
                    permissions: None,
                    expires_at: None,
                },
            )
            .await
            .expect("create api key");
        let gateway = gateway(connection);

        let (status, _) = send_with_headers(
            &gateway,
            "POST",
            "/ai/v1/messages",
            &[("x-api-key", &created.api_key)],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = send_with_headers(
            &gateway,
            "POST",
            "/ai/v1/messages",
            &[("x-api-key", API_KEY)],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
}

mod same_origin_http {
    use crate::apikey_service::CreateApiKeyRequest;
    use crate::http_test_support::{
        auth_state, insert_user, router, send_with_headers, session_cookie,
    };
    use axum::http::StatusCode;
    use temps_test_utils::TestDatabase;

    async fn test_db() -> Option<TestDatabase> {
        match TestDatabase::with_migrations().await {
            Ok(db) => Some(db),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping test: {error}");
                None
            }
            Err(error) => panic!("test database setup failed: {error}"),
        }
    }

    /// `Cookie` header for a fresh session, and the router to send it to.
    async fn session(db: &TestDatabase) -> (axum::Router, String) {
        let connection = db.connection_arc();
        let state = auth_state(connection.clone());
        let user = insert_user(
            connection.as_ref(),
            &format!("origin-{}@example.com", uuid::Uuid::new_v4()),
        )
        .await;
        let cookie = session_cookie(&state, user.id).await;
        (router(state, connection), cookie)
    }

    #[tokio::test]
    async fn a_same_site_sibling_cannot_post_with_the_session_cookie() {
        let Some(db) = test_db().await else { return };
        let (router, cookie) = session(&db).await;

        // A page on a sibling subdomain of the console's base domain is
        // same-site, so the browser attaches the session cookie — and
        // says so in a header it cannot forge.
        let (status, body) = send_with_headers(
            &router,
            "POST",
            "/logout",
            &[
                ("cookie", &cookie),
                ("host", "console.example"),
                ("sec-fetch-site", "same-site"),
                ("origin", "https://app.console.example"),
            ],
            None,
        )
        .await;

        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["title"], "Cross-Origin Request Refused");
    }

    #[tokio::test]
    async fn a_foreign_origin_cannot_post_with_the_session_cookie() {
        let Some(db) = test_db().await else { return };
        let (router, cookie) = session(&db).await;

        // No Fetch Metadata (an older browser): the `Origin` decides.
        let (status, _) = send_with_headers(
            &router,
            "POST",
            "/logout",
            &[
                ("cookie", &cookie),
                ("host", "console.example"),
                ("origin", "https://attacker.example"),
            ],
            None,
        )
        .await;

        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn a_multipart_post_is_refused_without_reaching_the_handler() {
        let Some(db) = test_db().await else { return };
        let (router, cookie) = session(&db).await;

        // `multipart/form-data` is a "simple" content type: a hostile
        // page can send it with no preflight to ask permission for.
        let (status, _) = send_with_headers(
            &router,
            "POST",
            "/logout",
            &[
                ("cookie", &cookie),
                ("host", "console.example"),
                ("sec-fetch-site", "same-site"),
                ("content-type", "multipart/form-data; boundary=x"),
            ],
            None,
        )
        .await;

        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn the_console_itself_still_posts() {
        let Some(db) = test_db().await else { return };
        let (router, cookie) = session(&db).await;

        let (status, _) = send_with_headers(
            &router,
            "POST",
            "/logout",
            &[
                ("cookie", &cookie),
                ("host", "console.example"),
                ("sec-fetch-site", "same-origin"),
                ("origin", "https://console.example"),
            ],
            None,
        )
        .await;

        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_matching_origin_without_fetch_metadata_still_posts() {
        let Some(db) = test_db().await else { return };
        let (router, cookie) = session(&db).await;

        // TLS terminates in front of Temps, so the scheme the server
        // sees is not the browser's; only the authority is compared.
        let (status, _) = send_with_headers(
            &router,
            "POST",
            "/logout",
            &[
                ("cookie", &cookie),
                ("host", "console.example:8443"),
                ("origin", "https://console.example:8443"),
            ],
            None,
        )
        .await;

        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_get_is_unaffected_by_a_foreign_origin() {
        let Some(db) = test_db().await else { return };
        let (router, cookie) = session(&db).await;

        let (status, body) = send_with_headers(
            &router,
            "GET",
            "/user/me",
            &[
                ("cookie", &cookie),
                ("host", "console.example"),
                ("sec-fetch-site", "cross-site"),
                ("origin", "https://attacker.example"),
            ],
            None,
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert!(body["email"].is_string());
    }

    #[tokio::test]
    async fn a_bearer_token_post_needs_no_origin_headers() {
        let Some(db) = test_db().await else { return };
        let connection = db.connection_arc();
        let state = auth_state(connection.clone());
        let user = insert_user(connection.as_ref(), "token-caller@example.com").await;
        let created = state
            .api_key_service
            .create_api_key(
                user.id,
                CreateApiKeyRequest {
                    allowed_cidrs: None,
                    project_id: None,
                    environment_id: None,
                    name: "cli".to_string(),
                    role_type: "admin".to_string(),
                    permissions: None,
                    expires_at: None,
                },
            )
            .await
            .expect("create api key");
        let router = router(state, connection);

        // No `Origin`, no `Sec-Fetch-Site`, no cookie: a browser cannot
        // attach this credential, so the check never applies.
        let (status, _) = send_with_headers(
            &router,
            "POST",
            "/logout",
            &[("authorization", &format!("Bearer {}", created.api_key))],
            None,
        )
        .await;

        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_non_browser_cookie_client_with_no_origin_still_posts() {
        let Some(db) = test_db().await else { return };
        let (router, cookie) = session(&db).await;

        // The acceptance suite and the in-process replay path both log
        // in with a cookie and send neither header; browsers always
        // attach `Origin` to a POST, so there is nothing to refuse here.
        let (status, _) =
            send_with_headers(&router, "POST", "/logout", &[("cookie", &cookie)], None).await;

        assert_eq!(status, StatusCode::OK);
    }
}

/// Which session cookie authenticates when a browser holds more than
/// one, driven through the real routes behind this middleware.
mod session_cookie_name {
    use crate::http_test_support::{
        auth_state, host_session_cookie, insert_user, router, secure_router, send_with_headers,
        session_cookie,
    };
    use axum::extract::Request;
    use axum::http::StatusCode;
    use temps_test_utils::TestDatabase;
    use tower::ServiceExt;

    async fn test_db() -> Option<TestDatabase> {
        match TestDatabase::with_migrations().await {
            Ok(db) => Some(db),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping test: {error}");
                None
            }
            Err(error) => panic!("test database setup failed: {error}"),
        }
    }

    #[tokio::test]
    async fn the_host_only_cookie_wins_over_a_planted_one() {
        let Some(db) = test_db().await else { return };
        let connection = db.connection_arc();
        let state = auth_state(connection.clone());

        // The attacker owns an account and a sibling app, and plants
        // their own sealed session on the console's parent domain. The
        // browser sends both cookies; only the host-only one is theirs
        // to set, and that is the one that must count.
        let attacker = insert_user(connection.as_ref(), "planted@example.com").await;
        let owner = insert_user(connection.as_ref(), "owner@example.com").await;
        let planted = session_cookie(&state, attacker.id).await;
        let host_only = host_session_cookie(&state, owner.id).await;
        let router = router(state, connection);

        for cookie in [
            format!("{planted}; {host_only}"),
            format!("{host_only}; {planted}"),
        ] {
            let (status, body) =
                send_with_headers(&router, "GET", "/user/me", &[("cookie", &cookie)], None).await;

            assert_eq!(status, StatusCode::OK, "{cookie}");
            assert_eq!(body["email"], "owner@example.com", "{cookie}");
        }
    }

    /// Signing out removes `__Host-session`, but a `Set-Cookie` without
    /// `Domain` cannot remove a cookie that was set with one. So on an
    /// https console the unprefixed name is not read at all: otherwise
    /// the request after sign-out would authenticate as whoever planted
    /// it.
    #[tokio::test]
    async fn an_https_console_never_authenticates_the_unprefixed_cookie() {
        let Some(db) = test_db().await else { return };
        let connection = db.connection_arc();
        let state = auth_state(connection.clone());
        let attacker = insert_user(connection.as_ref(), "planted-https@example.com").await;
        let owner = insert_user(connection.as_ref(), "owner-https@example.com").await;
        let planted = session_cookie(&state, attacker.id).await;
        let host_only = host_session_cookie(&state, owner.id).await;
        let router = secure_router(state, connection);

        // Alone -- the state the browser is in right after sign-out.
        let (status, _) =
            send_with_headers(&router, "GET", "/user/me", &[("cookie", &planted)], None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // And alongside the real one, it still counts for nothing.
        let both = format!("{planted}; {host_only}");
        let (status, body) =
            send_with_headers(&router, "GET", "/user/me", &[("cookie", &both)], None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["email"], "owner-https@example.com");
    }

    #[tokio::test]
    async fn a_session_issued_before_the_prefix_still_authenticates() {
        let Some(db) = test_db().await else { return };
        let connection = db.connection_arc();
        let state = auth_state(connection.clone());
        let user = insert_user(connection.as_ref(), "upgraded@example.com").await;
        let cookie = session_cookie(&state, user.id).await;
        let router = router(state, connection);

        // The unprefixed name is the only one a plain-HTTP install can
        // issue, which is the sole reason this path still reads it.
        let (status, body) =
            send_with_headers(&router, "GET", "/user/me", &[("cookie", &cookie)], None).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["email"], "upgraded@example.com");
    }

    #[tokio::test]
    async fn signing_out_clears_the_cookie_under_both_names() {
        let Some(db) = test_db().await else { return };
        let connection = db.connection_arc();
        let state = auth_state(connection.clone());
        let user = insert_user(connection.as_ref(), "signing-out@example.com").await;
        let cookie = host_session_cookie(&state, user.id).await;
        let router = crate::http_test_support::router(state, connection);

        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/logout")
                    .header("cookie", &cookie)
                    .body(axum::body::Body::empty())
                    .expect("request builds"),
            )
            .await
            .expect("route");

        assert_eq!(response.status(), StatusCode::OK);
        let cleared: Vec<&str> = response
            .headers()
            .get_all(axum::http::header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .collect();
        // Leaving either name set is how a logout loop starts: the
        // browser keeps sending a cookie the server has revoked.
        assert!(
            cleared
                .iter()
                .any(|value| value.starts_with("__Host-session=;")),
            "{cleared:?}"
        );
        assert!(
            cleared.iter().any(|value| value.starts_with("session=;")),
            "{cleared:?}"
        );
    }
}

/// A plugin's page has an origin of its own and gets no session cookie:
/// the ticket in its address stands in for the session, below that
/// plugin and nowhere else.
mod page_ticket_http {
    use crate::http_test_support::{
        auth_state, behind_middleware, insert_user, sealed_session, send_with_headers,
    };
    use crate::plugin_page::{page_path, PluginPageTicket};
    use crate::state::AuthState;
    use axum::http::StatusCode;
    use std::sync::Arc;
    use temps_test_utils::TestDatabase;

    async fn test_db() -> Option<TestDatabase> {
        match TestDatabase::with_migrations().await {
            Ok(db) => Some(db),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping test: {error}");
                None
            }
            Err(error) => panic!("test database setup failed: {error}"),
        }
    }

    /// Says who the middleware found behind a request, and for which
    /// plugin's page a ticket was accepted.
    async fn who(request: axum::extract::Request) -> axum::Json<serde_json::Value> {
        let user = request
            .extensions()
            .get::<crate::AuthContext>()
            .map(|auth| auth.user_id());
        let page_of = request
            .extensions()
            .get::<PluginPageTicket>()
            .map(|ticket| ticket.plugin.clone());
        axum::Json(serde_json::json!({ "user": user, "page_of": page_of }))
    }

    struct Opened {
        router: axum::Router,
        state: Arc<AuthState>,
        user_id: i32,
        /// The sealed session cookie value of the session the page was
        /// opened from.
        cookie: String,
        /// `/api/x/reports/~{ticket}/ui/`
        page: String,
    }

    async fn open_reports_page(db: &TestDatabase) -> Opened {
        let connection = db.connection_arc();
        let state = auth_state(connection.clone());
        let user = insert_user(
            connection.as_ref(),
            &format!("page-{}@example.com", uuid::Uuid::new_v4()),
        )
        .await;
        let sealed = sealed_session(&state, user.id).await;
        let token = state.cookie_crypto.decrypt(&sealed).expect("session token");
        let session = state
            .auth_service
            .verify_session_details(&token, crate::session_idle::SessionUse::Person)
            .await
            .expect("the session is valid");
        let page = page_path(
            &state.cookie_crypto,
            "reports",
            session.session_id,
            chrono::Utc::now(),
        )
        .expect("a page path");
        let routes = axum::Router::new()
            .route("/api/x/{plugin}/{*rest}", axum::routing::any(who))
            .route("/api/projects", axum::routing::any(who));
        Opened {
            router: behind_middleware(routes, state.clone(), connection, false),
            state,
            user_id: user.id,
            cookie: format!("session={sealed}"),
            page,
        }
    }

    #[tokio::test]
    async fn a_page_ticket_signs_its_reader_in_below_its_own_plugin_only() {
        let Some(db) = test_db().await else { return };
        let opened = open_reports_page(&db).await;
        let ticket = opened
            .page
            .strip_prefix("/api/x/reports/")
            .and_then(|rest| rest.strip_suffix("/ui/"))
            .expect("the page path carries a ticket");

        // The page and what it loads: no cookie, only the address.
        let (status, body) =
            send_with_headers(&opened.router, "GET", &opened.page, &[], None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["user"], opened.user_id);
        assert_eq!(body["page_of"], "reports");

        // The same ticket below another plugin, below a path that only
        // resolves to this plugin, and in front of the API itself.
        for path in [
            format!("/api/x/exports/{ticket}/ui/"),
            format!("/api/x/exports/../reports/{ticket}/ui/"),
            format!("/api/x/reports/{ticket}/../../projects"),
            format!("/api/x/reports/ui/{ticket}"),
            format!("/api/projects?ticket={ticket}"),
        ] {
            let (status, body) = send_with_headers(&opened.router, "GET", &path, &[], None).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert!(body["user"].is_null(), "{path}: {body}");
            assert!(body["page_of"].is_null(), "{path}: {body}");
        }
    }

    #[tokio::test]
    async fn a_page_call_is_not_held_to_the_cookie_s_same_origin_rule() {
        let Some(db) = test_db().await else { return };
        let opened = open_reports_page(&db).await;
        let call = format!("{}api/items", opened.page.trim_end_matches("ui/"));
        let cross_origin = [
            ("host", "console.example"),
            ("origin", "null"),
            ("sec-fetch-site", "cross-site"),
        ];

        // A sandboxed page is never same-origin; its ticket is not a
        // credential a browser attaches on its own, so nothing is forged.
        let (status, body) =
            send_with_headers(&opened.router, "POST", &call, &cross_origin, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["page_of"], "reports");

        // A cookie that came along changes nothing: the ticket is
        // the credential of a request below it.
        let mut with_cookie = cross_origin.to_vec();
        with_cookie.push(("cookie", &opened.cookie));
        let (status, body) =
            send_with_headers(&opened.router, "POST", &call, &with_cookie, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["page_of"], "reports");

        // Below something that is not a ticket the cookie is the
        // credential, and the cookie's rule applies.
        let (status, body) = send_with_headers(
            &opened.router,
            "POST",
            "/api/x/reports/~not-a-ticket/api/items",
            &with_cookie,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["title"], "Cross-Origin Request Refused");
    }

    #[tokio::test]
    async fn a_page_ticket_ends_when_its_session_does() {
        let Some(db) = test_db().await else { return };
        let opened = open_reports_page(&db).await;
        opened
            .state
            .auth_service
            .logout(opened.user_id, &axum::http::HeaderMap::new())
            .await
            .expect("signed out");

        let (status, body) =
            send_with_headers(&opened.router, "GET", &opened.page, &[], None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body["user"].is_null(), "{body}");
        assert!(body["page_of"].is_null(), "{body}");
    }
}

/// An API key that lists the networks it may be used from (ADR-137),
/// through the production middleware. The test router's peer is loopback,
/// a trusted proxy hop, so `X-Forwarded-For` names the client the way the
/// built-in proxy does in front of the console.
mod api_key_source {
    use crate::apikey_service::CreateApiKeyRequest;
    use crate::http_test_support::{auth_state, insert_user, router, send_with_headers};
    use axum::http::StatusCode;
    use temps_test_utils::TestDatabase;

    async fn test_db() -> Option<TestDatabase> {
        match TestDatabase::with_migrations().await {
            Ok(db) => Some(db),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping test: {error}");
                None
            }
            Err(error) => panic!("test database setup failed: {error}"),
        }
    }

    /// The router and a fresh key allowed from `allowed_cidrs`.
    async fn key_allowed_from(
        db: &TestDatabase,
        allowed_cidrs: Option<Vec<String>>,
    ) -> (axum::Router, String) {
        let connection = db.connection_arc();
        let state = auth_state(connection.clone());
        let user = insert_user(
            connection.as_ref(),
            &format!("key-source-{}@example.com", uuid::Uuid::new_v4()),
        )
        .await;
        let created = state
            .api_key_service
            .create_api_key(
                user.id,
                CreateApiKeyRequest {
                    allowed_cidrs,
                    project_id: None,
                    environment_id: None,
                    name: "ci".to_string(),
                    role_type: "admin".to_string(),
                    permissions: None,
                    expires_at: None,
                },
            )
            .await
            .expect("create api key");
        (router(state, connection), created.api_key)
    }

    /// `GET /user/me` over a connection from loopback, as the built-in proxy
    /// makes it. The middleware reads the peer from the `ConnectInfo`
    /// extension a real listener records; the router's `MockConnectInfo`
    /// only answers the `ConnectInfo` extractor, so it is not enough here.
    async fn get_me_from(
        router: &axum::Router,
        api_key: &str,
        forwarded_for: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        use tower::ServiceExt;
        let mut request = axum::http::Request::builder()
            .method("GET")
            .uri("/user/me")
            .header("authorization", format!("Bearer {api_key}"));
        if let Some(forwarded_for) = forwarded_for {
            request = request.header("x-forwarded-for", forwarded_for);
        }
        let mut request = request
            .body(axum::body::Body::empty())
            .expect("build request");
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                40000,
            ))));
        let response = router.clone().oneshot(request).await.expect("route");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("read body");
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    #[tokio::test]
    async fn without_a_recorded_peer_a_restricted_key_is_refused() {
        let Some(db) = test_db().await else { return };
        let (router, api_key) =
            key_allowed_from(&db, Some(vec!["203.0.113.0/24".to_string()])).await;
        // A request whose connection address is unknown cannot be shown to
        // come from an allowed network, whatever it claims.
        let bearer = format!("Bearer {api_key}");
        let (status, _) = send_with_headers(
            &router,
            "GET",
            "/user/me",
            &[
                ("authorization", bearer.as_str()),
                ("x-forwarded-for", "203.0.113.9"),
            ],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_key_presented_from_outside_its_allowed_networks_is_a_401() {
        let Some(db) = test_db().await else { return };
        let (router, api_key) =
            key_allowed_from(&db, Some(vec!["203.0.113.0/24".to_string()])).await;

        let (status, body) = get_me_from(&router, &api_key, Some("198.51.100.7")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        // What an unknown key gets: nothing about the key or its networks.
        let (unknown_status, unknown_body) = get_me_from(
            &router,
            "tk_0123456789abcdef0123456789abcdef",
            Some("198.51.100.7"),
        )
        .await;
        assert_eq!(unknown_status, StatusCode::UNAUTHORIZED);
        assert_eq!(body, unknown_body);
        assert!(!body.to_string().contains("203.0.113"), "{body}");

        // The connection's own address (loopback here) is not in the list
        // either: no forwarded header does not mean "allowed".
        let (status, _) = get_me_from(&router, &api_key, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_key_presented_from_an_allowed_network_authenticates() {
        let Some(db) = test_db().await else { return };
        let (router, api_key) = key_allowed_from(
            &db,
            Some(vec![
                "203.0.113.0/24".to_string(),
                "2001:db8::/32".to_string(),
            ]),
        )
        .await;

        for allowed in ["203.0.113.9", "2001:db8:7::1"] {
            let (status, body) = get_me_from(&router, &api_key, Some(allowed)).await;
            assert_eq!(status, StatusCode::OK, "{allowed}: {body}");
            assert!(body["email"].is_string(), "{body}");
        }
    }

    #[tokio::test]
    async fn a_client_cannot_claim_an_allowed_address_in_front_of_the_proxy() {
        let Some(db) = test_db().await else { return };
        let (router, api_key) =
            key_allowed_from(&db, Some(vec!["203.0.113.0/24".to_string()])).await;

        // The proxy appends the address it saw; whatever the client wrote
        // before it is not trusted.
        let (status, _) = get_me_from(&router, &api_key, Some("203.0.113.9, 198.51.100.7")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_key_without_a_list_authenticates_from_anywhere() {
        let Some(db) = test_db().await else { return };
        let (router, api_key) = key_allowed_from(&db, None).await;

        for source in [Some("198.51.100.7"), Some("2001:db8::1"), None] {
            let (status, body) = get_me_from(&router, &api_key, source).await;
            assert_eq!(status, StatusCode::OK, "{source:?}: {body}");
        }
    }

    /// Every kind of key the middleware accepts, on a route its scope allows:
    /// the new project reads (`tkp_`) and the agent session routes (`tkv_`).
    /// The probe routes answer 200 to any request the middleware lets by.
    async fn request_from(
        router: &axum::Router,
        method: &str,
        path: &str,
        api_key: &str,
        forwarded_for: &str,
    ) -> StatusCode {
        use tower::ServiceExt;
        let mut request = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {api_key}"))
            .header("x-forwarded-for", forwarded_for)
            .body(axum::body::Body::empty())
            .expect("build request");
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                40000,
            ))));
        router
            .clone()
            .oneshot(request)
            .await
            .expect("route")
            .status()
    }

    /// Answers 200 only when the middleware authenticated the caller, so an
    /// anonymous pass-through cannot look like an accepted key.
    fn probed(state: std::sync::Arc<crate::AuthState>, db: &TestDatabase) -> axum::Router {
        async fn probe(auth: Option<axum::Extension<temps_authz::AuthContext>>) -> StatusCode {
            if auth.is_some() {
                StatusCode::OK
            } else {
                StatusCode::UNAUTHORIZED
            }
        }
        let routes = axum::Router::new().fallback(probe);
        crate::http_test_support::behind_middleware(routes, state, db.connection_arc(), false)
    }

    #[tokio::test]
    async fn a_restricted_project_key_reads_its_project_only_from_its_networks() {
        use sea_orm::ConnectionTrait;
        let Some(db) = test_db().await else { return };
        let connection = db.connection_arc();
        connection
            .execute_unprepared(
                "INSERT INTO projects(id,name,slug,repo_name,repo_owner,directory,main_branch,\
                 preset,created_at,updated_at) VALUES\
                 (7001,'scoped','scoped','app','example','.','main','static',now(),now()),\
                 (7003,'other','other','app','example','.','main','static',now(),now())",
            )
            .await
            .expect("insert projects");
        let state = auth_state(connection.clone());
        let user = insert_user(connection.as_ref(), "project-key-source@example.com").await;
        state.user_service.initialize_roles().await.expect("roles");
        state
            .user_service
            .assign_role_by_type(user.id, temps_entities::types::RoleType::Admin)
            .await
            .expect("make the owner an admin");
        let created = state
            .api_key_service
            .create_api_key(
                user.id,
                CreateApiKeyRequest {
                    allowed_cidrs: Some(vec!["203.0.113.0/24".to_string()]),
                    project_id: Some(7001),
                    environment_id: None,
                    name: "project reads".to_string(),
                    role_type: "admin".to_string(),
                    permissions: None,
                    expires_at: None,
                },
            )
            .await
            .expect("create project key");
        assert!(created.api_key.starts_with("tkp_"));
        let router = probed(state, &db);
        let key = created.api_key.as_str();
        let (inside, outside) = ("203.0.113.9", "198.51.100.7");

        for path in [
            "/projects/7001/error-groups",
            "/projects/7001/cron-monitors",
            "/projects/7001/monitors",
            "/otel/logs",
            "/monitors/5",
            "/projects/7001/deployments",
            "/user/me",
        ] {
            assert_eq!(
                request_from(&router, "GET", path, key, outside).await,
                StatusCode::UNAUTHORIZED,
                "{path} from outside"
            );
            assert_eq!(
                request_from(&router, "GET", path, key, inside).await,
                StatusCode::OK,
                "{path} from inside"
            );
        }
        // An allowed network widens nothing: another project, a write to a
        // read-only route and instance-wide routes stay refused.
        for (method, path) in [
            ("GET", "/projects/7003/error-groups"),
            ("GET", "/projects/7003/monitors"),
            ("GET", "/projects"),
            ("GET", "/api-keys"),
            ("PATCH", "/projects/7001/error-groups/3"),
            ("POST", "/vault-agent/sessions"),
        ] {
            assert_eq!(
                request_from(&router, method, path, key, inside).await,
                StatusCode::FORBIDDEN,
                "{method} {path}"
            );
        }
    }

    #[tokio::test]
    async fn a_restricted_agent_key_starts_sessions_only_from_its_networks() {
        use sea_orm::ConnectionTrait;
        let Some(db) = test_db().await else { return };
        let connection = db.connection_arc();
        connection
            .execute_unprepared(
                "INSERT INTO access_services(id,name,policy,max_ttl_seconds,enabled,version)\
                 VALUES('svc_src','Agents','{}',3600,true,1);\
                 INSERT INTO access_vaults(id,name,service_ids)\
                 VALUES('vault_src','Agents',ARRAY['svc_src']);\
                 INSERT INTO access_bundles(id,vault_id,name,service_ids,ttl_seconds,version)\
                 VALUES('bundle_src','vault_src','Agents',ARRAY['svc_src'],3600,1)",
            )
            .await
            .expect("insert a bundle");
        let state = auth_state(connection.clone());
        let user = insert_user(connection.as_ref(), "agent-key-source@example.com").await;
        state.user_service.initialize_roles().await.expect("roles");
        state
            .user_service
            .assign_role_by_type(user.id, temps_entities::types::RoleType::Admin)
            .await
            .expect("make the issuer an admin");
        let (row, secret) = crate::ApiKeyService::insert_agent_key(
            connection.as_ref(),
            &temps_core::CredentialLimits::default(),
            user.id,
            "laptop agent",
            "bundle_src",
            chrono::Utc::now() + chrono::Duration::days(30),
            None,
        )
        .await
        .expect("issue an agent key");
        state
            .api_key_service
            .update_api_key(
                user.id,
                row.id,
                crate::UpdateApiKeyRequest {
                    name: None,
                    is_active: None,
                    permissions: None,
                    expires_at: None,
                    allowed_cidrs: Some(vec!["203.0.113.0/24".to_string()]),
                },
                crate::KeyCaller::confirmed_session(true),
            )
            .await
            .expect("restrict the agent key");
        let router = probed(state, &db);
        for (method, path) in [
            ("POST", "/vault-agent/sessions"),
            ("POST", "/vault-agent/sessions/session_abc/renew"),
            ("DELETE", "/vault-agent/sessions/session_abc"),
        ] {
            assert_eq!(
                request_from(&router, method, path, secret.expose(), "198.51.100.7").await,
                StatusCode::UNAUTHORIZED,
                "{method} {path} from outside"
            );
            assert_eq!(
                request_from(&router, method, path, secret.expose(), "203.0.113.9").await,
                StatusCode::OK,
                "{method} {path} from inside"
            );
        }
        assert_eq!(
            request_from(&router, "GET", "/user/me", secret.expose(), "203.0.113.9").await,
            StatusCode::FORBIDDEN,
            "still confined to its session routes"
        );
    }
}
