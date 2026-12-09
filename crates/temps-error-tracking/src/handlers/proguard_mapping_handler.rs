// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The ProGuard and R8 mappings a project stored: listed, and deleted one
//! at a time. Uploads go through the sentry-cli compatible endpoints.

use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{delete, get},
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};
use temps_authz::{permission_guard, project_access_guard, project_scope_guard, RequireAuth};
use temps_core::{
    problemdetails::{self, Problem},
    RequestMetadata,
};
use tracing::error;
use utoipa::{IntoParams, OpenApi, ToSchema};

use crate::handlers::audit::{AuditContext, ProguardMappingDeletedAudit};
use crate::services::source_map_service::proguard::{
    ProguardMappingError, StoredMapping, MAX_MAPPINGS_PER_PROJECT,
};
use crate::services::source_map_service::{SourceMapService, MAX_SOURCE_MAP_BYTES};

#[derive(OpenApi)]
#[openapi(
    paths(list_proguard_mappings, delete_proguard_mapping),
    components(schemas(ProguardMappingResponse, ProguardMappingPageResponse)),
    tags((name = "source-maps", description = "Source map management for error symbolication"))
)]
pub struct ProguardMappingApiDoc;

pub struct ProguardMappingState {
    pub source_map_service: Arc<SourceMapService>,
    pub audit_service: Arc<dyn temps_core::AuditLogger>,
    pub project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
}

pub fn routes() -> Router<Arc<ProguardMappingState>> {
    Router::new()
        .route(
            "/projects/{project_id}/proguard-mappings",
            get(list_proguard_mappings),
        )
        .route(
            "/projects/{project_id}/proguard-mappings/{mapping_id}",
            delete(delete_proguard_mapping),
        )
}

/// A stored mapping, without its text.
#[derive(Debug, Serialize, ToSchema)]
pub struct ProguardMappingResponse {
    pub id: i64,
    /// The build's ProGuard UUID, as events name it.
    pub uuid: String,
    /// The file name the uploader sent; may be empty.
    pub name: String,
    pub size_bytes: i64,
    /// SHA-1 of the uploaded file.
    pub checksum: String,
    #[schema(value_type = String, format = DateTime)]
    pub created_at: chrono::DateTime<chrono::Utc>,
}

impl From<StoredMapping> for ProguardMappingResponse {
    fn from(mapping: StoredMapping) -> Self {
        Self {
            id: mapping.id,
            uuid: mapping.uuid.to_string(),
            name: mapping.name,
            size_bytes: mapping.size_bytes,
            checksum: mapping.checksum,
            created_at: mapping.created_at,
        }
    }
}

/// A page of the project's mappings, newest first, with the limits that
/// apply to them.
#[derive(Debug, Serialize, ToSchema)]
pub struct ProguardMappingPageResponse {
    pub data: Vec<ProguardMappingResponse>,
    pub page: u64,
    pub page_size: u64,
    pub total_count: u64,
    /// Mappings kept per project; uploading another drops the oldest.
    pub max_mappings: i64,
    /// Largest mapping accepted, in bytes.
    pub max_mapping_bytes: u64,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ProguardMappingQuery {
    /// Only the mapping with this ProGuard UUID.
    pub uuid: Option<String>,
    /// Page number, from 1.
    #[serde(default = "default_page")]
    pub page: u64,
    /// Mappings per page, 1 to 100.
    #[serde(default = "default_page_size")]
    pub page_size: u64,
}

fn default_page() -> u64 {
    1
}

fn default_page_size() -> u64 {
    20
}

impl From<ProguardMappingError> for Problem {
    fn from(error: ProguardMappingError) -> Self {
        let detail = error.to_string();
        match error {
            ProguardMappingError::NotFound {
                project_id,
                mapping_id,
            } => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("ProGuard Mapping Not Found")
                .with_detail(detail)
                .with_value("project_id", project_id)
                .with_value("mapping_id", mapping_id),
            ProguardMappingError::Database {
                project_id,
                operation,
                ..
            } => {
                error!(project_id, operation, error = %detail, "ProGuard mapping database error");
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Database Error")
                    .with_detail(format!(
                        "{operation} the ProGuard mappings of project {project_id} failed"
                    ))
            }
        }
    }
}

/// List the project's ProGuard and R8 mappings, newest first
#[utoipa::path(
    get,
    path = "/projects/{project_id}/proguard-mappings",
    tag = "source-maps",
    params(("project_id" = i32, Path, description = "Project ID"), ProguardMappingQuery),
    responses(
        (status = 200, description = "A page of mappings, without their text", body = ProguardMappingPageResponse),
        (status = 400, description = "The uuid filter is not a UUID"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_proguard_mappings(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ProguardMappingState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<ProguardMappingQuery>,
) -> Result<Json<ProguardMappingPageResponse>, Problem> {
    permission_guard!(auth, ErrorTrackingRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let uuid = match query.uuid.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(value) => Some(uuid::Uuid::parse_str(value).map_err(|_| {
            problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid UUID")
                .with_detail(format!("'{value}' is not a ProGuard UUID"))
        })?),
    };
    let page = state
        .source_map_service
        .list_proguard_mappings(project_id, uuid, query.page, query.page_size)
        .await?;
    Ok(Json(ProguardMappingPageResponse {
        data: page.mappings.into_iter().map(Into::into).collect(),
        page: page.page,
        page_size: page.page_size,
        total_count: page.total,
        max_mappings: MAX_MAPPINGS_PER_PROJECT,
        max_mapping_bytes: MAX_SOURCE_MAP_BYTES as u64,
    }))
}

/// Delete one of the project's ProGuard and R8 mappings
///
/// Crashes of that build are stored obfuscated, and say the mapping is
/// missing, until it is uploaded again. Stored crashes are unchanged.
#[utoipa::path(
    delete,
    path = "/projects/{project_id}/proguard-mappings/{mapping_id}",
    tag = "source-maps",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("mapping_id" = i64, Path, description = "Mapping ID"),
    ),
    responses(
        (status = 204, description = "Mapping deleted"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "No such mapping in this project"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_proguard_mapping(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ProguardMappingState>>,
    Path((project_id, mapping_id)): Path<(i32, i64)>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ErrorTrackingWrite);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let deleted = state
        .source_map_service
        .delete_proguard_mapping(project_id, mapping_id)
        .await?;
    let audit = ProguardMappingDeletedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        project_id,
        mapping_id,
        uuid: deleted.uuid.to_string(),
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            project_id,
            mapping_id, "Failed to create ProGuard mapping deletion audit log: {}", e
        );
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::group_workflow_handler::tests::test_user;
    use crate::services::source_map_service::proguard::mapping::tests::MAPPING;
    use std::sync::Mutex;
    use temps_authz::Role;
    use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

    #[derive(Default)]
    struct RecordingAuditLogger {
        entries: Mutex<Vec<(String, serde_json::Value)>>,
    }

    #[async_trait::async_trait]
    impl temps_core::AuditLogger for RecordingAuditLogger {
        async fn create_audit_log(
            &self,
            operation: &dyn temps_core::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            let payload: serde_json::Value = serde_json::from_str(&operation.serialize()?)
                .expect("audit operation serializes to valid JSON");
            self.entries
                .lock()
                .map_err(|_| {
                    temps_core::AuditError::write(
                        operation.operation_type(),
                        "recording audit logger lock poisoned",
                    )
                })?
                .push((operation.operation_type(), payload));
            Ok(())
        }
    }

    fn metadata() -> RequestMetadata {
        RequestMetadata {
            ip_address: "127.0.0.1".into(),
            user_agent: "test".into(),
            headers: axum::http::HeaderMap::new(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "http://localhost".into(),
            scheme: "http".into(),
            host: "localhost".into(),
            is_secure: false,
        }
    }

    #[tokio::test]
    async fn without_a_token_both_are_401() {
        let state = Arc::new(ProguardMappingState {
            source_map_service: Arc::new(SourceMapService::new(Arc::new(
                sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
            ))),
            audit_service: Arc::new(RecordingAuditLogger::default()),
            project_access_checker: None,
        });
        let server = axum_test::TestServer::new(routes().with_state(state));
        assert_eq!(
            server
                .get("/projects/1/proguard-mappings")
                .await
                .status_code(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            server
                .delete("/projects/1/proguard-mappings/2")
                .await
                .status_code(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn a_reader_lists_a_writer_deletes_and_the_delete_is_audited() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping ProGuard mapping handler test: {error}");
                return;
            }
            Err(error) => panic!("ProGuard mapping handler test setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let project = crate::services::group_workflow::tests::create_project(db.as_ref()).await;
        let maps = Arc::new(SourceMapService::new(db.clone()));
        let uuid = uuid::Uuid::new_v4();
        maps.store_proguard_mapping(
            project,
            Some(uuid),
            "mapping.txt",
            MAPPING.as_bytes().to_vec(),
        )
        .await
        .expect("stored")
        .expect("a mapping");
        let recorder = Arc::new(RecordingAuditLogger::default());
        let state = Arc::new(ProguardMappingState {
            source_map_service: maps,
            audit_service: recorder.clone(),
            project_access_checker: None,
        });
        let list = |role: Role, uuid: Option<String>| {
            list_proguard_mappings(
                RequireAuth(test_user(3, role)),
                State(state.clone()),
                Path(project),
                Query(ProguardMappingQuery {
                    uuid,
                    page: 1,
                    page_size: 20,
                }),
            )
        };

        let Json(page) = list(Role::Reader, None).await.expect("a reader lists");
        assert_eq!(page.total_count, 1);
        assert_eq!(page.data[0].uuid, uuid.to_string());
        assert_eq!(page.max_mappings, MAX_MAPPINGS_PER_PROJECT);
        let json = serde_json::to_value(&page).expect("json");
        assert!(json["data"][0]["created_at"]
            .as_str()
            .is_some_and(|at| at.ends_with('Z')));
        assert!(json["data"][0].get("data").is_none(), "never the text");
        let Json(filtered) = list(Role::Reader, Some(uuid::Uuid::new_v4().to_string()))
            .await
            .expect("another uuid");
        assert_eq!(filtered.total_count, 0);
        let bad = list(Role::Reader, Some("not-a-uuid".into()))
            .await
            .expect_err("a bad uuid");
        assert_eq!(bad.status_code, StatusCode::BAD_REQUEST);

        let mapping_id = page.data[0].id;
        let delete = |role: Role, mapping_id: i64| {
            delete_proguard_mapping(
                RequireAuth(test_user(3, role)),
                State(state.clone()),
                Path((project, mapping_id)),
                Extension(metadata()),
            )
        };
        let refused = delete(Role::Reader, mapping_id)
            .await
            .err()
            .expect("a reader cannot delete");
        assert_eq!(refused.status_code, StatusCode::FORBIDDEN);
        assert!(refused.body.contains_key("title"), "{:?}", refused.body);
        assert!(recorder.entries.lock().expect("lock").is_empty());

        let response = delete(Role::Admin, mapping_id)
            .await
            .expect("deleted")
            .into_response();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let entries = recorder.entries.lock().expect("lock").clone();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "PROGUARD_MAPPING_DELETED");
        assert_eq!(entries[0].1["mapping_id"], mapping_id);
        assert_eq!(entries[0].1["uuid"], uuid.to_string());

        let gone = delete(Role::Admin, mapping_id)
            .await
            .err()
            .expect("already deleted");
        assert_eq!(gone.status_code, StatusCode::NOT_FOUND);
        assert_eq!(gone.body["mapping_id"], mapping_id);
        assert_eq!(
            recorder.entries.lock().expect("lock").len(),
            1,
            "a miss is not audited"
        );
    }

    /// Every route of this module: 401 without a credential, 403 (Problem
    /// Details) without error-tracking permission, for a reader on a write,
    /// and for a key scoped to another project.
    #[tokio::test]
    async fn every_route_refuses_the_wrong_credential_with_problem_details() {
        use crate::handlers::guard_matrix::{
            expect_each, no_error_tracking_key, other_project_key, reader, Call,
        };
        use axum::http::StatusCode;
        let state = Arc::new(ProguardMappingState {
            source_map_service: Arc::new(SourceMapService::new(Arc::new(
                sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
            ))),
            audit_service: Arc::new(RecordingAuditLogger::default()),
            project_access_checker: None,
        });
        let router = routes().with_state(state);
        let read = || vec![Call::new("GET", "/projects/1/proguard-mappings", r#"{}"#)];
        let write = || {
            vec![Call::new(
                "DELETE",
                "/projects/1/proguard-mappings/2",
                r#"{}"#,
            )]
        };
        let all = || [read(), write()].concat();
        expect_each(&router, &all(), None, StatusCode::UNAUTHORIZED).await;
        expect_each(
            &router,
            &all(),
            Some(&no_error_tracking_key()),
            StatusCode::FORBIDDEN,
        )
        .await;
        // A reader may read, not change.
        expect_each(&router, &write(), Some(&reader()), StatusCode::FORBIDDEN).await;
        expect_each(
            &router,
            &all(),
            Some(&other_project_key(2)),
            StatusCode::FORBIDDEN,
        )
        .await;
    }
}
