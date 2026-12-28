// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET /docker/uploaded-image-names`: which names of uploaded images Temps
//! removed or kept on each server, for administrators.

use std::sync::Arc;

use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use temps_auth::{permission_guard, RequireAuth};
use temps_core::error_builder::{internal_server_error, ErrorBuilder};
use temps_core::problemdetails::Problem;
use temps_entities::image_name_cleanups::{KeptName, KeptReason, RemovedName};
use utoipa::{IntoParams, OpenApi, ToSchema};

use crate::services::uploaded_image_names::{
    ServerImageNames, UploadedImageNamesError, UploadedImageNamesService,
};

#[derive(OpenApi)]
#[openapi(
    paths(list_uploaded_image_names),
    components(schemas(
        UploadedImageNamesResponse,
        ServerImageNamesResponse,
        RemovedImageName,
        KeptImageName,
        KeptImageNameReason
    ))
)]
pub struct UploadedImageNamesApiDoc;

pub fn configure_routes() -> Router<Arc<UploadedImageNamesService>> {
    Router::new().route(
        "/docker/uploaded-image-names",
        get(list_uploaded_image_names),
    )
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct UploadedImageNamesQuery {
    /// Only this server. 0 is the control plane.
    pub node_id: Option<i32>,
}

/// What was done about names of uploaded images that Temps did not give.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct UploadedImageNamesResponse {
    /// One entry per server that was looked at. Empty shortly after an
    /// upgrade.
    pub servers: Vec<ServerImageNamesResponse>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ServerImageNamesResponse {
    /// 0 is the control plane.
    pub node_id: i32,
    /// Name of the worker, absent for the control plane.
    pub node_name: Option<String>,
    /// When the server was done (ISO 8601). Absent while it is tried again.
    #[schema(value_type = Option<String>, format = DateTime)]
    pub completed_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Why the last attempt did not finish.
    pub last_error: Option<String>,
    /// How many names were removed. `removed` lists at most the first
    /// hundreds; the server log has all.
    pub removed_count: i32,
    pub removed: Vec<RemovedImageName>,
    /// How many names were kept, listed in `kept` likewise.
    pub kept_count: i32,
    pub kept: Vec<KeptImageName>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RemovedImageName {
    #[schema(example = "app:1.2")]
    pub name: String,
    pub image_id: String,
}

/// A name that stayed because something may use it.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct KeptImageName {
    #[schema(example = "app:1.2")]
    pub name: String,
    pub image_id: String,
    pub reason: KeptImageNameReason,
    /// The container that was created from the name.
    pub container: Option<String>,
}

/// `deployment`: a deployment still refers to the image by this name.
/// `plugin`: a plugin handed the same image to Temps. `build`: Temps built an
/// image under this name. `service`: a managed service is configured with it.
/// `temps`: Temps' own images or settings use it. `container`: a container was
/// created from it.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum KeptImageNameReason {
    Deployment,
    Plugin,
    Build,
    Service,
    Temps,
    Container,
}

impl From<KeptReason> for KeptImageNameReason {
    fn from(reason: KeptReason) -> Self {
        match reason {
            KeptReason::Deployment => Self::Deployment,
            KeptReason::Plugin => Self::Plugin,
            KeptReason::Build => Self::Build,
            KeptReason::Service => Self::Service,
            KeptReason::Temps => Self::Temps,
            KeptReason::Container => Self::Container,
        }
    }
}

impl From<RemovedName> for RemovedImageName {
    fn from(RemovedName { name, image_id }: RemovedName) -> Self {
        Self { name, image_id }
    }
}

impl From<KeptName> for KeptImageName {
    fn from(kept: KeptName) -> Self {
        Self {
            name: kept.name,
            image_id: kept.image_id,
            reason: kept.reason.into(),
            container: kept.container,
        }
    }
}

impl From<ServerImageNames> for ServerImageNamesResponse {
    fn from(ServerImageNames { node_name, cleanup }: ServerImageNames) -> Self {
        Self {
            node_id: cleanup.node_id,
            node_name,
            completed_at: cleanup.completed_at,
            last_error: cleanup.last_error,
            removed_count: cleanup.removed_count,
            removed: cleanup.removed.0.into_iter().map(Into::into).collect(),
            kept_count: cleanup.kept_count,
            kept: cleanup.kept.0.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<UploadedImageNamesError> for Problem {
    fn from(error: UploadedImageNamesError) -> Self {
        match &error {
            UploadedImageNamesError::Database { .. }
            | UploadedImageNamesError::ServiceConfig { .. }
            | UploadedImageNamesError::Settings { .. }
            | UploadedImageNamesError::Host { .. }
            | UploadedImageNamesError::NotRemoved { .. } => {
                tracing::error!(%error, "Could not read what was done about names of uploaded images");
                internal_server_error()
                    .title("Image Names Unavailable")
                    .detail("The names of uploaded images could not be read. The server log has the details.")
                    .build()
            }
        }
    }
}

/// Names of uploaded images that Temps removed or kept, per server.
///
/// An uploaded image has one name, the one Temps gives it. Images uploaded to
/// an older version can have further names; each server is looked at once and
/// they are removed, unless something may use them. The names are those of
/// every project, so only an instance administrator can read them.
#[utoipa::path(
    tag = "Nodes",
    get,
    path = "/docker/uploaded-image-names",
    params(UploadedImageNamesQuery),
    responses(
        (status = 200, description = "What was done on each server", body = UploadedImageNamesResponse),
        (status = 400, description = "The server ID is not a number"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Not an instance administrator"),
        (status = 500, description = "The result could not be read")
    ),
    security(("bearer_auth" = []))
)]
async fn list_uploaded_image_names(
    RequireAuth(auth): RequireAuth,
    State(service): State<Arc<UploadedImageNamesService>>,
    Query(query): Query<UploadedImageNamesQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);
    if !auth.is_instance_admin() {
        return Err(ErrorBuilder::new(StatusCode::FORBIDDEN)
            .type_("https://temps.sh/probs/instance-admin-required")
            .title("Instance Administrator Required")
            .detail("Only an instance administrator can read the names of uploaded images")
            .build());
    }
    let servers = service.results(query.node_id).await?;
    Ok(Json(UploadedImageNamesResponse {
        servers: servers.into_iter().map(Into::into).collect(),
    }))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use axum::body::Body;
    use axum::http::Request;
    use sea_orm::{DatabaseBackend, DbErr, MockDatabase, Value};
    use temps_auth::{AuthContext, Permission, Role};
    use temps_entities::image_name_cleanups::{self, KeptNames, RemovedNames};
    use tower::ServiceExt;

    use super::*;
    use crate::services::uploaded_image_names::{
        ImageNameHostError, ImageNameServer, WorkerImageNameHosts,
    };

    struct NoWorkers;

    #[async_trait::async_trait]
    impl WorkerImageNameHosts for NoWorkers {
        async fn worker_image_name_hosts(
            &self,
        ) -> Result<Vec<ImageNameServer>, ImageNameHostError> {
            Ok(Vec::new())
        }
    }

    fn user() -> temps_entities::users::Model {
        temps_entities::users::Model {
            id: 1,
            name: "Reader".to_string(),
            email: "reader@example.com".to_string(),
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

    async fn get_names(db: MockDatabase, auth: Option<AuthContext>) -> (StatusCode, String) {
        get_names_of("", db, auth).await
    }

    async fn get_names_of(
        query: &str,
        db: MockDatabase,
        auth: Option<AuthContext>,
    ) -> (StatusCode, String) {
        let db = Arc::new(db.into_connection());
        let data = tempfile::tempdir().expect("a directory");
        let config = crate::services::uploaded_image_names::test_server_config(data.path());
        let service = UploadedImageNamesService::new(
            db.clone(),
            Arc::new(
                temps_core::EncryptionService::new("0123456789abcdef0123456789abcdef")
                    .expect("a key"),
            ),
            Arc::new(temps_config::ConfigService::new(Arc::new(config), db)),
            None,
            Arc::new(NoWorkers),
        );
        let mut request = Request::builder()
            .uri(format!("/docker/uploaded-image-names{query}"))
            .body(Body::empty())
            .expect("request");
        if let Some(auth) = auth {
            request.extensions_mut().insert(auth);
        }
        let response = configure_routes()
            .with_state(Arc::new(service))
            .oneshot(request)
            .await
            .expect("response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    fn no_queries() -> MockDatabase {
        MockDatabase::new(DatabaseBackend::Postgres)
    }

    #[tokio::test]
    async fn only_an_instance_administrator_reads_the_names() {
        let (status, _) = get_names(no_queries(), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Names of every project: reading settings is not enough.
        let key = |permission| {
            AuthContext::new_api_key(user(), None, Some(vec![permission]), "key".to_string(), 7)
        };
        for auth in [
            key(Permission::ProjectsRead),
            key(Permission::SettingsRead),
            AuthContext::new_session(user(), Role::User),
        ] {
            let (status, body) = get_names(no_queries(), Some(auth)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        }
    }

    #[tokio::test]
    async fn the_result_of_each_server_is_returned() {
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("a time");
        let row = |node_id: i32| image_name_cleanups::Model {
            node_id,
            completed_at: (node_id == 0).then_some(now),
            last_error: (node_id != 0).then(|| "the server is offline".to_string()),
            removed: RemovedNames(vec![RemovedName {
                name: "node:22".to_string(),
                image_id: "sha256:aa".to_string(),
            }]),
            removed_count: 1,
            kept: KeptNames(vec![KeptName {
                name: "tool:1".to_string(),
                image_id: "sha256:aa".to_string(),
                reason: KeptReason::Container,
                container: Some("helper".to_string()),
            }]),
            kept_count: 1,
            pending: RemovedNames(Vec::new()),
            created_at: now,
            updated_at: now,
        };
        // Worker 9 was removed from the cluster since.
        let nodes = [BTreeMap::from([
            ("id", Value::from(3)),
            ("name", Value::from("worker-3")),
        ])];
        let db = || {
            no_queries()
                .append_query_results([nodes.clone()])
                .append_query_results([[row(9), row(3), row(0)]])
        };

        let admin = AuthContext::new_session(user(), Role::Admin);
        let (status, body) = get_names(db(), Some(admin.clone())).await;

        assert_eq!(status, StatusCode::OK, "{body}");
        let body: serde_json::Value = serde_json::from_str(&body).expect("JSON");
        let servers = body["servers"].as_array().expect("servers");
        assert_eq!(servers.len(), 2, "{body}");
        assert_eq!(servers[0]["node_id"], 0);
        assert_eq!(servers[0]["node_name"], serde_json::Value::Null);
        assert_eq!(servers[0]["completed_at"], "2027-01-15T08:00:00Z");
        assert_eq!(servers[0]["removed"][0]["name"], "node:22");
        assert_eq!(servers[0]["kept"][0]["reason"], "container");
        assert_eq!(servers[0]["kept"][0]["container"], "helper");
        assert_eq!(servers[1]["node_name"], "worker-3");
        assert_eq!(servers[1]["last_error"], "the server is offline");

        for (node, listed) in [(3, vec![3]), (9, vec![])] {
            let query = format!("?node_id={node}");
            let (status, body) = get_names_of(&query, db(), Some(admin.clone())).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let body: serde_json::Value = serde_json::from_str(&body).expect("JSON");
            let servers = body["servers"].as_array().expect("servers");
            let ids: Vec<_> = servers.iter().map(|server| &server["node_id"]).collect();
            assert_eq!(ids, listed);
        }
        let (status, _) = get_names_of("?node_id=x", no_queries(), Some(admin)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn a_database_failure_is_a_500_without_its_text() {
        let db = no_queries().append_query_errors([DbErr::Custom("table at 10.0.0.9".into())]);
        let admin = AuthContext::new_session(user(), Role::Admin);
        let (status, body) = get_names(db, Some(admin)).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(body.contains("Image Names Unavailable"), "{body}");
        assert!(!body.contains("10.0.0.9"), "{body}");
    }
}
