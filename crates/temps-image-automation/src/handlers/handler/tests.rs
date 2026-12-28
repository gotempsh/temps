// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use axum::body::Body;
use axum::extract::rejection::JsonRejection;
use axum::extract::Query;
use axum::http::{HeaderMap, Method, Request};
use sea_orm::{ConnectionTrait, DatabaseBackend, MockDatabase};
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
        paused: Some(false),
        version: None,
    }
}

fn version_query(version: &str) -> Query<DeleteImageSourceQuery> {
    Query(DeleteImageSourceQuery {
        version: version.to_string(),
    })
}

fn sync_request(
    version: &str,
    redeploy: bool,
) -> Result<Json<SyncImageSourceRequest>, JsonRejection> {
    Ok(Json(SyncImageSourceRequest {
        version: version.to_string(),
        redeploy,
    }))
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
        version_query("1.0"),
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
        sync_request("1.0", false),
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
        (
            Method::DELETE,
            "/projects/1/environments/2/image-source?version=1.0",
        ),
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
                        r#"{"image":"ghcr.io/org/app","policy":"tag","tag":"latest","version":"1.0"}"#,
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

/// A scan asked for without the version of the source that was read is the
/// documented `400` and a problem document, whatever is wrong with the body,
/// and nothing is asked of the service.
#[tokio::test]
async fn a_scan_request_without_a_version_is_a_400_problem() {
    for body in [r#"{"redeploy":true}"#, "{}", "", "not json"] {
        let response = configure_routes()
            .with_state(guarded_state())
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(SYNC_PATH)
                    .header("content-type", "application/json")
                    .extension(admin())
                    .extension(test_metadata())
                    .body(Body::from(body))
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body:?}");
        assert_eq!(
            response.headers()["content-type"],
            "application/problem+json",
            "{body:?}"
        );
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("response body");
        let problem: serde_json::Value = serde_json::from_slice(&bytes).expect("json body");
        assert_eq!(problem["title"], "Invalid Scan Request", "{body:?}");
        let detail = problem["detail"].as_str().expect("detail");
        assert!(
            detail.contains("environment 2 in project 1") && detail.contains("`version`"),
            "{body:?}: {detail}"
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

    let (status, body) = problem_of(ImageAutomationError::SourceChanged {
        project_id: 4,
        environment_id: 9,
    });
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["title"], "Image Source Changed");
    assert!(
        body["detail"].as_str().is_some_and(|detail| {
            detail.contains("environment 9")
                && detail.contains("project 4")
                && detail.contains("Nothing was written")
        }),
        "{body}"
    );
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
    let version = created["version"].as_str().expect("a version").to_string();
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
            sync_request(&version, true),
        )
        .await,
    )
    .await
    .expect("synced");
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(synced["id"], created["id"]);
    assert_eq!(
        synced["version"], created["version"],
        "asking for a scan does not change what was configured"
    );

    let (status, body) = received(
        delete_image_source(
            RequireAuth(admin()),
            State(state.clone()),
            Extension(test_metadata()),
            path(),
            version_query(&version),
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
        version_query(&version),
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

/// A scan is asked for on the strength of what the caller was shown, so the
/// request has to say which configuration that was. Only `redeploy: true`
/// forgets the attempted digest.
#[tokio::test]
async fn a_sync_names_the_version_it_was_shown_and_only_redeploy_forgets_the_attempt() {
    let Some(test) = database().await else { return };
    let (state, audit) = database_state(&test);
    let service = state.source_service.clone();
    let source = crate::test_support::saved_source(&service).await;
    let version = crate::services::config_version(&source);
    let uri = format!("/projects/{PROJECT}/environments/{ENVIRONMENT}/image-source/sync");
    let app = configure_routes()
        .with_state(state)
        .layer(Extension(test_metadata()))
        .layer(Extension(admin()));
    let post = |body: Option<String>| {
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
    assert!(service
        .mark_attempted(&source, &attempted)
        .await
        .unwrap()
        .is_some());
    let stored = || async { crate::test_support::reload(&test.connection_arc(), source.id).await };

    // No version, no scan.
    for body in [
        None,
        Some("{}".to_string()),
        Some("null".to_string()),
        Some(r#"{"redeploy":true}"#.to_string()),
    ] {
        let response = post(body.clone()).await.expect("response");
        assert!(
            response.status().is_client_error(),
            "{body:?}: {}",
            response.status()
        );
    }
    assert_eq!(stored().await.claim_seq, source.claim_seq);
    assert_eq!(
        stored().await.last_attempted_digest,
        Some(attempted.digest.clone())
    );
    assert!(audit.entries().is_empty());

    for body in [
        format!(r#"{{"version":"{version}"}}"#),
        format!(r#"{{"version":"{version}","redeploy":false}}"#),
    ] {
        let response = post(Some(body.clone())).await.expect("response");
        assert_eq!(response.status(), StatusCode::ACCEPTED, "{body}");
        assert_eq!(
            stored().await.last_attempted_digest,
            Some(attempted.digest.clone()),
            "{body} is not a redeploy"
        );
    }

    let response = post(Some(format!(
        r#"{{"version":"{version}","redeploy":true}}"#
    )))
    .await
    .expect("response");
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(stored().await.last_attempted_digest, None);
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
        sync_request("1.0", false),
    )
    .await
    .err()
    .expect("nothing to sync");

    assert_eq!(problem.status_code, StatusCode::NOT_FOUND);
    assert!(audit.entries().is_empty());
}

/// A change made on a page that is out of date is refused with a 409 that
/// says so, writes nothing and is not audited; the same request with the
/// version that is current applies.
#[tokio::test]
async fn a_write_for_a_version_that_is_no_longer_current_is_a_409_and_writes_nothing() {
    let Some(test) = database().await else { return };
    let (state, audit) = database_state(&test);
    let service = state.source_service.clone();
    let shown = crate::test_support::saved_source(&service).await;
    let shown_version = crate::services::config_version(&shown);
    // Somebody else saves another interval.
    let mut other = put_request();
    other.interval_seconds = Some(900);
    other.version = Some(shown_version.clone());
    let (_, current) = received(
        put_image_source(
            RequireAuth(admin()),
            State(state.clone()),
            Extension(test_metadata()),
            Path((PROJECT, ENVIRONMENT)),
            Json(other),
        )
        .await,
    )
    .await
    .expect("the shown version is current");
    let current_version = current["version"].as_str().expect("version").to_string();
    assert_ne!(current_version, shown_version);
    assert_eq!(audit.entries().len(), 1);
    let stored = crate::test_support::reload(&test.connection_arc(), shown.id).await;

    let app = configure_routes()
        .with_state(state.clone())
        .layer(Extension(test_metadata()))
        .layer(Extension(admin()));
    let base = format!("/projects/{PROJECT}/environments/{ENVIRONMENT}/image-source");
    let send = |method: Method, uri: String, body: Option<String>| {
        let request = Request::builder().method(method).uri(uri);
        let request = match body {
            Some(body) => request
                .header("content-type", "application/json")
                .body(Body::from(body)),
            None => request.body(Body::empty()),
        }
        .expect("request");
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.expect("response");
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .expect("body");
            let body: serde_json::Value =
                serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
            (status, body)
        }
    };
    let pause = |version: &str| {
        format!(
            r#"{{"image":"ghcr.io/org/app","policy":"tag","tag":"latest","interval_seconds":900,"paused":true,"version":"{version}"}}"#
        )
    };

    for (what, method, uri, body) in [
        (
            "save",
            Method::PUT,
            base.clone(),
            Some(pause(&shown_version)),
        ),
        (
            "remove",
            Method::DELETE,
            format!("{base}?version={shown_version}"),
            None,
        ),
        (
            "deploy again",
            Method::POST,
            format!("{base}/sync"),
            Some(format!(
                r#"{{"version":"{shown_version}","redeploy":true}}"#
            )),
        ),
    ] {
        let (status, problem) = send(method, uri, body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{what}: {problem}");
        assert_eq!(problem["title"], "Image Source Changed", "{what}");
        assert!(
            problem["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("changed, replaced or removed")),
            "{what}: {problem}"
        );
    }
    // A removal has to say which source it removes.
    let (status, _) = send(Method::DELETE, base.clone(), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        crate::test_support::reload(&test.connection_arc(), shown.id).await,
        stored,
        "a refused write changed the source"
    );
    assert_eq!(audit.entries().len(), 1, "a refused write was audited");

    // With the version that is current, each of them applies, and the audit
    // entry of the removal describes the row that was removed.
    let (status, paused) = send(Method::PUT, base.clone(), Some(pause(&current_version))).await;
    assert_eq!(status, StatusCode::OK, "{paused}");
    assert_eq!(paused["paused"], true);
    let paused_version = paused["version"].as_str().expect("version").to_string();
    let (status, _) = send(
        Method::DELETE,
        format!("{base}?version={paused_version}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let entries = audit.entries();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[2].0, "IMAGE_SOURCE_DELETED");
    assert!(
        entries[2].2.contains(r#""paused":true"#) && entries[2].2.contains("900"),
        "{}",
        entries[2].2
    );
}

/// Lets a write reach its audit entry, then holds the entry until released.
struct GatedAudit {
    reached: tokio::sync::Notify,
    release: tokio::sync::Notify,
    recorded: Arc<RecordingAudit>,
}

#[async_trait::async_trait]
impl temps_core::AuditLogger for GatedAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn temps_core::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        self.reached.notify_one();
        self.release.notified().await;
        self.recorded.create_audit_log(operation).await
    }
}

/// A client that goes away while its write is being audited: the request's
/// future is dropped. The write is committed by then, so its audit entry has
/// to be written all the same.
#[tokio::test]
async fn a_write_whose_client_went_away_is_still_audited() {
    let Some(test) = database().await else { return };
    let audit = Arc::new(GatedAudit {
        reached: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        recorded: RecordingAudit::new(),
    });
    let state = Arc::new(ImageAutomationAppState {
        source_service: Arc::new(ImageSourceService::new(test.connection_arc())),
        audit_service: audit.clone(),
        project_access_checker: None,
    });
    let service = state.source_service.clone();

    for operation in [
        "IMAGE_SOURCE_SAVED",
        "IMAGE_SOURCE_SYNC_REQUESTED",
        "IMAGE_SOURCE_DELETED",
    ] {
        let version = match service.get(PROJECT, ENVIRONMENT).await.unwrap() {
            Some(source) => crate::services::config_version(&source),
            None => String::new(),
        };
        let state = state.clone();
        let request = tokio::spawn(async move {
            let auth = RequireAuth(admin());
            let metadata = Extension(test_metadata());
            let path = Path((PROJECT, ENVIRONMENT));
            match operation {
                "IMAGE_SOURCE_SAVED" => {
                    put_image_source(auth, State(state), metadata, path, Json(put_request()))
                        .await
                        .map(|_| ())
                }
                "IMAGE_SOURCE_SYNC_REQUESTED" => sync_image_source(
                    auth,
                    State(state),
                    metadata,
                    path,
                    sync_request(&version, false),
                )
                .await
                .map(|_| ()),
                _ => {
                    delete_image_source(auth, State(state), metadata, path, version_query(&version))
                        .await
                        .map(|_| ())
                }
            }
        });
        // The write is committed and its audit entry is being written.
        tokio::time::timeout(std::time::Duration::from_secs(30), audit.reached.notified())
            .await
            .unwrap_or_else(|_| panic!("{operation}: the write never reached its audit entry"));
        let before = audit.recorded.entries().len();

        // The client disconnects: the server drops the request.
        request.abort();
        assert!(request.await.expect_err("aborted").is_cancelled());

        audit.release.notify_one();
        let mut entries = audit.recorded.entries();
        for _ in 0..200 {
            if entries.len() > before {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            entries = audit.recorded.entries();
        }
        assert_eq!(
            entries.len(),
            before + 1,
            "{operation}: the write is stored and nothing says who made it"
        );
        assert_eq!(entries[before].0, operation);
        assert_eq!(entries[before].1, Some(USER));
    }
    assert_eq!(service.get(PROJECT, ENVIRONMENT).await.unwrap(), None);
}

// ---------------------------------------------------------------------------
// API keys confined to a project or to one environment
// ---------------------------------------------------------------------------

fn scoped_key(permissions: Vec<Permission>, environment_id: Option<i32>) -> AuthContext {
    AuthContext::new_api_key(
        test_user(USER),
        None,
        Some(permissions),
        "deploy-key".to_string(),
        41,
    )
    .with_api_key_scope(Some(temps_authz::ApiKeyScope {
        project_id: PROJECT,
        environment_id,
    }))
}

/// The four routes as a key confined to a project (or to one environment of
/// it) reaches them, through the extractor that enforces the confinement.
/// Returns `(status, problem title)` for GET, PUT, POST sync and DELETE.
async fn as_key(
    state: &Arc<ImageAutomationAppState>,
    auth: AuthContext,
    project_id: i32,
    environment_id: i32,
) -> Vec<(StatusCode, String)> {
    let app = configure_routes()
        .with_state(state.clone())
        .layer(Extension(test_metadata()))
        .layer(Extension(auth));
    let base = format!("/api/projects/{project_id}/environments/{environment_id}/image-source");
    let mut answers = Vec::new();
    let mut version = String::from("0.0");
    for (method, uri, body) in [
        (Method::GET, base.clone(), None),
        (
            Method::PUT,
            base.clone(),
            Some(r#"{"image":"ghcr.io/org/app","policy":"tag","tag":"latest"}"#.to_string()),
        ),
        (Method::POST, format!("{base}/sync"), None),
        (Method::DELETE, base.clone(), None),
    ] {
        let (uri, body) = match method {
            Method::POST => (uri, Some(format!(r#"{{"version":"{version}"}}"#))),
            Method::DELETE => (format!("{uri}?version={version}"), None),
            _ => (uri, body),
        };
        let request = Request::builder().method(method).uri(uri.as_str());
        let request = match body {
            Some(body) => request
                .header("content-type", "application/json")
                .body(Body::from(body)),
            None => request.body(Body::empty()),
        }
        .expect("request");
        // The server nests these routes under `/api`.
        let response = Router::new()
            .nest("/api", app.clone())
            .oneshot(request)
            .await
            .expect("response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("body");
        let body: serde_json::Value =
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        if let Some(saved) = body["version"].as_str() {
            version = saved.to_string();
        }
        answers.push((
            status,
            body["title"].as_str().unwrap_or_default().to_string(),
        ));
    }
    answers
}

#[tokio::test]
async fn a_key_confined_to_a_project_manages_the_image_source_of_its_own_environments() {
    let Some(test) = database().await else { return };
    test.connection_arc()
        .execute_unprepared(
            "INSERT INTO projects(id, name, repo_name, repo_owner, directory, main_branch, preset, \
                 slug, created_at, updated_at) \
             VALUES (7102, 'Other', 'repo', 'owner', '/', 'main', 'dockerfile', 'other', now(), now()); \
             INSERT INTO environments(id, name, slug, subdomain, host, upstreams, project_id, \
                 created_at, updated_at) \
             VALUES (7203, 'Production', 'production', 'other-production', '', '[]', 7102, now(), now())",
        )
        .await
        .expect("another project");
    let (state, audit) = database_state(&test);
    let deployer = |environment_id: Option<i32>| {
        scoped_key(
            vec![Permission::DeploymentsRead, Permission::DeploymentsCreate],
            environment_id,
        )
    };
    let statuses = |answers: &[(StatusCode, String)]| -> Vec<StatusCode> {
        answers.iter().map(|(status, _)| *status).collect()
    };
    let all_used = vec![
        StatusCode::OK,
        StatusCode::OK,
        StatusCode::ACCEPTED,
        StatusCode::NO_CONTENT,
    ];
    let scope_denied = vec![(StatusCode::FORBIDDEN, "API Key Scope Denied".to_string()); 4];

    // Its own project: every environment of it.
    for environment in [ENVIRONMENT, crate::test_support::OTHER_ENVIRONMENT] {
        let answers = as_key(&state, deployer(None), PROJECT, environment).await;
        assert_eq!(
            statuses(&answers),
            all_used,
            "environment {environment}: {answers:?}"
        );
    }
    assert_eq!(audit.entries().len(), 6, "three writes on each environment");

    // Another project.
    assert_eq!(
        as_key(&state, deployer(None), 7102, 7203).await,
        scope_denied
    );

    // A key for one environment: that one, and not its sibling.
    let answers = as_key(&state, deployer(Some(ENVIRONMENT)), PROJECT, ENVIRONMENT).await;
    assert_eq!(statuses(&answers), all_used, "{answers:?}");
    assert_eq!(
        as_key(
            &state,
            deployer(Some(ENVIRONMENT)),
            PROJECT,
            crate::test_support::OTHER_ENVIRONMENT
        )
        .await,
        scope_denied
    );
    assert_eq!(
        as_key(&state, deployer(Some(ENVIRONMENT)), 7102, 7203).await,
        scope_denied
    );

    // A read-only key reads, and writes nothing.
    let before = audit.entries().len();
    let answers = as_key(
        &state,
        scoped_key(vec![Permission::DeploymentsRead], None),
        PROJECT,
        ENVIRONMENT,
    )
    .await;
    assert_eq!(
        statuses(&answers),
        vec![
            StatusCode::OK,
            StatusCode::FORBIDDEN,
            StatusCode::FORBIDDEN,
            StatusCode::FORBIDDEN
        ],
        "{answers:?}"
    );
    assert!(
        answers[1..]
            .iter()
            .all(|(_, title)| title != "API Key Scope Denied"),
        "refused for the permission it lacks, not for where it reached: {answers:?}"
    );
    assert_eq!(audit.entries().len(), before);
    assert_eq!(
        state
            .source_service
            .get(PROJECT, ENVIRONMENT)
            .await
            .unwrap(),
        None
    );
}
