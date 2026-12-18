// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Who may learn about the deployment an `upload_request_id` started:
//! the lookup GET and a retried upload both answer only a caller that may
//! read deployments of the project.

use std::sync::Arc;

use async_trait::async_trait;
use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use axum::Router;
use sea_orm::{ActiveModelTrait, Set};
use temps_auth::{AuthContext, Permission, Role};
use temps_core::ProjectAccessChecker;
use temps_entities::deployments::{self, DeploymentMetadata};
use temps_entities::source_type::SourceType;
use temps_entities::upstream_config::UpstreamList;
use temps_entities::{environments, projects, users};
use temps_test_utils::TestDatabase;
use tower::ServiceExt;

use super::super::configure_routes;
use crate::handlers::deployments::tests::create_test_app_state_for_http;

const UPLOAD_REQUEST_ID: &str = "shared-upload-id";
/// A project member whose role may create deployments but not read them.
const CREATE_ONLY_MEMBER: i32 = 41;
/// A project member who may both create and read deployments.
const READING_MEMBER: i32 = 42;

/// Project roles by user: [`CREATE_ONLY_MEMBER`] may only create
/// deployments, [`READING_MEMBER`] may also read them.
struct ProjectRoles;

#[async_trait]
impl ProjectAccessChecker for ProjectRoles {
    async fn user_can_access_project(
        &self,
        _user_id: i32,
        _project_id: i32,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        Ok(true)
    }

    async fn effective_project_permissions(
        &self,
        user_id: i32,
        _project_id: i32,
    ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
        let mut permissions = vec![Permission::DeploymentsCreate.to_string()];
        if user_id == READING_MEMBER {
            permissions.push(Permission::DeploymentsRead.to_string());
        }
        Ok(Some(permissions))
    }
}

fn user(id: i32) -> users::Model {
    let now = chrono::Utc::now();
    users::Model {
        id,
        name: format!("User {id}"),
        email: format!("user-{id}@example.com"),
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

/// An API key that may create deployments and nothing else.
fn create_only_key() -> AuthContext {
    AuthContext::new_api_key(
        user(7),
        None,
        Some(vec![Permission::DeploymentsCreate]),
        "upload-only".to_string(),
        7,
    )
}

fn member(user_id: i32) -> AuthContext {
    AuthContext::new_session(user(user_id), Role::User)
}

struct Api {
    _test_db: TestDatabase,
    temp_dir: std::path::PathBuf,
    state: Arc<crate::handlers::types::AppState>,
    project_id: i32,
    environment_id: i32,
    /// The deployment another caller's upload started under
    /// [`UPLOAD_REQUEST_ID`].
    deployment: deployments::Model,
}

impl Drop for Api {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.temp_dir).ok();
    }
}

impl Api {
    /// `None` (the test skips) only when no container runtime is available.
    async fn start() -> Option<Self> {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(test_db) => test_db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping upload request access test: {error}");
                return None;
            }
            Err(error) => panic!("failed to prepare test database: {error}"),
        };
        let db = test_db.connection_arc();
        let temp_dir =
            std::env::temp_dir().join(format!("upload_request_access_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).expect("create temp dir");
        let mut state = create_test_app_state_for_http(db.clone(), temp_dir.clone()).await;
        Arc::get_mut(&mut state)
            .expect("test app state is not shared yet")
            .project_access_checker = Some(Arc::new(ProjectRoles));

        let project = projects::ActiveModel {
            name: Set("Upload project".to_string()),
            slug: Set("upload-project".to_string()),
            repo_name: Set("upload-repo".to_string()),
            repo_owner: Set("upload-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::Static),
            source_type: Set(SourceType::UploadedSource),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert project");
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Production".to_string()),
            slug: Set("production".to_string()),
            subdomain: Set(format!("upload-project-{}", project.id)),
            host: Set(format!("upload-project-{}.localhost", project.id)),
            upstreams: Set(UpstreamList::default()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert environment");
        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("upload-project-started-by-someone-else".to_string()),
            state: Set("running".to_string()),
            metadata: Set(Some(DeploymentMetadata {
                deployment_source_type: Some(SourceType::UploadedSource),
                ..Default::default()
            })),
            upload_request_id: Set(Some(UPLOAD_REQUEST_ID.to_string())),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert the other caller's source deployment");
        Some(Self {
            _test_db: test_db,
            temp_dir,
            state,
            project_id: project.id,
            environment_id: environment.id,
            deployment,
        })
    }

    /// The routes, with `caller` authenticated (none: unauthenticated).
    fn router(&self, caller: Option<AuthContext>) -> Router {
        let routes = configure_routes();
        let routes = match caller {
            Some(caller) => routes.layer(axum::middleware::from_fn(
                move |mut request: axum::extract::Request, next: axum::middleware::Next| {
                    let caller = caller.clone();
                    async move {
                        request.extensions_mut().insert(caller);
                        next.run(request).await
                    }
                },
            )),
            None => routes,
        };
        // Every request carries its metadata, as the server's middleware
        // adds it.
        routes
            .layer(axum::middleware::from_fn(
                |mut request: axum::extract::Request, next: axum::middleware::Next| async move {
                    request
                        .extensions_mut()
                        .insert(temps_core::RequestMetadata {
                            ip_address: "127.0.0.1".to_string(),
                            user_agent: "upload-request-access-test".to_string(),
                            headers: axum::http::HeaderMap::new(),
                            visitor_id_cookie: None,
                            session_id_cookie: None,
                            base_url: "http://127.0.0.1".to_string(),
                            scheme: "http".to_string(),
                            host: "127.0.0.1".to_string(),
                            is_secure: false,
                        });
                    next.run(request).await
                },
            ))
            .with_state(self.state.clone())
    }

    async fn send(
        &self,
        caller: Option<AuthContext>,
        request: Request<Body>,
    ) -> (StatusCode, String) {
        let response = self
            .router(caller)
            .oneshot(request)
            .await
            .expect("route the request");
        let status = response.status();
        let body = to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("read the body");
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    /// `GET …/deploy/source/{upload_request_id}`.
    async fn look_up(&self, caller: Option<AuthContext>) -> (StatusCode, String) {
        let uri = format!(
            "/projects/{}/environments/{}/deploy/source/{UPLOAD_REQUEST_ID}",
            self.project_id, self.environment_id
        );
        self.send(
            caller,
            Request::get(uri).body(Body::empty()).expect("request"),
        )
        .await
    }

    /// A source upload retried with [`UPLOAD_REQUEST_ID`]. The archive is
    /// not read: a known ID is answered before it is.
    async fn retry_upload(&self, caller: Option<AuthContext>) -> (StatusCode, String) {
        let uri = format!(
            "/projects/{}/environments/{}/deploy/source?upload_request_id={UPLOAD_REQUEST_ID}",
            self.project_id, self.environment_id
        );
        self.send(
            caller,
            Request::post(uri)
                .header(
                    header::CONTENT_TYPE,
                    "multipart/form-data; boundary=upload-boundary",
                )
                .body(Body::from("--upload-boundary--\r\n"))
                .expect("request"),
        )
        .await
    }

    /// Whether `body` gives away anything of the other caller's deployment.
    fn leaks_the_deployment(&self, body: &str) -> bool {
        body.contains(&self.deployment.slug)
            || body.contains(&format!("\"id\":{}", self.deployment.id))
            || body.contains("\"state\"")
    }
}

#[tokio::test]
async fn looking_up_an_upload_needs_authentication() {
    let Some(api) = Api::start().await else {
        return;
    };
    let (status, body) = api.look_up(None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(!api.leaks_the_deployment(&body), "{body}");
}

/// The lookup applies the project's own role, not only the instance-wide
/// permission and project visibility: a member whose project role may not
/// read deployments is refused.
#[tokio::test]
async fn looking_up_an_upload_needs_deployments_read_on_the_project() {
    let Some(api) = Api::start().await else {
        return;
    };
    let (status, body) = api.look_up(Some(member(CREATE_ONLY_MEMBER))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(!api.leaks_the_deployment(&body), "{body}");

    let (status, body) = api.look_up(Some(create_only_key())).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, body) = api.look_up(Some(member(READING_MEMBER))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains(&api.deployment.slug), "{body}");
}

#[tokio::test]
async fn retrying_an_upload_needs_authentication() {
    let Some(api) = Api::start().await else {
        return;
    };
    let (status, body) = api.retry_upload(None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(!api.leaks_the_deployment(&body), "{body}");
}

/// A caller that may create deployments but not read them sends another
/// caller's `upload_request_id`: it gets a conflict that names nothing of
/// that deployment, not its id, slug, state and creation time.
#[tokio::test]
async fn a_retry_by_a_caller_that_may_not_read_deployments_learns_nothing() {
    let Some(api) = Api::start().await else {
        return;
    };
    for (who, caller) in [
        ("an upload-only key", create_only_key()),
        ("a create-only project member", member(CREATE_ONLY_MEMBER)),
    ] {
        let (status, body) = api.retry_upload(Some(caller)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{who}: {body}");
        assert!(!api.leaks_the_deployment(&body), "{who}: {body}");
    }

    let (status, body) = api.retry_upload(Some(member(READING_MEMBER))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert!(body.contains(&api.deployment.slug), "{body}");
}

/// CodeRabbit on #2572: an `upload_request_id` an image upload holds is
/// refused to a source upload with a 409 that names no deployment. The
/// caller need only be allowed to create deployments, so the image
/// deployment's ID is not its to learn.
#[tokio::test]
async fn an_id_an_image_upload_holds_is_refused_without_naming_its_deployment() {
    let Some(api) = Api::start().await else {
        return;
    };
    let image = deployments::ActiveModel {
        project_id: Set(api.project_id),
        environment_id: Set(api.environment_id),
        slug: Set("upload-project-image-upload".to_string()),
        state: Set("running".to_string()),
        metadata: Set(Some(DeploymentMetadata {
            deployment_source_type: Some(SourceType::DockerImage),
            ..Default::default()
        })),
        upload_request_id: Set(Some("image-upload-id".to_string())),
        ..Default::default()
    }
    .insert(api.state.db.as_ref())
    .await
    .expect("insert the image upload's deployment");

    let uri = format!(
        "/projects/{}/environments/{}/deploy/source?upload_request_id=image-upload-id",
        api.project_id, api.environment_id
    );
    for (who, caller) in [
        ("an upload-only key", create_only_key()),
        ("a create-only project member", member(CREATE_ONLY_MEMBER)),
    ] {
        let (status, body) = api
            .send(
                Some(caller),
                Request::post(uri.clone())
                    .header(
                        header::CONTENT_TYPE,
                        "multipart/form-data; boundary=upload-boundary",
                    )
                    .body(Body::from("--upload-boundary--\r\n"))
                    .expect("request"),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{who}: {body}");
        assert!(
            !body.contains(&format!("deployment {}", image.id)) && !body.contains(&image.slug),
            "{who} learned the image deployment: {body}"
        );
    }
}

/// CodeRabbit on #2572: a retry of a committed upload reads no archive, so
/// it needs no upload permit. With every permit taken by uploads that are
/// streaming, the retry still gets its deployment back, not a 429.
#[tokio::test]
async fn a_retry_is_answered_while_every_upload_permit_is_taken() {
    let Some(api) = Api::start().await else {
        return;
    };
    let mut permits = Vec::new();
    while let Ok(permit) = super::super::ArchiveUploadPermit::acquire() {
        permits.push(permit);
    }
    assert!(!permits.is_empty(), "the permits were all free");
    let (status, body) = api.retry_upload(Some(member(READING_MEMBER))).await;
    drop(permits);
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert!(body.contains(&api.deployment.slug), "{body}");
}
