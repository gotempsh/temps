// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `/drives`: the drives a user owns. A workload attaches one through its
//! own API (a sandbox names drives when it is created).

use std::sync::Arc;

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use temps_authz::{deny_deployment_token, permission_guard, RequireAuth};
use temps_core::problemdetails::{self, Problem};
use temps_core::{AuditContext, AuditLogger, AuditOperation, RequestMetadata};
use tracing::error;
use utoipa::{IntoParams, OpenApi, ToSchema};

use crate::error::DriveError;
use crate::service::{
    normalize_pagination, Drive, DriveService, DriveUse, DriveViewer, DrivesCapability,
};

pub struct DrivesAppState {
    pub drives: Arc<DriveService>,
    pub audit: Arc<dyn AuditLogger>,
}

#[derive(OpenApi)]
#[openapi(
    paths(list_drives, create_drive, get_drive, delete_drive, drives_capability),
    components(schemas(
        CreateDriveRequest,
        DriveResponse,
        DriveUseResponse,
        DriveListResponse,
        DeleteDriveResponse,
        DrivesCapabilityResponse,
    )),
    tags((name = "Drives", description = "Directories backed by S3 that several sandboxes mount at once"))
)]
pub struct DrivesApiDoc;

pub fn router(state: Arc<DrivesAppState>) -> Router {
    Router::new()
        .route("/drives", get(list_drives).post(create_drive))
        .route("/drives/capability", get(drives_capability))
        .route("/drives/{drive}", get(get_drive).delete(delete_drive))
        .with_state(state)
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateDriveRequest {
    /// 2-64 characters of `[a-z0-9_.-]`, starting with a letter or digit.
    /// Unique among your drives; sandboxes attach the drive by this name.
    #[schema(example = "team-datasets")]
    pub name: String,
    /// The S3 source whose bucket holds the files. Optional when there is
    /// one source, or one marked default.
    pub s3_source_id: Option<i32>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct DriveResponse {
    /// `drv_...`
    pub id: String,
    pub name: String,
    pub s3_source_id: i32,
    pub s3_source_name: String,
    pub bucket: String,
    /// Where the files are inside the bucket. They are plain objects: what a
    /// sandbox writes to `a/b.txt` is the object `<prefix>/a/b.txt`.
    pub prefix: String,
    /// `/mnt/drives/<name>`, unless the sandbox asks for another path.
    pub default_mount_path: String,
    /// How many workloads attach the drive now.
    pub attachments: u64,
    /// Who attaches it. Only on a single drive, not in lists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used_by: Option<Vec<DriveUseResponse>>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct DriveUseResponse {
    /// `sandbox`, ...
    pub workload_kind: String,
    /// The workload's own id (`sbx_...`), when it still exists.
    pub workload_id: Option<String>,
    /// The node it runs on; absent on the control plane.
    pub node_id: Option<i32>,
    pub mount_path: String,
    pub read_only: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct DriveListResponse {
    pub drives: Vec<DriveResponse>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
    pub total_pages: u64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct DeleteDriveResponse {
    pub id: String,
    pub name: String,
    /// The files are not deleted with the drive. They stay here until you
    /// remove them from the bucket.
    #[schema(example = "s3://bucket/temps/drives/drv_0123456789abcdef")]
    pub files_kept_at: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct DrivesCapabilityResponse {
    /// Drives can be created and mounted on the node asked about.
    pub configured: bool,
    /// What is missing, when something is.
    pub reason: Option<String>,
    /// Console path that fixes it, when the console can.
    pub setup_path: Option<String>,
    /// Command to run on the node, when that fixes it.
    pub setup_command: Option<String>,
    /// The node's mounter can mount drives.
    pub node_ready: bool,
    pub mounter_version: Option<String>,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct ListDrivesQuery {
    /// 1-based page (default 1).
    pub page: Option<u64>,
    /// Drives per page (default 20, max 100).
    pub page_size: Option<u64>,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct CapabilityQuery {
    /// A worker node to ask about. Absent: the control plane.
    pub node_id: Option<i32>,
}

impl DriveResponse {
    fn new(drive: Drive, used_by: Option<Vec<DriveUse>>) -> Self {
        Self {
            default_mount_path: crate::spec::default_mount_path(&drive.name),
            id: drive.public_id,
            name: drive.name,
            s3_source_id: drive.s3_source_id,
            s3_source_name: drive.s3_source_name,
            bucket: drive.bucket,
            prefix: drive.prefix,
            attachments: drive.attachments,
            used_by: used_by.map(|uses| {
                uses.into_iter()
                    .map(|used| DriveUseResponse {
                        workload_kind: used.workload_kind,
                        workload_id: used.workload_public_id,
                        node_id: used.node_id,
                        mount_path: used.mount_path,
                        read_only: used.read_only,
                    })
                    .collect()
            }),
            created_at: drive.created_at,
        }
    }
}

impl From<DrivesCapability> for DrivesCapabilityResponse {
    fn from(capability: DrivesCapability) -> Self {
        Self {
            configured: capability.configured,
            reason: capability.reason,
            setup_path: capability.setup_path,
            setup_command: capability.host.setup_command,
            node_ready: capability.host.available,
            mounter_version: capability.host.mounter_version,
        }
    }
}

fn viewer(auth: &temps_authz::AuthContext) -> DriveViewer {
    DriveViewer {
        user_id: auth.user_id(),
        sees_all: auth.is_admin(),
    }
}

#[derive(Debug, Clone, Serialize)]
struct DriveCreatedAudit {
    context: AuditContext,
    drive_id: String,
    name: String,
    s3_source_id: i32,
    prefix: String,
}

#[derive(Debug, Clone, Serialize)]
struct DriveDeletedAudit {
    context: AuditContext,
    drive_id: String,
    name: String,
    s3_source_id: i32,
    prefix: String,
}

macro_rules! impl_audit_operation {
    ($ty:ty, $op:literal) => {
        impl AuditOperation for $ty {
            fn operation_type(&self) -> String {
                $op.to_string()
            }

            fn user_id(&self) -> Option<i32> {
                Some(self.context.user_id)
            }

            fn ip_address(&self) -> Option<String> {
                self.context.ip_address.clone()
            }

            fn user_agent(&self) -> &str {
                &self.context.user_agent
            }

            fn serialize(&self) -> temps_core::AuditResult<String> {
                temps_core::serialize_audit_operation(self)
            }
        }
    };
}

impl_audit_operation!(DriveCreatedAudit, "DRIVE_CREATED");
impl_audit_operation!(DriveDeletedAudit, "DRIVE_DELETED");

fn audit_context(auth: &temps_authz::AuthContext, metadata: &RequestMetadata) -> AuditContext {
    AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    }
}

/// List your drives
#[utoipa::path(
    tag = "Drives",
    get,
    path = "/drives",
    params(ListDrivesQuery),
    responses(
        (status = 200, description = "Your drives, newest first; an administrator sees everyone's", body = DriveListResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_drives(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DrivesAppState>>,
    Query(query): Query<ListDrivesQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DrivesRead);
    deny_deployment_token!(auth);
    let (page, page_size) = normalize_pagination(query.page, query.page_size);
    let (drives, total) = state
        .drives
        .list(viewer(&auth), Some(page), Some(page_size))
        .await?;
    Ok(Json(DriveListResponse {
        drives: drives
            .into_iter()
            .map(|drive| DriveResponse::new(drive, None))
            .collect(),
        total,
        page,
        page_size,
        total_pages: total.div_ceil(page_size),
    }))
}

/// Create a drive
///
/// The drive is a new, empty prefix in the source's bucket. Nothing is
/// mounted until a sandbox attaches it.
#[utoipa::path(
    tag = "Drives",
    post,
    path = "/drives",
    request_body = CreateDriveRequest,
    responses(
        (status = 201, description = "Drive created", body = DriveResponse),
        (status = 400, description = "Invalid name, or no S3 source can hold a drive"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "S3 source not found"),
        (status = 409, description = "You already have a drive with that name"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn create_drive(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DrivesAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<CreateDriveRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DrivesWrite);
    deny_deployment_token!(auth);
    let drive = state
        .drives
        .create(auth.user_id(), request.name.trim(), request.s3_source_id)
        .await?;
    let audit = DriveCreatedAudit {
        context: audit_context(&auth, &metadata),
        drive_id: drive.public_id.clone(),
        name: drive.name.clone(),
        s3_source_id: drive.s3_source_id,
        prefix: drive.prefix.clone(),
    };
    if let Err(e) = state.audit.create_audit_log(&audit).await {
        error!(drive = %drive.public_id, "Failed to create audit log for drive creation: {}", e);
    }
    Ok((StatusCode::CREATED, Json(DriveResponse::new(drive, None))))
}

/// Get a drive and who attaches it
#[utoipa::path(
    tag = "Drives",
    get,
    path = "/drives/{drive}",
    params(("drive" = String, Path, description = "The drive's id (`drv_...`) or, for your own drives, its name")),
    responses(
        (status = 200, description = "The drive", body = DriveResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "No such drive among those you can see"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_drive(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DrivesAppState>>,
    Path(drive): Path<String>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DrivesRead);
    deny_deployment_token!(auth);
    let (drive, uses) = state.drives.get(viewer(&auth), &drive).await?;
    Ok(Json(DriveResponse::new(drive, Some(uses))))
}

/// Delete a drive
///
/// Refused while a workload attaches it. The files stay in the bucket; the
/// response says where.
#[utoipa::path(
    tag = "Drives",
    delete,
    path = "/drives/{drive}",
    params(("drive" = String, Path, description = "The drive's id (`drv_...`) or, for your own drives, its name")),
    responses(
        (status = 200, description = "Drive deleted; its files stay in the bucket", body = DeleteDriveResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "No such drive among those you can see"),
        (status = 409, description = "A workload still attaches the drive"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_drive(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DrivesAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(drive): Path<String>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DrivesWrite);
    deny_deployment_token!(auth);
    let drive = state.drives.delete(viewer(&auth), &drive).await?;
    let audit = DriveDeletedAudit {
        context: audit_context(&auth, &metadata),
        drive_id: drive.public_id.clone(),
        name: drive.name.clone(),
        s3_source_id: drive.s3_source_id,
        prefix: drive.prefix.clone(),
    };
    if let Err(e) = state.audit.create_audit_log(&audit).await {
        error!(drive = %drive.public_id, "Failed to create audit log for drive deletion: {}", e);
    }
    Ok(Json(DeleteDriveResponse {
        files_kept_at: format!("s3://{}/{}", drive.bucket, drive.prefix),
        id: drive.public_id,
        name: drive.name,
    }))
}

/// Whether drives can be used here, and what is missing
#[utoipa::path(
    tag = "Drives",
    get,
    path = "/drives/capability",
    params(CapabilityQuery),
    responses(
        (status = 200, description = "Whether drives are set up", body = DrivesCapabilityResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn drives_capability(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<DrivesAppState>>,
    Query(query): Query<CapabilityQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DrivesRead);
    deny_deployment_token!(auth);
    let capability = state.drives.capability(query.node_id).await?;
    Ok(Json(DrivesCapabilityResponse::from(capability)))
}

impl From<DriveError> for Problem {
    fn from(error: DriveError) -> Self {
        let problem = |status: StatusCode, title: &str| {
            problemdetails::new(status)
                .with_title(title)
                .with_detail(error.to_string())
        };
        match &error {
            DriveError::NotFound { .. } => problem(StatusCode::NOT_FOUND, "Drive Not Found"),
            DriveError::SourceNotFound { .. } => {
                problem(StatusCode::NOT_FOUND, "S3 Source Not Found")
            }
            DriveError::InvalidName { .. } => {
                problem(StatusCode::BAD_REQUEST, "Invalid Drive Name")
            }
            DriveError::InvalidMountPath { .. } => {
                problem(StatusCode::BAD_REQUEST, "Invalid Mount Path")
            }
            DriveError::OverlappingMountPaths { .. } => {
                problem(StatusCode::BAD_REQUEST, "Overlapping Mount Paths")
            }
            DriveError::DuplicateDrive { .. } => {
                problem(StatusCode::BAD_REQUEST, "Drive Attached Twice")
            }
            DriveError::TooManyAttachments { .. } => {
                problem(StatusCode::BAD_REQUEST, "Too Many Drives")
            }
            DriveError::NoSource => problem(StatusCode::BAD_REQUEST, "No S3 Source Configured"),
            DriveError::NoUsableSource => {
                problem(StatusCode::BAD_REQUEST, "No S3 Source Can Hold A Drive")
            }
            DriveError::AmbiguousSource => problem(StatusCode::BAD_REQUEST, "S3 Source Not Chosen"),
            DriveError::UnsupportedSource { .. } => {
                problem(StatusCode::BAD_REQUEST, "S3 Source Cannot Hold A Drive")
            }
            DriveError::UnsupportedWorkload { .. } => {
                problem(StatusCode::BAD_REQUEST, "Workload Cannot Attach Drives")
            }
            DriveError::NameTaken { .. } => problem(StatusCode::CONFLICT, "Drive Name Taken"),
            DriveError::InUse { .. } => problem(StatusCode::CONFLICT, "Drive In Use"),
            DriveError::WorkerCredentialRefused { .. } => problem(
                StatusCode::CONFLICT,
                "S3 Source Keeps Its Credential Off Worker Nodes",
            ),
            DriveError::NoWorkerSource { .. } => problem(
                StatusCode::CONFLICT,
                "No S3 Source For Drives On Worker Nodes",
            ),
            DriveError::HostUnavailable { .. } => {
                problem(StatusCode::CONFLICT, "Drives Not Available On This Node")
            }
            DriveError::NoNodeRuntime => {
                problem(StatusCode::CONFLICT, "Drives Not Available On This Server")
            }
            DriveError::MountFailed { .. } => {
                problem(StatusCode::BAD_GATEWAY, "Drive Could Not Be Mounted")
            }
            DriveError::UnmountFailed { .. } => problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Drive Could Not Be Unmounted",
            ),
            DriveError::Reattach { .. } => problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Drive Could Not Be Put Back In A Running Workload",
            ),
            DriveError::NodeSync { .. } => {
                problem(StatusCode::BAD_GATEWAY, "Node Did Not Take Its Drives")
            }
            DriveError::Credential { .. } => problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "S3 Source Credential Unreadable",
            ),
            DriveError::Io { .. } => problem(StatusCode::INTERNAL_SERVER_ERROR, "Drive I/O Error"),
            DriveError::Database { .. } => {
                problem(StatusCode::INTERNAL_SERVER_ERROR, "Database Error")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use axum::body::Body;
    use axum::http::Request;
    use sea_orm::{DatabaseBackend, DatabaseConnection, MockDatabase};
    use temps_authz::context::AuthContext;
    use temps_authz::permissions::Role;
    use temps_core::EncryptionService;
    use temps_entities::s3_sources::S3SourceCredentials;
    use temps_entities::users;
    use tower::ServiceExt;

    use super::*;

    /// Records the operation types it was asked to log.
    #[derive(Default)]
    struct RecordingAudit(Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl AuditLogger for RecordingAudit {
        async fn create_audit_log(
            &self,
            operation: &dyn AuditOperation,
        ) -> temps_core::AuditResult<()> {
            self.0.lock().unwrap().push(operation.operation_type());
            Ok(())
        }
    }

    fn user(id: i32) -> users::Model {
        let now = chrono::Utc::now();
        users::Model {
            id,
            name: format!("User {id}"),
            email: format!("user{id}@example.com"),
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

    fn metadata() -> RequestMetadata {
        RequestMetadata {
            ip_address: "127.0.0.1".to_string(),
            user_agent: "test".to_string(),
            headers: axum::http::HeaderMap::new(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "http://localhost".to_string(),
            scheme: "http".to_string(),
            host: "localhost".to_string(),
            is_secure: false,
        }
    }

    fn state(db: Arc<DatabaseConnection>) -> (Arc<DrivesAppState>, Arc<RecordingAudit>) {
        let audit = Arc::new(RecordingAudit::default());
        let encryption = Arc::new(EncryptionService::new_from_password("drive-handler-tests"));
        let state = Arc::new(DrivesAppState {
            drives: Arc::new(DriveService::new(db, encryption)),
            audit: audit.clone(),
        });
        (state, audit)
    }

    /// A state whose database answers nothing: for requests the guards stop.
    fn guarded() -> Arc<DrivesAppState> {
        state(Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres).into_connection(),
        ))
        .0
    }

    fn create_request(name: &str) -> Json<CreateDriveRequest> {
        Json(CreateDriveRequest {
            name: name.to_string(),
            s3_source_id: None,
        })
    }

    #[tokio::test]
    async fn a_request_without_credentials_is_unauthorized_on_every_route() {
        for (method, path) in [
            ("GET", "/drives"),
            ("POST", "/drives"),
            ("GET", "/drives/capability"),
            ("GET", "/drives/shared"),
            ("DELETE", "/drives/shared"),
        ] {
            let request = Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"name":"shared"}"#))
                .unwrap();
            let response = router(guarded()).oneshot(request).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {path}"
            );
        }
    }

    #[tokio::test]
    async fn a_read_only_role_cannot_create_or_delete_a_drive() {
        let reader = || AuthContext::new_session(user(1), Role::Reader);
        let created = create_drive(
            RequireAuth(reader()),
            State(guarded()),
            Extension(metadata()),
            create_request("shared"),
        )
        .await
        .err()
        .map(|problem| problem.status_code);
        assert_eq!(created, Some(StatusCode::FORBIDDEN));

        let deleted = delete_drive(
            RequireAuth(reader()),
            State(guarded()),
            Extension(metadata()),
            Path("shared".to_string()),
        )
        .await
        .err()
        .map(|problem| problem.status_code);
        assert_eq!(deleted, Some(StatusCode::FORBIDDEN));
    }

    #[tokio::test]
    async fn a_drive_is_created_read_and_deleted_with_an_audit_entry_for_each_write() {
        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) => {
                assert!(
                    temps_test_utils::is_container_runtime_unavailable(&error.to_string()),
                    "the test database could not be set up: {error}"
                );
                println!("Database not available, skipping test: {error}");
                return;
            }
        };
        database
            .execute_sql(
                "INSERT INTO users (id, name, email, email_verified, created_at, updated_at) \
                 VALUES (1, 'User 1', 'user1@example.com', true, now(), now())",
            )
            .await
            .unwrap();
        let encryption = EncryptionService::new_from_password("drive-handler-tests");
        temps_entities::s3_sources::insert_encrypted(
            database.connection(),
            &encryption,
            S3SourceCredentials {
                name: "store".to_string(),
                bucket_name: "bucket".to_string(),
                bucket_path: "base".to_string(),
                access_key_id: "access-key".to_string(),
                secret_key: "s3cr3t-value".to_string(),
                session_token: None,
                credentials_expire_at: None,
                region: "us-east-1".to_string(),
                endpoint: None,
                force_path_style: None,
            },
            true,
            false,
            None,
        )
        .await
        .unwrap();
        let (state, audit) = state(database.connection_arc());
        let admin = || AuthContext::new_session(user(1), Role::Admin);
        let body = |response: axum::response::Response| async move {
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        };

        let response = create_drive(
            RequireAuth(admin()),
            State(state.clone()),
            Extension(metadata()),
            create_request("  shared "),
        )
        .await
        .map_err(|problem| problem.status_code)
        .unwrap()
        .into_response();
        assert_eq!(response.status(), StatusCode::CREATED);
        let created = body(response).await;
        let id = created["id"].as_str().unwrap().to_string();
        assert!(id.starts_with("drv_"), "{created}");
        assert_eq!(created["name"], "shared");
        assert_eq!(created["default_mount_path"], "/mnt/drives/shared");
        assert_eq!(created["prefix"], format!("base/drives/{id}"));
        // Nothing of the source's credential is in the response.
        let text = created.to_string();
        assert!(
            !text.contains("s3cr3t") && !text.contains("access-key"),
            "{text}"
        );

        let listed = list_drives(
            RequireAuth(admin()),
            State(state.clone()),
            Query(ListDrivesQuery {
                page: None,
                page_size: Some(500),
            }),
        )
        .await
        .map_err(|problem| problem.status_code)
        .unwrap()
        .into_response();
        let listed = body(listed).await;
        assert_eq!(
            (&listed["total"], &listed["page_size"]),
            (&1.into(), &100.into())
        );
        assert_eq!(listed["drives"][0]["id"], id);

        // A drive that is not there is a 404 naming what was asked for.
        let missing = get_drive(
            RequireAuth(admin()),
            State(state.clone()),
            Path("nope".to_string()),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(missing.status_code, StatusCode::NOT_FOUND);
        let problem = serde_json::to_value(&missing.body).unwrap();
        assert_eq!(problem["title"], "Drive Not Found");
        assert!(
            problem["detail"].as_str().unwrap().contains("'nope'"),
            "{problem}"
        );

        let deleted = delete_drive(
            RequireAuth(admin()),
            State(state.clone()),
            Extension(metadata()),
            Path(id.clone()),
        )
        .await
        .map_err(|problem| problem.status_code)
        .unwrap()
        .into_response();
        assert_eq!(deleted.status(), StatusCode::OK);
        let deleted = body(deleted).await;
        assert_eq!(
            deleted["files_kept_at"],
            format!("s3://bucket/base/drives/{id}")
        );

        assert_eq!(
            *audit.0.lock().unwrap(),
            vec!["DRIVE_CREATED".to_string(), "DRIVE_DELETED".to_string()]
        );
    }

    #[test]
    fn every_failure_has_the_status_a_client_can_act_on() {
        let status = |error: DriveError| Problem::from(error).status_code;
        assert_eq!(
            status(DriveError::NotFound {
                drive: "x".to_string()
            }),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            status(DriveError::InvalidName {
                name: "X".to_string()
            }),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            status(DriveError::NameTaken {
                user_id: 1,
                name: "x".to_string()
            }),
            StatusCode::CONFLICT
        );
        assert_eq!(
            status(DriveError::InUse {
                drive_id: 1,
                name: "x".to_string(),
                attachments: 2
            }),
            StatusCode::CONFLICT
        );
        let refused = Problem::from(DriveError::WorkerCredentialRefused {
            drive: "x".to_string(),
            source_name: "store".to_string(),
            node: "node 3".to_string(),
        });
        assert_eq!(refused.status_code, StatusCode::CONFLICT);
        let body = serde_json::to_value(&refused.body).unwrap();
        assert!(
            body["detail"].as_str().unwrap().contains("allow_full"),
            "{body}"
        );
    }
}
