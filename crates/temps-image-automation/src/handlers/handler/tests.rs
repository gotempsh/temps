// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request};
use sea_orm::{DatabaseBackend, MockDatabase};
use temps_authz::context::AuthContext;
use temps_authz::permissions::{Permission, Role};
use temps_entities::deployment_tokens::DeploymentTokenPermission;
use temps_entities::users;
use tower::ServiceExt;

use super::*;
use crate::image_ref::ImageRefError;
use crate::policy::PolicyError;
use crate::services::ImageSourceService;
use crate::test_support::{database, RecordingAudit, ENVIRONMENT, PROJECT, USER};

const SOURCE_PATH: &str = "/projects/1/environments/2/image-source";
const SYNC_PATH: &str = "/projects/1/environments/2/image-source/sync";

fn test_user(id: i32) -> users::Model {
    let now = chrono::Utc::now();
    users::Model {
        id,
        name: "Test User".to_string(),
        email: "test@example.com".to_string(),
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

fn test_metadata() -> RequestMetadata {
    RequestMetadata {
        ip_address: "127.0.0.1".to_string(),
        user_agent: "test".to_string(),
        headers: HeaderMap::new(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "http://localhost".to_string(),
        scheme: "http".to_string(),
        host: "localhost".to_string(),
        is_secure: false,
    }
}

/// State over a database that answers nothing: a handler that gets past its
/// guards fails in the service, which is how these tests tell "refused" from
/// "let through".
fn guarded_state() -> Arc<ImageAutomationAppState> {
    let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
    Arc::new(ImageAutomationAppState {
        source_service: Arc::new(ImageSourceService::new(db)),
        audit_service: RecordingAudit::new(),
        project_access_checker: None,
    })
}

fn put_request() -> PutImageSourceRequest {
    PutImageSourceRequest {
        image: "ghcr.io/org/app".to_string(),
        policy: PolicyKind::Tag,
        tag: Some("latest".to_string()),
        semver_range: None,
        tag_pattern: None,
        interval_seconds: None,
        paused: false,
    }
}

async fn get_rejection(auth: AuthContext, project_id: i32) -> Option<StatusCode> {
    get_image_source(
        RequireAuth(auth),
        State(guarded_state()),
        Path((project_id, 2)),
    )
    .await
    .err()
    .map(|problem| problem.status_code)
}

async fn put_rejection(auth: AuthContext, project_id: i32) -> Option<StatusCode> {
    put_image_source(
        RequireAuth(auth),
        State(guarded_state()),
        Extension(test_metadata()),
        Path((project_id, 2)),
        Json(put_request()),
    )
    .await
    .err()
    .map(|problem| problem.status_code)
}

async fn delete_rejection(auth: AuthContext, project_id: i32) -> Option<StatusCode> {
    delete_image_source(
        RequireAuth(auth),
        State(guarded_state()),
        Extension(test_metadata()),
        Path((project_id, 2)),
    )
    .await
    .err()
    .map(|problem| problem.status_code)
}

async fn sync_rejection(auth: AuthContext, project_id: i32) -> Option<StatusCode> {
    sync_image_source(
        RequireAuth(auth),
        State(guarded_state()),
        Extension(test_metadata()),
        Path((project_id, 2)),
        None,
    )
    .await
    .err()
    .map(|problem| problem.status_code)
}

/// The three writes, each as "was it refused with 403?".
async fn writes_forbidden(auth: impl Fn() -> AuthContext, project_id: i32) -> [bool; 3] {
    [
        put_rejection(auth(), project_id).await == Some(StatusCode::FORBIDDEN),
        delete_rejection(auth(), project_id).await == Some(StatusCode::FORBIDDEN),
        sync_rejection(auth(), project_id).await == Some(StatusCode::FORBIDDEN),
    ]
}

#[tokio::test]
async fn every_route_requires_authentication() {
    for (method, uri) in [
        (Method::GET, SOURCE_PATH),
        (Method::PUT, SOURCE_PATH),
        (Method::DELETE, SOURCE_PATH),
        (Method::POST, SYNC_PATH),
    ] {
        let response = configure_routes()
            .with_state(guarded_state())
            .oneshot(
                Request::builder()
                    .method(method.clone())
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"image":"ghcr.io/org/app","policy":"tag","tag":"latest"}"#,
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {uri} answered without an authenticated caller"
        );
    }
}

#[tokio::test]
async fn a_reader_can_read_a_source_and_change_nothing() {
    let reader = || AuthContext::new_session(test_user(1), Role::Reader);

    assert_ne!(
        get_rejection(reader(), 1).await,
        Some(StatusCode::FORBIDDEN),
        "Reader holds deployments:read"
    );
    assert_eq!(
        writes_forbidden(reader, 1).await,
        [true; 3],
        "pointing an environment at an image is a deploy, which a read-only role cannot do"
    );
}

#[tokio::test]
async fn an_api_key_needs_deployments_create_to_write() {
    let read_only = || {
        AuthContext::new_api_key(
            test_user(1),
            None,
            Some(vec![Permission::DeploymentsRead]),
            "read-key".to_string(),
            1,
        )
    };
    let deployer = || {
        AuthContext::new_api_key(
            test_user(1),
            None,
            Some(vec![Permission::DeploymentsCreate]),
            "deploy-key".to_string(),
            2,
        )
    };

    assert_ne!(
        get_rejection(read_only(), 1).await,
        Some(StatusCode::FORBIDDEN)
    );
    assert_eq!(writes_forbidden(read_only, 1).await, [true; 3]);

    assert_eq!(
        writes_forbidden(deployer, 1).await,
        [false; 3],
        "deployments:create is the permission that configures a source"
    );
    assert_eq!(
        get_rejection(deployer(), 1).await,
        Some(StatusCode::FORBIDDEN),
        "and it does not imply deployments:read"
    );
}

#[tokio::test]
async fn a_deployment_token_reaches_none_of_these_routes() {
    let token = || {
        AuthContext::new_deployment_token(
            1,
            None,
            None,
            9,
            "workload-token".to_string(),
            vec![DeploymentTokenPermission::FullAccess],
        )
    };

    // A deployment token is the credential a running workload holds. Even
    // with full access to its own project it carries no deployment
    // permission, so it can neither see nor choose the image its environment
    // is redeployed with.
    assert_eq!(get_rejection(token(), 1).await, Some(StatusCode::FORBIDDEN));
    assert_eq!(writes_forbidden(token, 1).await, [true; 3]);

    assert_eq!(
        get_rejection(token(), 77).await,
        Some(StatusCode::FORBIDDEN),
        "another project"
    );
    assert_eq!(writes_forbidden(token, 77).await, [true; 3]);
}

fn problem_of(error: ImageAutomationError) -> (StatusCode, serde_json::Value) {
    let problem = Problem::from(error);
    let body = serde_json::to_value(&problem.body).expect("problem body");
    (problem.status_code, body)
}

#[test]
fn errors_map_to_problem_details_with_the_ids_in_the_detail() {
    let (status, body) = problem_of(ImageAutomationError::SourceNotFound {
        project_id: 4,
        environment_id: 9,
    });
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["title"], "Image Source Not Found");
    assert_eq!(
        body["detail"],
        "Environment 9 of project 4 does not follow an image"
    );

    let (status, body) = problem_of(ImageAutomationError::EnvironmentNotFound {
        project_id: 4,
        environment_id: 9,
    });
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(
        body["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("Environment 9") && detail.contains("project 4")),
        "{body}"
    );

    for (error, title) in [
        (
            ImageAutomationError::InvalidImage(ImageRefError::Empty),
            "Invalid Image",
        ),
        (
            ImageAutomationError::InvalidPolicy(PolicyError::MissingTag),
            "Invalid Image Policy",
        ),
        (
            ImageAutomationError::InvalidInterval {
                interval_seconds: 5,
            },
            "Invalid Scan Interval",
        ),
        (
            ImageAutomationError::PreviewEnvironment {
                project_id: 4,
                environment_id: 9,
            },
            "Preview Environments Cannot Follow An Image",
        ),
    ] {
        let (status, body) = problem_of(error);
        assert_eq!(status, StatusCode::BAD_REQUEST, "{title}");
        assert_eq!(body["title"], title);
    }

    for error in [
        ImageAutomationError::ProjectNotDeployable {
            project_id: 4,
            reason: "it runs elsewhere".to_string(),
        },
        ImageAutomationError::HostDockerAccess {
            project_id: 4,
            slug: "infra".to_string(),
        },
        ImageAutomationError::SourcePaused {
            project_id: 4,
            environment_id: 9,
        },
        ImageAutomationError::ConcurrentWrite {
            project_id: 4,
            environment_id: 9,
        },
    ] {
        assert_eq!(problem_of(error).0, StatusCode::CONFLICT);
    }
}

#[test]
fn a_database_error_does_not_reach_the_response() {
    let (status, body) = problem_of(ImageAutomationError::Database {
        operation: "load the image source",
        source: sea_orm::DbErr::Custom(
            "connection to db.internal.example:5432 refused".to_string(),
        ),
    });

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!body.to_string().contains("db.internal.example"), "{body}");
}

// ---------------------------------------------------------------------------
// Against a real database: bodies, statuses and audit entries
// ---------------------------------------------------------------------------

fn admin() -> AuthContext {
    AuthContext::new_session(test_user(USER), Role::Admin)
}

/// What a client would receive: the status, and the body as JSON (`Null` for
/// an empty body).
async fn received(
    result: Result<impl IntoResponse, Problem>,
) -> Result<(StatusCode, serde_json::Value), Problem> {
    let response = result?.into_response();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("response body");
    let body = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("json body")
    };
    Ok((status, body))
}

fn database_state(
    test: &temps_test_utils::TestDatabase,
) -> (Arc<ImageAutomationAppState>, Arc<RecordingAudit>) {
    let audit = RecordingAudit::new();
    let state = Arc::new(ImageAutomationAppState {
        source_service: Arc::new(ImageSourceService::new(test.connection_arc())),
        audit_service: audit.clone(),
        project_access_checker: None,
    });
    (state, audit)
}

#[tokio::test]
async fn the_source_lifecycle_through_the_handlers_is_audited_with_the_caller() {
    let Some(test) = database().await else { return };
    let (state, audit) = database_state(&test);
    let path = || Path((PROJECT, ENVIRONMENT));

    // Not configured is an answer, not an error: the settings page asks this
    // for every environment.
    let (status, body) =
        received(get_image_source(RequireAuth(admin()), State(state.clone()), path()).await)
            .await
            .expect("status");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["configured"], false);
    assert_eq!(body["available"], true);
    assert!(body["unavailable_reason"].is_null(), "{body}");
    assert!(body["source"].is_null(), "{body}");

    let mut request = put_request();
    request.interval_seconds = Some(120);
    let (status, created) = received(
        put_image_source(
            RequireAuth(admin()),
            State(state.clone()),
            Extension(test_metadata()),
            path(),
            Json(request),
        )
        .await,
    )
    .await
    .expect("created");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(created["image"], "ghcr.io/org/app");
    assert_eq!(created["policy"], "tag");
    assert_eq!(created["tag"], "latest");
    assert_eq!(created["interval_seconds"], 120);
    assert_eq!(created["paused"], false);
    assert_eq!(created["configured_by"], USER);
    assert!(
        created["next_scan_at"]
            .as_str()
            .is_some_and(|at| at.ends_with('Z')),
        "timestamps are UTC ISO 8601: {created}"
    );

    let (_, body) =
        received(get_image_source(RequireAuth(admin()), State(state.clone()), path()).await)
            .await
            .expect("status");
    assert_eq!(body["configured"], true);
    assert_eq!(body["source"]["id"], created["id"]);

    let (status, synced) = received(
        sync_image_source(
            RequireAuth(admin()),
            State(state.clone()),
            Extension(test_metadata()),
            path(),
            Some(Json(Some(SyncImageSourceRequest { redeploy: true }))),
        )
        .await,
    )
    .await
    .expect("synced");
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(synced["id"], created["id"]);

    let (status, body) = received(
        delete_image_source(
            RequireAuth(admin()),
            State(state.clone()),
            Extension(test_metadata()),
            path(),
        )
        .await,
    )
    .await
    .expect("deleted");
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(body.is_null());

    let gone = delete_image_source(
        RequireAuth(admin()),
        State(state.clone()),
        Extension(test_metadata()),
        path(),
    )
    .await
    .err()
    .expect("already gone");
    assert_eq!(gone.status_code, StatusCode::NOT_FOUND);

    let entries = audit.entries();
    assert_eq!(
        entries
            .iter()
            .map(|(operation, user, _)| (operation.as_str(), *user))
            .collect::<Vec<_>>(),
        vec![
            ("IMAGE_SOURCE_SAVED", Some(USER)),
            ("IMAGE_SOURCE_SYNC_REQUESTED", Some(USER)),
            ("IMAGE_SOURCE_DELETED", Some(USER)),
        ],
        "one entry per successful write, none for the reads or the failed delete"
    );
    assert!(entries[0].2.contains("ghcr.io/org/app"), "{}", entries[0].2);
}

#[tokio::test]
async fn a_refused_write_is_a_problem_and_is_not_audited() {
    let Some(test) = database().await else { return };
    let (state, audit) = database_state(&test);

    let mut tagged = put_request();
    tagged.image = "ghcr.io/org/app:v1".to_string();
    let problem = put_image_source(
        RequireAuth(admin()),
        State(state.clone()),
        Extension(test_metadata()),
        Path((PROJECT, ENVIRONMENT)),
        Json(tagged),
    )
    .await
    .err()
    .expect("refused");

    assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);
    let body = serde_json::to_value(&problem.body).expect("problem body");
    assert_eq!(body["title"], "Invalid Image");
    assert!(audit.entries().is_empty());
    assert_eq!(
        state
            .source_service
            .get(PROJECT, ENVIRONMENT)
            .await
            .expect("lookup"),
        None
    );
}

/// The sync body is optional. Every way of leaving it out asks for a plain
/// scan, the documented `null` included, and none of them forgets the
/// attempted digest; only `redeploy: true` does.
#[tokio::test]
async fn a_sync_without_a_body_with_an_empty_one_or_with_null_is_a_plain_scan() {
    let Some(test) = database().await else { return };
    let (state, _audit) = database_state(&test);
    let service = state.source_service.clone();
    let source = crate::test_support::saved_source(&service).await;
    let uri = format!("/projects/{PROJECT}/environments/{ENVIRONMENT}/image-source/sync");
    let app = configure_routes()
        .with_state(state)
        .layer(Extension(test_metadata()))
        .layer(Extension(admin()));
    let post = |body: Option<&'static str>| {
        let request = Request::builder().method(Method::POST).uri(uri.as_str());
        let request = match body {
            Some(body) => request
                .header("content-type", "application/json")
                .body(Body::from(body)),
            None => request.body(Body::empty()),
        }
        .expect("request");
        app.clone().oneshot(request)
    };
    let attempted = crate::test_support::resolved("latest", &crate::test_support::digest('a'));

    for body in [
        None,
        Some("{}"),
        Some("null"),
        Some(r#"{"redeploy":false}"#),
    ] {
        let current = crate::test_support::reload(&test.connection_arc(), source.id).await;
        assert!(
            service
                .mark_attempted(&current, &attempted)
                .await
                .unwrap()
                .is_some()
                || current.last_attempted_digest == Some(attempted.digest.clone())
        );
        let response = post(body).await.expect("response");
        assert_eq!(response.status(), StatusCode::ACCEPTED, "{body:?}");
        assert_eq!(
            crate::test_support::reload(&test.connection_arc(), source.id)
                .await
                .last_attempted_digest,
            Some(attempted.digest.clone()),
            "{body:?} is not a redeploy"
        );
    }

    let response = post(Some(r#"{"redeploy":true}"#)).await.expect("response");
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(
        crate::test_support::reload(&test.connection_arc(), source.id)
            .await
            .last_attempted_digest,
        None
    );

    let response = post(Some("[1]")).await.expect("response");
    assert!(response.status().is_client_error(), "{}", response.status());
}

#[tokio::test]
async fn syncing_an_environment_that_follows_nothing_is_not_found() {
    let Some(test) = database().await else { return };
    let (state, audit) = database_state(&test);

    let problem = sync_image_source(
        RequireAuth(admin()),
        State(state),
        Extension(test_metadata()),
        Path((PROJECT, ENVIRONMENT)),
        None,
    )
    .await
    .err()
    .expect("nothing to sync");

    assert_eq!(problem.status_code, StatusCode::NOT_FOUND);
    assert!(audit.entries().is_empty());
}
