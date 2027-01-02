// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Source uploads keyed by an `upload_request_id`. Who may learn about the
//! deployment one started: the lookup GET and a retried upload both answer
//! only a caller that may read deployments of the project. And once its
//! deployment is committed under the ID, it is started or settled as failed
//! even when the client goes away.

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
pub(super) const READING_MEMBER: i32 = 42;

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

pub(super) fn member(user_id: i32) -> AuthContext {
    AuthContext::new_session(user(user_id), Role::User)
}

pub(super) struct Api {
    _test_db: TestDatabase,
    temp_dir: std::path::PathBuf,
    pub(super) state: Arc<crate::handlers::types::AppState>,
    pub(super) project_id: i32,
    pub(super) environment_id: i32,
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
    pub(super) async fn start() -> Option<Self> {
        Self::start_with(|_| {}).await
    }

    /// [`Api::start`], with `configure` applied to the app state first.
    async fn start_with(
        configure: impl FnOnce(&mut crate::handlers::types::AppState),
    ) -> Option<Self> {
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
        let state_mut = Arc::get_mut(&mut state).expect("test app state is not shared yet");
        state_mut.project_access_checker = Some(Arc::new(ProjectRoles));
        configure(state_mut);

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

    pub(super) async fn send(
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

/// A ZIP archive with one small page, as `temps deploy drop` uploads.
fn source_archive() -> Vec<u8> {
    use std::io::Write as _;
    let mut buffer = Vec::new();
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buffer));
    zip.start_file("index.html", zip::write::SimpleFileOptions::default())
        .expect("start the archive entry");
    zip.write_all(b"<h1>hello</h1>")
        .expect("write the archive entry");
    zip.finish().expect("finish the archive");
    buffer
}

/// The multipart body of [`source_archive`].
fn source_upload_body() -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(
        b"--upload-boundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"source.zip\"\r\nContent-Type: application/zip\r\n\r\n",
    );
    body.extend_from_slice(&source_archive());
    body.extend_from_slice(b"\r\n--upload-boundary--\r\n");
    body
}

/// A source upload of `body` under `upload_request_id`.
fn source_upload_of(api: &Api, upload_request_id: &str, body: Body) -> Request<Body> {
    Request::post(format!(
        "/projects/{}/environments/{}/deploy/source?upload_request_id={upload_request_id}",
        api.project_id, api.environment_id
    ))
    .header(
        header::CONTENT_TYPE,
        "multipart/form-data; boundary=upload-boundary",
    )
    .body(body)
    .expect("request")
}

/// A source upload of [`source_archive`] under `upload_request_id`.
fn source_upload(api: &Api, upload_request_id: &str) -> Request<Body> {
    source_upload_of(api, upload_request_id, Body::from(source_upload_body()))
}

/// Greptile on #2609: the environment is checked before the archive is read,
/// and the archive takes as long as the client likes. Whatever makes the
/// deployment wait for a second person while it streams is seen before the
/// deployment is created; with approvals off protection changes nothing.
#[tokio::test]
async fn an_upload_is_refused_when_it_needs_a_second_person_by_the_time_it_is_read() {
    use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, PaginatorTrait, QueryFilter};

    const PROTECT: &str = "UPDATE environments SET protected = true";
    const APPROVALS_ON: &str = "INSERT INTO approval_settings (id, enabled) VALUES (1, true) \
                                ON CONFLICT (id) DO UPDATE SET enabled = true";
    for (what, before, meanwhile, refused) in [
        ("protected while it streams", APPROVALS_ON, PROTECT, true),
        ("approvals on while it streams", PROTECT, APPROVALS_ON, true),
        ("approvals off", "SELECT 1", PROTECT, false),
    ] {
        let Some(api) = Api::start().await else {
            return;
        };
        let db = api.state.db.clone();
        db.execute_unprepared(before).await.expect("set up");
        let staging = api.state.data_dir.join("source-bundles");
        let staged = || std::fs::read_dir(&staging).map_or(0, |entries| entries.count());

        // Another test may briefly hold every upload permit: retry on its 429.
        let mut upload = None;
        for _ in 0..50 {
            let (send, receive) =
                tokio::sync::mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(2);
            let body =
                Body::from_stream(futures::stream::unfold(receive, |mut receive| async move {
                    receive.recv().await.map(|chunk| (chunk, receive))
                }));
            let mut whole = source_upload_body();
            let rest = whole.split_off(whole.len() / 2);
            send.send(Ok(whole.into()))
                .await
                .expect("send the first half");
            let router = api.router(Some(member(READING_MEMBER)));
            let handle =
                tokio::spawn(router.oneshot(source_upload_of(&api, "checked-early", body)));
            // The archive is staged only once the environment was checked.
            for _ in 0..300 {
                if handle.is_finished() || staged() > 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            if !handle.is_finished() {
                assert!(staged() > 0, "{what}: the upload never started reading");
                upload = Some((send, rest, handle));
                break;
            }
            let response = handle.await.expect("the request task").expect("route");
            assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS, "{what}");
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let (send, rest, handle) = upload.expect("an upload permit");

        db.execute_unprepared(meanwhile)
            .await
            .expect("changed while it streams");
        send.send(Ok(rest.into())).await.expect("send the rest");
        drop(send);
        let response = handle.await.expect("the request task").expect("route");
        let status = response.status();
        let body = to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("read the body");
        let body = String::from_utf8_lossy(&body).into_owned();

        let created = deployments::Entity::find()
            .filter(deployments::Column::UploadRequestId.eq("checked-early"))
            .count(db.as_ref())
            .await
            .expect("count deployments");
        if refused {
            assert_eq!(status, StatusCode::FORBIDDEN, "{what}: {body}");
            assert!(body.contains("APPROVAL_NOT_AVAILABLE"), "{what}: {body}");
            assert_eq!(created, 0, "{what}");
            assert_eq!(staged(), 0, "{what}: the archive was left behind");
            let bundles = temps_entities::source_bundles::Entity::find()
                .count(db.as_ref())
                .await
                .expect("count bundles");
            assert_eq!(bundles, 0, "{what}");
        } else {
            assert_ne!(status, StatusCode::FORBIDDEN, "{what}: {body}");
            assert_eq!(created, 1, "{what}: {status} {body}");
        }
    }
}

/// A daemon that loads whatever it is given and remembers which images it
/// still has. With a database, somebody protects the environment while it
/// loads one.
#[derive(Default)]
struct ImageStore {
    protects: Option<Arc<sea_orm::DatabaseConnection>>,
    /// Every image it loaded, and whether it still has it.
    images: std::sync::Mutex<std::collections::BTreeMap<String, bool>>,
}

impl ImageStore {
    fn images(&self) -> Vec<(String, bool)> {
        let images = self.images.lock().expect("the images");
        images.clone().into_iter().collect()
    }
}

#[async_trait]
impl temps_deployer::ImageBuilder for ImageStore {
    async fn build_image(
        &self,
        _request: temps_deployer::BuildRequest,
    ) -> Result<temps_deployer::BuildResult, temps_deployer::BuilderError> {
        unimplemented!("an upload builds nothing")
    }

    async fn build_image_with_callback(
        &self,
        _request: temps_deployer::BuildRequestWithCallback,
    ) -> Result<temps_deployer::BuildResult, temps_deployer::BuilderError> {
        unimplemented!("an upload builds nothing")
    }

    async fn import_image(
        &self,
        _image_path: std::path::PathBuf,
        tag: &str,
    ) -> Result<String, temps_deployer::BuilderError> {
        use sea_orm::ConnectionTrait;
        if let Some(db) = &self.protects {
            db.execute_unprepared("UPDATE environments SET protected = true")
                .await
                .expect("protect the environment");
        }
        let mut images = self.images.lock().expect("the images");
        images.insert(tag.to_string(), true);
        Ok(tag.to_string())
    }

    async fn extract_from_image(
        &self,
        _image_name: &str,
        _source_path: &str,
        _destination_path: &std::path::Path,
    ) -> Result<(), temps_deployer::BuilderError> {
        unimplemented!("an upload extracts nothing")
    }

    async fn list_images(&self) -> Result<Vec<String>, temps_deployer::BuilderError> {
        Ok(Vec::new())
    }

    async fn remove_image(&self, image_name: &str) -> Result<(), temps_deployer::BuilderError> {
        let mut images = self.images.lock().expect("the images");
        images.insert(image_name.to_string(), false);
        Ok(())
    }

    async fn inspect_image(
        &self,
        image_name: &str,
    ) -> Result<temps_deployer::ImageInfo, temps_deployer::BuilderError> {
        Ok(temps_deployer::ImageInfo {
            id: "sha256:uploaded".to_string(),
            architecture: "amd64".to_string(),
            os: "linux".to_string(),
            platform: "linux/amd64".to_string(),
            size_bytes: 0,
            tags: vec![image_name.to_string()],
            repo_digests: Vec::new(),
            created: None,
            working_dir: None,
            config: None,
        })
    }

    async fn save_image(
        &self,
        _image_name: &str,
        _output_path: &std::path::Path,
    ) -> Result<(), temps_deployer::BuilderError> {
        unimplemented!("an upload saves nothing")
    }

    fn get_native_platform(&self) -> String {
        "linux/amd64".to_string()
    }
}

/// The uploader can correct an archive, and nobody but the operator can a
/// daemon.
#[test]
fn a_refused_archive_is_the_uploaders_to_correct() {
    use temps_deployer::BuilderError;
    use temps_docker_util::image_archive::ImageArchiveError;

    let refused = |source| BuilderError::ImageArchive {
        image: "temps.internal/upload:immutable".to_string(),
        source,
    };
    for (error, status, says) in [
        (
            refused(ImageArchiveError::SeveralImages),
            StatusCode::BAD_REQUEST,
            "more than one image",
        ),
        (
            refused(ImageArchiveError::Stopped),
            StatusCode::INTERNAL_SERVER_ERROR,
            "stopped before",
        ),
        (
            BuilderError::Other("no space left".to_string()),
            StatusCode::INTERNAL_SERVER_ERROR,
            "no space left",
        ),
    ] {
        let problem = super::super::import_problem(error);
        assert_eq!(problem.status_code, status);
        let detail = problem.body["detail"].as_str().expect("a detail");
        assert!(detail.contains(says), "{detail}");
    }
}

/// An upload refused for a second person, or never numbered, certainly has no
/// deployment: after any other database error the row may be there, and its
/// image must be too.
#[tokio::test]
async fn only_a_refused_uploads_image_is_removed() {
    use crate::handlers::protected_environment::uploaded_image_insert_problem;
    use crate::services::DeploymentInsertError;

    let refused = DeploymentInsertError::NeedsSecondPerson {
        project_id: 5,
        environment_id: 9,
        environment_name: "production".to_string(),
    };
    let unnumbered = DeploymentInsertError::Number {
        project_id: 5,
        source: sea_orm::DbErr::Custom("connection reset".to_string()),
    };
    let uncertain = DeploymentInsertError::Database {
        project_id: 5,
        environment_id: 9,
        source: sea_orm::DbErr::Custom("connection reset".to_string()),
    };
    for (error, status, kept) in [
        (refused, StatusCode::FORBIDDEN, false),
        (unnumbered, StatusCode::INTERNAL_SERVER_ERROR, false),
        (uncertain, StatusCode::INTERNAL_SERVER_ERROR, true),
    ] {
        let store = ImageStore::default();
        for tag in ["this-upload", "another-upload"] {
            temps_deployer::ImageBuilder::import_image(&store, "image.tar".into(), tag)
                .await
                .expect("load");
        }
        let problem = uploaded_image_insert_problem(&store, "this-upload", error).await;
        assert_eq!(problem.status_code, status);
        assert_eq!(
            store.images(),
            [
                ("another-upload".to_string(), true),
                ("this-upload".to_string(), kept)
            ]
        );
    }
}

/// An environment protected while the daemon loads an uploaded image: the
/// deployment is refused, and the image nothing names any more is not left
/// in the daemon.
#[tokio::test]
async fn an_image_upload_refused_after_it_was_loaded_leaves_no_image_behind() {
    use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, PaginatorTrait, QueryFilter};

    let mut store = None;
    let Some(api) = Api::start_with(|state| {
        let images = Arc::new(ImageStore {
            protects: Some(state.db.clone()),
            ..Default::default()
        });
        state.image_builder = images.clone();
        store = Some(images);
    })
    .await
    else {
        return;
    };
    let store = store.expect("the image store");
    let db = api.state.db.clone();
    for setup in [
        "UPDATE projects SET source_type = 'docker_image'",
        "INSERT INTO approval_settings (id, enabled) VALUES (1, true) \
         ON CONFLICT (id) DO UPDATE SET enabled = true",
    ] {
        db.execute_unprepared(setup).await.expect("set up");
    }

    let upload = Request::post(format!(
        "/projects/{}/environments/{}/deploy/image-upload?upload_request_id=image-checked-early",
        api.project_id, api.environment_id
    ))
    .header(
        header::CONTENT_TYPE,
        "multipart/form-data; boundary=upload-boundary",
    )
    .body(Body::from(
        "--upload-boundary\r\nContent-Disposition: form-data; name=\"file\"; \
         filename=\"image.tar\"\r\n\r\nlayers\r\n--upload-boundary--\r\n",
    ))
    .expect("request");
    let (status, body) = api.send(Some(member(READING_MEMBER)), upload).await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("APPROVAL_NOT_AVAILABLE"), "{body}");
    let created = deployments::Entity::find()
        .filter(deployments::Column::UploadRequestId.eq("image-checked-early"))
        .count(db.as_ref())
        .await
        .expect("count deployments");
    assert_eq!(created, 0);
    let images = store.images();
    assert_eq!(images.len(), 1, "one image was loaded: {images:?}");
    assert!(!images[0].1, "the image was left behind: {images:?}");
}

/// Astra on #2572: a client that disconnects after its upload's deployment
/// is committed, while the deployment is being planned, drops the handler.
/// Planning and what follows it must still run: otherwise the deployment
/// stays pending with nothing to run it, and every retry with its
/// `upload_request_id` is told it started. Planning is held at its job
/// insert by a table lock while the request is dropped; once released, the
/// deployment is settled (here failed, as the test queue has no consumer),
/// never left pending.
#[tokio::test]
async fn an_upload_dropped_while_planning_is_still_settled() {
    use sea_orm::{
        ColumnTrait, ConnectionTrait, DatabaseBackend, EntityTrait, QueryFilter, Statement,
        TransactionTrait,
    };

    let Some(api) = Api::start().await else {
        return;
    };
    let db = api.state.db.clone();
    let upload_request_id = "dropped-while-planning";

    let lock = db
        .as_ref()
        .begin()
        .await
        .expect("begin the lock transaction");
    lock.execute_unprepared("LOCK TABLE deployment_jobs IN EXCLUSIVE MODE")
        .await
        .expect("lock the planned jobs table");

    // Another test may briefly hold every upload permit: retry on its 429.
    let mut request = None;
    for _ in 0..50 {
        let router = api.router(Some(member(READING_MEMBER)));
        let handle = tokio::spawn(router.oneshot(source_upload(&api, upload_request_id)));
        // Wait until planning is blocked on the lock, or the request ends.
        let mut planning_blocked = false;
        for _ in 0..300 {
            if handle.is_finished() {
                break;
            }
            let waiting = db
                .query_one(Statement::from_string(
                    DatabaseBackend::Postgres,
                    "SELECT count(*) AS waiting FROM pg_locks l JOIN pg_class c ON c.oid = l.relation \
                     WHERE c.relname = 'deployment_jobs' AND NOT l.granted",
                ))
                .await
                .expect("read lock waits")
                .and_then(|row| row.try_get::<i64>("", "waiting").ok())
                .unwrap_or(0);
            if waiting > 0 {
                planning_blocked = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        if planning_blocked {
            request = Some(handle);
            break;
        }
        let response = handle
            .await
            .expect("the request task")
            .expect("route the request");
        assert_eq!(
            response.status(),
            StatusCode::TOO_MANY_REQUESTS,
            "the upload ended before planning reached the lock"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let request = request.expect("planning never reached the job insert");

    let pending = deployments::Entity::find()
        .filter(deployments::Column::UploadRequestId.eq(upload_request_id))
        .one(db.as_ref())
        .await
        .expect("read the upload's deployment")
        .expect("the upload's deployment is committed before planning");
    assert_eq!(pending.state, "pending");

    // The client goes away: its handler future is dropped mid-planning.
    request.abort();
    let _ = request.await;
    lock.rollback().await.expect("release the lock");

    let mut state = pending.state.clone();
    for _ in 0..300 {
        state = deployments::Entity::find_by_id(pending.id)
            .one(db.as_ref())
            .await
            .expect("read the upload's deployment")
            .map(|deployment| deployment.state)
            .unwrap_or_else(|| "removed".to_string());
        if state != "pending" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(
        state, "failed",
        "a deployment whose upload was dropped mid-planning was left {state}"
    );
}

/// The deployment the upload under `upload_request_id` committed.
async fn uploaded_deployment(api: &Api, upload_request_id: &str) -> deployments::Model {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    deployments::Entity::find()
        .filter(deployments::Column::UploadRequestId.eq(upload_request_id))
        .one(api.state.db.as_ref())
        .await
        .expect("read the upload's deployment")
        .expect("the upload's deployment is committed")
}

/// The statuses of `deployment_id`'s job rows.
async fn job_statuses(api: &Api, deployment_id: i32) -> Vec<temps_entities::types::JobStatus> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    temps_entities::deployment_jobs::Entity::find()
        .filter(temps_entities::deployment_jobs::Column::DeploymentId.eq(deployment_id))
        .all(api.state.db.as_ref())
        .await
        .expect("read the deployment's jobs")
        .into_iter()
        .map(|job| job.status)
        .collect()
}

/// The jobs `receiver` delivers within `wait`.
async fn published(
    receiver: &mut Box<dyn temps_core::JobReceiver>,
    wait: std::time::Duration,
) -> Vec<temps_core::Job> {
    let mut jobs = Vec::new();
    while let Ok(Ok(job)) = tokio::time::timeout(wait, receiver.recv()).await {
        jobs.push(job);
    }
    jobs
}

/// Astra on #2572: a pending deployment may be cancelled while its upload
/// is being planned, and planning still writes its job rows. The upload
/// must then neither announce it as created nor start it, and must close
/// the jobs it planned, or the stages view polls them forever.
#[tokio::test]
async fn an_upload_cancelled_while_planning_is_not_started_and_its_jobs_are_closed() {
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement, TransactionTrait};

    let Some(api) = Api::start().await else {
        return;
    };
    let mut events = api.state.queue_service.subscribe();
    let db = api.state.db.clone();
    let upload_request_id = "cancelled-while-planning";

    let lock = db
        .as_ref()
        .begin()
        .await
        .expect("begin the lock transaction");
    lock.execute_unprepared("LOCK TABLE deployment_jobs IN EXCLUSIVE MODE")
        .await
        .expect("lock the planned jobs table");
    let mut request = None;
    for _ in 0..50 {
        let router = api.router(Some(member(READING_MEMBER)));
        let handle = tokio::spawn(router.oneshot(source_upload(&api, upload_request_id)));
        let mut planning_blocked = false;
        for _ in 0..300 {
            if handle.is_finished() {
                break;
            }
            let waiting = db
                .query_one(Statement::from_string(
                    DatabaseBackend::Postgres,
                    "SELECT count(*) AS waiting FROM pg_locks l JOIN pg_class c ON c.oid = l.relation \
                     WHERE c.relname = 'deployment_jobs' AND NOT l.granted",
                ))
                .await
                .expect("read lock waits")
                .and_then(|row| row.try_get::<i64>("", "waiting").ok())
                .unwrap_or(0);
            if waiting > 0 {
                planning_blocked = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        if planning_blocked {
            request = Some(handle);
            break;
        }
        let response = handle
            .await
            .expect("the request task")
            .expect("route the request");
        assert_eq!(
            response.status(),
            StatusCode::TOO_MANY_REQUESTS,
            "the upload ended before planning reached the lock"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let request = request.expect("planning never reached the job insert");

    // Cancelled as the cancel endpoint does it, while planning waits.
    let deployment = uploaded_deployment(&api, upload_request_id).await;
    db.execute_unprepared(&format!(
        "UPDATE deployments SET state = 'cancelled', cancelled_reason = 'Cancelled by user' \
         WHERE id = {}",
        deployment.id
    ))
    .await
    .expect("cancel the pending deployment");
    lock.rollback().await.expect("release the lock");

    let response = request
        .await
        .expect("the request task")
        .expect("route the request");
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let body = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("read the body");
    let body = String::from_utf8_lossy(&body);
    assert!(body.contains("\"state\":\"cancelled\""), "{body}");

    let statuses = job_statuses(&api, deployment.id).await;
    assert!(!statuses.is_empty(), "planning wrote the deployment's jobs");
    assert!(
        statuses
            .iter()
            .all(|status| *status == temps_entities::types::JobStatus::Cancelled),
        "the planned jobs of a cancelled deployment are closed: {statuses:?}"
    );
    assert_eq!(
        uploaded_deployment(&api, upload_request_id).await.state,
        "cancelled"
    );
    let created: Vec<_> = published(&mut events, std::time::Duration::from_millis(500))
        .await
        .into_iter()
        .filter(|job| {
            matches!(job, temps_core::Job::DeploymentCreated(created) if created.deployment_id == deployment.id)
        })
        .collect();
    assert!(
        created.is_empty(),
        "a cancelled deployment is not announced as created"
    );
}

/// A gate that always fails, counting its checks.
struct FailingGate(std::sync::atomic::AtomicUsize);

#[async_trait]
impl temps_core::DeploymentGate for FailingGate {
    async fn check(
        &self,
        _project_id: i32,
        _environment_name: &str,
        _deployment_id: &str,
    ) -> Result<temps_core::GateDecision, Box<dyn std::error::Error + Send + Sync>> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err("gate service unreachable".into())
    }
}

/// Astra on #2572: an error starting a planned upload (here, the gate
/// failing every time) was discarded, so the deployment and its jobs stayed
/// pending forever and every retry of its `upload_request_id` was told it
/// started. It is retried, then settled as failed with the error.
#[tokio::test]
async fn an_upload_whose_admission_keeps_failing_is_settled_as_failed() {
    let gate = Arc::new(FailingGate(std::sync::atomic::AtomicUsize::new(0)));
    let state_gate = gate.clone();
    let Some(api) = Api::start_with(move |state| {
        state.deployment_gate = Some(state_gate);
    })
    .await
    else {
        return;
    };
    let mut events = api.state.queue_service.subscribe();
    let upload_request_id = "admission-keeps-failing";

    // Another test may briefly hold every upload permit: retry on its 429.
    let (mut status, mut body) = (StatusCode::TOO_MANY_REQUESTS, String::new());
    for _ in 0..50 {
        (status, body) = api
            .send(
                Some(member(READING_MEMBER)),
                source_upload(&api, upload_request_id),
            )
            .await;
        if status != StatusCode::TOO_MANY_REQUESTS {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");

    let mut deployment = uploaded_deployment(&api, upload_request_id).await;
    for _ in 0..300 {
        if deployment.state != "pending" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        deployment = uploaded_deployment(&api, upload_request_id).await;
    }
    assert_eq!(deployment.state, "failed");
    let reason = deployment.cancelled_reason.unwrap_or_default();
    assert!(reason.contains("gate service unreachable"), "{reason}");
    assert_eq!(
        gate.0.load(std::sync::atomic::Ordering::SeqCst),
        crate::services::uploaded_source::ADMISSION_ATTEMPTS as usize,
        "the gate is retried before the deployment is failed"
    );
    let statuses = job_statuses(&api, deployment.id).await;
    assert!(
        statuses
            .iter()
            .all(|status| *status != temps_entities::types::JobStatus::Pending),
        "no job of a failed deployment stays pending: {statuses:?}"
    );
    let failed = published(&mut events, std::time::Duration::from_millis(500))
        .await
        .into_iter()
        .any(|job| {
            matches!(job, temps_core::Job::DeploymentFailed(failed) if failed.deployment_id == deployment.id)
        });
    assert!(failed, "the failure is announced");
}
