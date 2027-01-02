// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Remote Deployment Service
//!
//! Handles deployments from external sources:
//! - Pre-built Docker images from external registries (DockerHub, GHCR, ECR, etc.)
//! - Static file bundles (tar.gz or zip) uploaded via API
//!
//! This service enables Git-less deployments where builds happen externally
//! (CI/CD pipelines, local machines, etc.) and only the final artifacts are deployed.

use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
    QueryOrder, Set,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_core::UtcDateTime;
use temps_entities::{deployments, environments, external_images, projects, static_bundles};
use thiserror::Error;
use tracing::{debug, info};
use utoipa::ToSchema;

/// Longest image reference `external_images.image_ref` holds.
const MAX_IMAGE_REF_LEN: usize = 500;

/// Error types for remote deployment operations
#[derive(Error, Debug)]
pub enum RemoteDeploymentError {
    #[error("Database error: {0}")]
    Database(#[from] sea_orm::DbErr),

    #[error("External image {image_id} not found in project {project_id}")]
    ImageNotFound { project_id: i32, image_id: i32 },

    #[error(
        "Image {image_ref} was not uploaded to environment {environment_id} of project \
         {project_id}. Upload it there first"
    )]
    UploadedImageNotFound {
        project_id: i32,
        environment_id: i32,
        image_ref: String,
    },

    #[error("Static bundle {bundle_id} not found in project {project_id}")]
    BundleNotFound { project_id: i32, bundle_id: i32 },

    #[error("Project not found: {0}")]
    ProjectNotFound(i32),

    #[error("Environment not found: {0}")]
    EnvironmentNotFound(i32),

    #[error("Environment {environment_id} does not belong to project {project_id}")]
    EnvironmentNotInProject {
        project_id: i32,
        environment_id: i32,
    },

    #[error("Invalid image reference: {0}")]
    InvalidImageRef(String),

    #[error("Storage error: {0}")]
    StorageError(String),

    #[error("Deployment error: {0}")]
    DeploymentError(String),
}

/// Request to register an external Docker image
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct RegisterExternalImageRequest {
    /// Full image reference (e.g., "docker.io/myapp:v1.0", "ghcr.io/org/app:sha-abc123")
    pub image_ref: String,
    /// Optional digest for verification (e.g., "sha256:abc123...")
    pub digest: Option<String>,
    /// Optional tag for this image
    pub tag: Option<String>,
    /// Optional metadata (build info, commit hash, etc.)
    pub metadata: Option<serde_json::Value>,
}

/// Request to deploy from an external image
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct DeployFromExternalImageRequest {
    /// External image ID (from register_external_image) or direct image reference
    pub image_ref: String,
    /// Environment ID to deploy to
    pub environment_id: i32,
    /// Number of replicas (defaults to 1)
    pub replicas: Option<i32>,
    /// Additional environment variables for this deployment
    pub environment_variables: Option<std::collections::HashMap<String, String>>,
}

/// Request to upload a static bundle
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct UploadStaticBundleRequest {
    /// Original filename from upload (e.g., "dist.tar.gz")
    pub original_filename: Option<String>,
    /// Content type (e.g., "application/gzip", "application/zip")
    /// If not provided, will be auto-detected from filename
    pub content_type: Option<String>,
    /// Optional metadata (build info, commit hash, etc.)
    pub metadata: Option<serde_json::Value>,
}

// Re-export BundleFormat from entity for convenience
pub use temps_entities::static_bundles::BundleFormat;

/// Request to deploy a static bundle
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct DeployStaticBundleRequest {
    /// Static bundle ID
    pub bundle_id: i32,
    /// Environment ID to deploy to
    pub environment_id: i32,
}

/// Response for external image operations
#[derive(Debug, Serialize, ToSchema)]
pub struct ExternalImageInfo {
    pub id: i32,
    pub project_id: i32,
    pub image_ref: String,
    pub digest: Option<String>,
    pub size_bytes: Option<i64>,
    pub tag: Option<String>,
    pub metadata: Option<serde_json::Value>,
    #[schema(value_type = String, format = DateTime, example = "2025-10-12T12:15:47.609192Z")]
    pub pushed_at: UtcDateTime,
    #[schema(value_type = String, format = DateTime, example = "2025-10-12T12:15:47.609192Z")]
    pub created_at: UtcDateTime,
}

impl From<external_images::Model> for ExternalImageInfo {
    fn from(model: external_images::Model) -> Self {
        Self {
            id: model.id,
            project_id: model.project_id,
            image_ref: model.image_ref,
            digest: model.digest,
            size_bytes: model.size_bytes,
            tag: model.tag,
            metadata: model.metadata,
            pushed_at: model.pushed_at,
            created_at: model.created_at,
        }
    }
}

/// Response for static bundle operations
#[derive(Debug, Serialize, ToSchema)]
pub struct StaticBundleInfo {
    pub id: i32,
    pub project_id: i32,
    /// Path to the bundle in blob storage
    pub blob_path: String,
    /// Original filename from upload
    pub original_filename: Option<String>,
    /// Content type (e.g., "application/gzip", "application/zip")
    pub content_type: String,
    /// Bundle format (derived from content_type)
    pub format: Option<String>,
    pub size_bytes: i64,
    pub checksum: Option<String>,
    pub metadata: Option<serde_json::Value>,
    #[schema(value_type = String, format = DateTime, example = "2025-10-12T12:15:47.609192Z")]
    pub uploaded_at: UtcDateTime,
    #[schema(value_type = String, format = DateTime, example = "2025-10-12T12:15:47.609192Z")]
    pub created_at: UtcDateTime,
}

impl From<static_bundles::Model> for StaticBundleInfo {
    fn from(model: static_bundles::Model) -> Self {
        let format = model.format().map(|f| f.extension().to_string());
        Self {
            id: model.id,
            project_id: model.project_id,
            blob_path: model.blob_path,
            original_filename: model.original_filename,
            content_type: model.content_type,
            format,
            size_bytes: model.size_bytes,
            checksum: model.checksum,
            metadata: model.metadata,
            uploaded_at: model.uploaded_at,
            created_at: model.created_at,
        }
    }
}

/// Service for managing remote deployments
#[derive(Clone)]
pub struct RemoteDeploymentService {
    db: Arc<DatabaseConnection>,
}

impl RemoteDeploymentService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    // =========================================================================
    // Deployment Targets
    // =========================================================================

    /// The live project a deployment request targets.
    ///
    /// Separate from [`Self::deployment_environment`] because callers run their
    /// authorization and source-type checks on the project before the
    /// environment is even looked at.
    pub async fn deployment_project(
        &self,
        project_id: i32,
    ) -> Result<projects::Model, RemoteDeploymentError> {
        projects::Entity::find_by_id(project_id)
            .filter(projects::Column::IsDeleted.eq(false))
            .one(self.db.as_ref())
            .await?
            .ok_or(RemoteDeploymentError::ProjectNotFound(project_id))
    }

    /// The live environment a deployment request targets, scoped to the
    /// project the caller was authorized for.
    pub async fn deployment_environment(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<environments::Model, RemoteDeploymentError> {
        let environment = environments::Entity::find_by_id(environment_id)
            .filter(environments::Column::DeletedAt.is_null())
            .one(self.db.as_ref())
            .await?
            .ok_or(RemoteDeploymentError::EnvironmentNotFound(environment_id))?;
        if environment.project_id != project_id {
            return Err(RemoteDeploymentError::EnvironmentNotInProject {
                project_id,
                environment_id,
            });
        }
        Ok(environment)
    }

    /// The ID of `image_ref`, the name Temps gave an uploaded image, as
    /// recorded when this environment deployed it. `None` for an upload from
    /// before IDs were recorded. No registry has such an image, and another
    /// environment's is not this one's to run.
    pub async fn uploaded_image_id(
        &self,
        project_id: i32,
        environment_id: i32,
        image_ref: &str,
    ) -> Result<Option<String>, RemoteDeploymentError> {
        deployments::Entity::find()
            .filter(deployments::Column::ProjectId.eq(project_id))
            .filter(deployments::Column::EnvironmentId.eq(environment_id))
            .filter(deployments::Column::ImageName.eq(image_ref))
            .filter(Expr::cust(
                "(deployments.metadata->>'imageUploadedLocally')::boolean",
            ))
            .order_by_desc(deployments::Column::Id)
            .one(self.db.as_ref())
            .await?
            .map(|deployment| deployment.metadata.unwrap_or_default().uploaded_image_id)
            .ok_or_else(|| RemoteDeploymentError::UploadedImageNotFound {
                project_id,
                environment_id,
                image_ref: image_ref.to_string(),
            })
    }

    /// Record on `project` that a deployment of it was just created, for
    /// the project list's "last deployed" order.
    pub async fn stamp_last_deployment(
        &self,
        project: projects::Model,
    ) -> Result<(), RemoteDeploymentError> {
        let mut active_project: projects::ActiveModel = project.into();
        active_project.last_deployment = Set(Some(chrono::Utc::now()));
        active_project.update(self.db.as_ref()).await?;
        Ok(())
    }

    // =========================================================================
    // External Image Operations
    // =========================================================================

    /// Register an external Docker image for a project
    ///
    /// This records the image reference in the database without actually pulling the image.
    /// The image will be pulled at deployment time using the host's Docker credentials.
    pub async fn register_external_image(
        &self,
        project_id: i32,
        request: RegisterExternalImageRequest,
    ) -> Result<ExternalImageInfo, RemoteDeploymentError> {
        // Validate image reference format
        if request.image_ref.is_empty() {
            return Err(RemoteDeploymentError::InvalidImageRef(
                "Image reference cannot be empty".to_string(),
            ));
        }
        // The column holds 500 characters; a longer reference was a database
        // error. No valid reference contains a control character.
        temps_core::names::check_length("image_ref", &request.image_ref, MAX_IMAGE_REF_LEN)
            .and_then(|()| temps_core::names::check_printable("image_ref", &request.image_ref))
            .map_err(|error| RemoteDeploymentError::InvalidImageRef(error.to_string()))?;

        debug!(
            "Registering external image for project {}: {}",
            project_id, request.image_ref
        );

        let now = chrono::Utc::now();

        let active_model = external_images::ActiveModel {
            project_id: Set(project_id),
            image_ref: Set(request.image_ref.clone()),
            digest: Set(request.digest),
            size_bytes: Set(None), // Will be populated when image is pulled
            tag: Set(request.tag),
            metadata: Set(request.metadata),
            pushed_at: Set(now),
            created_at: Set(now),
            ..Default::default()
        };

        let model = active_model.insert(self.db.as_ref()).await?;

        info!(
            "Registered external image {} (id={}) for project {}",
            model.image_ref, model.id, project_id
        );

        Ok(model.into())
    }

    /// Get an external image of a project. Another project's image is reported
    /// as missing, so its ID says nothing about what exists there.
    pub async fn get_external_image(
        &self,
        project_id: i32,
        image_id: i32,
    ) -> Result<ExternalImageInfo, RemoteDeploymentError> {
        let model = external_images::Entity::find_by_id(image_id)
            .filter(external_images::Column::ProjectId.eq(project_id))
            .one(self.db.as_ref())
            .await?
            .ok_or(RemoteDeploymentError::ImageNotFound {
                project_id,
                image_id,
            })?;

        Ok(model.into())
    }

    /// List external images for a project
    pub async fn list_external_images(
        &self,
        project_id: i32,
        page: Option<u64>,
        page_size: Option<u64>,
    ) -> Result<(Vec<ExternalImageInfo>, u64), RemoteDeploymentError> {
        let page = page.unwrap_or(1);
        let page_size = temps_core::pagination::clamp_page_size(page_size);

        let query = external_images::Entity::find()
            .filter(external_images::Column::ProjectId.eq(project_id))
            .order_by_desc(external_images::Column::PushedAt);

        let paginator = query.paginate(self.db.as_ref(), page_size);
        let total = paginator.num_items().await?;
        let models = paginator
            .fetch_page(temps_core::config::page_index(page))
            .await?;

        Ok((models.into_iter().map(Into::into).collect(), total))
    }

    /// Get the latest external image for a project
    pub async fn get_latest_external_image(
        &self,
        project_id: i32,
    ) -> Result<Option<ExternalImageInfo>, RemoteDeploymentError> {
        let model = external_images::Entity::find()
            .filter(external_images::Column::ProjectId.eq(project_id))
            .order_by_desc(external_images::Column::PushedAt)
            .one(self.db.as_ref())
            .await?;

        Ok(model.map(Into::into))
    }

    /// Delete an external image registration of a project
    pub async fn delete_external_image(
        &self,
        project_id: i32,
        image_id: i32,
    ) -> Result<(), RemoteDeploymentError> {
        let result = external_images::Entity::delete_by_id(image_id)
            .filter(external_images::Column::ProjectId.eq(project_id))
            .exec(self.db.as_ref())
            .await?;

        if result.rows_affected == 0 {
            return Err(RemoteDeploymentError::ImageNotFound {
                project_id,
                image_id,
            });
        }

        info!(project_id, image_id, "Deleted external image");
        Ok(())
    }

    // =========================================================================
    // Static Bundle Operations
    // =========================================================================

    /// Register a static bundle upload
    ///
    /// This records the bundle metadata in the database. The actual file upload
    /// should be handled separately (e.g., multipart upload to blob storage).
    ///
    /// # Arguments
    /// * `project_id` - The project this bundle belongs to
    /// * `blob_path` - Path to the bundle in blob storage (e.g., "static-bundles/project-123/bundle-abc.tar.gz")
    /// * `size_bytes` - Size of the bundle in bytes
    /// * `request` - Upload request with filename, content type, and metadata
    /// * `checksum` - Optional SHA256 checksum of the bundle
    pub async fn register_static_bundle(
        &self,
        project_id: i32,
        blob_path: String,
        size_bytes: i64,
        request: UploadStaticBundleRequest,
        checksum: Option<String>,
    ) -> Result<StaticBundleInfo, RemoteDeploymentError> {
        debug!(
            "Registering static bundle for project {}: blob_path={}",
            project_id, blob_path
        );

        // Auto-detect content type from filename if not provided
        let content_type = request.content_type.unwrap_or_else(|| {
            if let Some(ref filename) = request.original_filename {
                if let Some(format) = BundleFormat::from_filename(filename) {
                    format.content_type().to_string()
                } else {
                    "application/octet-stream".to_string()
                }
            } else {
                "application/octet-stream".to_string()
            }
        });

        let now = chrono::Utc::now();

        let active_model = static_bundles::ActiveModel {
            project_id: Set(project_id),
            blob_path: Set(blob_path.clone()),
            original_filename: Set(request.original_filename.clone()),
            content_type: Set(content_type),
            size_bytes: Set(size_bytes),
            checksum: Set(checksum),
            metadata: Set(request.metadata),
            uploaded_at: Set(now),
            created_at: Set(now),
            ..Default::default()
        };

        let model = active_model.insert(self.db.as_ref()).await?;

        info!(
            "Registered static bundle (id={}) for project {}: {}",
            model.id,
            project_id,
            request.original_filename.as_deref().unwrap_or(&blob_path)
        );

        Ok(model.into())
    }

    /// Get a static bundle of a project. Another project's bundle is reported
    /// as missing, as for [`Self::get_external_image`].
    pub async fn get_static_bundle(
        &self,
        project_id: i32,
        bundle_id: i32,
    ) -> Result<StaticBundleInfo, RemoteDeploymentError> {
        let model = static_bundles::Entity::find_by_id(bundle_id)
            .filter(static_bundles::Column::ProjectId.eq(project_id))
            .one(self.db.as_ref())
            .await?
            .ok_or(RemoteDeploymentError::BundleNotFound {
                project_id,
                bundle_id,
            })?;

        Ok(model.into())
    }

    /// List static bundles for a project
    pub async fn list_static_bundles(
        &self,
        project_id: i32,
        page: Option<u64>,
        page_size: Option<u64>,
    ) -> Result<(Vec<StaticBundleInfo>, u64), RemoteDeploymentError> {
        let page = page.unwrap_or(1);
        let page_size = temps_core::pagination::clamp_page_size(page_size);

        let query = static_bundles::Entity::find()
            .filter(static_bundles::Column::ProjectId.eq(project_id))
            .order_by_desc(static_bundles::Column::UploadedAt);

        let paginator = query.paginate(self.db.as_ref(), page_size);
        let total = paginator.num_items().await?;
        let models = paginator
            .fetch_page(temps_core::config::page_index(page))
            .await?;

        Ok((models.into_iter().map(Into::into).collect(), total))
    }

    /// Get the latest static bundle for a project
    pub async fn get_latest_static_bundle(
        &self,
        project_id: i32,
    ) -> Result<Option<StaticBundleInfo>, RemoteDeploymentError> {
        let model = static_bundles::Entity::find()
            .filter(static_bundles::Column::ProjectId.eq(project_id))
            .order_by_desc(static_bundles::Column::UploadedAt)
            .one(self.db.as_ref())
            .await?;

        Ok(model.map(Into::into))
    }

    /// Delete a static bundle of a project
    pub async fn delete_static_bundle(
        &self,
        project_id: i32,
        bundle_id: i32,
    ) -> Result<(), RemoteDeploymentError> {
        let result = static_bundles::Entity::delete_by_id(bundle_id)
            .filter(static_bundles::Column::ProjectId.eq(project_id))
            .exec(self.db.as_ref())
            .await?;

        if result.rows_affected == 0 {
            return Err(RemoteDeploymentError::BundleNotFound {
                project_id,
                bundle_id,
            });
        }

        info!(project_id, bundle_id, "Deleted static bundle");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An uploaded image is run again by the name Temps gave it, only where
    /// it was uploaded, and not because something else has that name.
    #[tokio::test]
    async fn an_uploaded_image_is_found_only_in_its_own_environment() {
        use temps_entities::deployments::DeploymentMetadata;
        const IMAGE: &str = "temps.internal/project-1/environment-1/upload-a:immutable";
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable, skipping uploaded image test: {error:#}");
                return;
            }
            Err(error) => panic!("uploaded image database setup failed: {error:#}"),
        };
        let db = test_db.connection_arc();
        let (project, environment, uploaded) =
            crate::services::services::tests::setup_test_data(&db)
                .await
                .unwrap();
        let service = RemoteDeploymentService::new(db.clone());
        let found = |project_id: i32, environment_id: i32| {
            service.uploaded_image_id(project_id, environment_id, IMAGE)
        };
        let record = |id: i32, uploaded_locally: bool, image_id: Option<&str>| {
            let image_id = image_id.map(str::to_string);
            let db = db.clone();
            async move {
                deployments::ActiveModel {
                    id: Set(id),
                    image_name: Set(Some(IMAGE.to_string())),
                    metadata: Set(Some(DeploymentMetadata {
                        external_image_ref: Some(IMAGE.to_string()),
                        image_uploaded_locally: uploaded_locally,
                        uploaded_image_id: image_id,
                        ..Default::default()
                    })),
                    ..Default::default()
                }
                .update(db.as_ref())
                .await
                .unwrap();
            }
        };

        // Somebody typed the name of an image that was never uploaded.
        record(uploaded.id, false, None).await;
        let error = found(project.id, environment.id).await.unwrap_err();
        assert!(error.to_string().contains(IMAGE), "{error}");

        record(uploaded.id, true, Some("sha256:0f3c9a")).await;
        assert_eq!(
            found(project.id, environment.id).await.unwrap().as_deref(),
            Some("sha256:0f3c9a")
        );
        for (project_id, environment_id) in [
            (project.id, environment.id + 1),
            (project.id + 1, environment.id),
        ] {
            assert!(matches!(
                found(project_id, environment_id).await,
                Err(RemoteDeploymentError::UploadedImageNotFound { .. })
            ));
        }

        // One from before IDs were recorded still runs.
        record(uploaded.id, true, None).await;
        assert_eq!(found(project.id, environment.id).await.unwrap(), None);
    }

    /// #2435: `page_size=0` reached the sea-orm paginator and panicked. Both
    /// lists now serve the smallest page instead.
    #[tokio::test]
    async fn a_zero_page_size_lists_external_images_and_static_bundles_without_panicking() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        let count = || {
            vec![std::collections::BTreeMap::from([(
                "num_items".to_string(),
                sea_orm::Value::BigInt(Some(0)),
            )])]
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([count()])
            .append_query_results([Vec::<temps_entities::external_images::Model>::new()])
            .append_query_results([count()])
            .append_query_results([Vec::<temps_entities::static_bundles::Model>::new()])
            .into_connection();
        let service = RemoteDeploymentService::new(Arc::new(db));

        let (images, total) = service
            .list_external_images(1, None, Some(0))
            .await
            .expect("page_size=0 is served, not rejected");
        assert!((images.len(), total) == (0, 0));
        let (bundles, total) = service
            .list_static_bundles(1, Some(0), Some(0))
            .await
            .expect("page=0 and page_size=0 are served, not rejected");
        assert!((bundles.len(), total) == (0, 0));
    }
    use temps_entities::preset::Preset;
    use temps_test_utils::TestDatabase;

    async fn create_test_project(db: &DatabaseConnection) -> i32 {
        create_test_project_named(db, "test-project").await
    }

    async fn create_test_project_named(db: &DatabaseConnection, slug: &str) -> i32 {
        use sea_orm::Set;
        use temps_entities::projects;

        let project = projects::ActiveModel {
            slug: Set(slug.to_string()),
            name: Set("Test Project".to_string()),
            repo_name: Set(String::new()),
            repo_owner: Set(String::new()),
            directory: Set(".".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(Preset::NodeJs),
            source_type: Set(temps_entities::source_type::SourceType::DockerImage),
            ..Default::default()
        };

        project.insert(db).await.unwrap().id
    }

    fn service_over(db: DatabaseConnection) -> RemoteDeploymentService {
        RemoteDeploymentService::new(Arc::new(db))
    }

    fn mock_db() -> sea_orm::MockDatabase {
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
    }

    fn mock_environment(id: i32, project_id: i32) -> environments::Model {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "project_id": project_id,
            "name": "production",
            "slug": "production",
            "subdomain": "app",
            "host": "",
            "upstreams": [],
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "is_preview": false,
            "protected": false,
            "sleeping": false
        }))
        .expect("environment fixture matches the entity")
    }

    #[tokio::test]
    async fn deployment_project_reports_the_id_it_could_not_find() {
        let service = service_over(
            mock_db()
                .append_query_results([Vec::<projects::Model>::new()])
                .into_connection(),
        );

        let error = service.deployment_project(41).await.unwrap_err();

        assert!(matches!(error, RemoteDeploymentError::ProjectNotFound(41)));
    }

    #[tokio::test]
    async fn deployment_project_skips_soft_deleted_rows() {
        let db = Arc::new(
            mock_db()
                .append_query_results([Vec::<projects::Model>::new()])
                .into_connection(),
        );
        let service = RemoteDeploymentService::new(db.clone());

        service.deployment_project(41).await.unwrap_err();

        drop(service);
        let db = Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
        let log = format!("{:?}", db.into_transaction_log());
        assert!(log.contains("is_deleted"), "{log}");
    }

    #[tokio::test]
    async fn deployment_project_surfaces_a_database_error() {
        let service = service_over(
            mock_db()
                .append_query_errors([sea_orm::DbErr::Custom("connection lost".to_string())])
                .into_connection(),
        );

        let error = service.deployment_project(41).await.unwrap_err();

        assert!(matches!(error, RemoteDeploymentError::Database(_)));
    }

    #[tokio::test]
    async fn deployment_environment_returns_a_row_of_the_project() {
        let service = service_over(
            mock_db()
                .append_query_results([vec![mock_environment(7, 3)]])
                .into_connection(),
        );

        let environment = service.deployment_environment(3, 7).await.unwrap();

        assert_eq!(environment.id, 7);
        assert_eq!(environment.project_id, 3);
    }

    #[tokio::test]
    async fn deployment_environment_refuses_another_projects_row() {
        let service = service_over(
            mock_db()
                .append_query_results([vec![mock_environment(7, 99)]])
                .into_connection(),
        );

        let error = service.deployment_environment(3, 7).await.unwrap_err();

        assert!(matches!(
            error,
            RemoteDeploymentError::EnvironmentNotInProject {
                project_id: 3,
                environment_id: 7,
            }
        ));
    }

    #[tokio::test]
    async fn deployment_environment_reports_the_id_it_could_not_find() {
        let db = Arc::new(
            mock_db()
                .append_query_results([Vec::<environments::Model>::new()])
                .into_connection(),
        );
        let service = RemoteDeploymentService::new(db.clone());

        let error = service.deployment_environment(3, 7).await.unwrap_err();

        assert!(matches!(
            error,
            RemoteDeploymentError::EnvironmentNotFound(7)
        ));
        drop(service);
        let db = Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
        let log = format!("{:?}", db.into_transaction_log());
        assert!(log.contains("deleted_at"), "{log}");
    }

    #[tokio::test]
    async fn deployment_environment_surfaces_a_database_error() {
        let service = service_over(
            mock_db()
                .append_query_errors([sea_orm::DbErr::Custom("connection lost".to_string())])
                .into_connection(),
        );

        let error = service.deployment_environment(3, 7).await.unwrap_err();

        assert!(matches!(error, RemoteDeploymentError::Database(_)));
    }

    /// Every lookup and deletion by ID names the project in its statement, so
    /// a row of another project can neither be returned nor removed.
    #[tokio::test]
    async fn artifacts_are_looked_up_and_deleted_within_the_project() {
        let deleted = |rows_affected| sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected,
        };
        let db = Arc::new(
            mock_db()
                .append_query_results([Vec::<external_images::Model>::new()])
                .append_query_results([Vec::<static_bundles::Model>::new()])
                .append_exec_results([deleted(0), deleted(0)])
                .into_connection(),
        );
        let service = RemoteDeploymentService::new(db.clone());

        let errors = [
            service.get_external_image(3, 7).await.unwrap_err(),
            service.get_static_bundle(3, 8).await.unwrap_err(),
            service.delete_external_image(3, 7).await.unwrap_err(),
            service.delete_static_bundle(3, 8).await.unwrap_err(),
        ];

        for error in errors {
            match error {
                RemoteDeploymentError::ImageNotFound {
                    project_id: 3,
                    image_id: 7,
                }
                | RemoteDeploymentError::BundleNotFound {
                    project_id: 3,
                    bundle_id: 8,
                } => {}
                other => panic!("expected a NotFound naming the project and ID, got {other:?}"),
            }
        }
        drop(service);
        let statements = Arc::try_unwrap(db)
            .expect("the service released the connection")
            .into_transaction_log()
            .into_iter()
            .flat_map(|transaction| transaction.statements().to_vec())
            .collect::<Vec<_>>();
        assert_eq!(statements.len(), 4);
        for statement in statements {
            let condition = statement.sql.split(" WHERE ").nth(1).unwrap_or_default();
            assert!(
                condition.contains("\"project_id\""),
                "must be limited to the project: {}",
                statement.sql
            );
        }
    }

    #[tokio::test]
    async fn artifact_lookups_and_deletions_surface_a_database_error() {
        let failure = || sea_orm::DbErr::Custom("connection lost".to_string());
        let service = service_over(
            mock_db()
                .append_query_errors([failure(), failure()])
                .append_exec_errors([failure(), failure()])
                .into_connection(),
        );

        for error in [
            service.get_external_image(3, 7).await.unwrap_err(),
            service.get_static_bundle(3, 8).await.unwrap_err(),
            service.delete_external_image(3, 7).await.unwrap_err(),
            service.delete_static_bundle(3, 8).await.unwrap_err(),
        ] {
            assert!(matches!(error, RemoteDeploymentError::Database(_)));
        }
    }

    /// The deploy that stamps its project as deployed stamps that project
    /// alone, and reports a write that failed.
    #[tokio::test]
    async fn stamping_the_last_deployment_touches_that_project_alone() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(test_db) => test_db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping last deployment stamp test: {error}");
                return;
            }
            Err(error) => panic!("failed to prepare test database: {error}"),
        };
        let db = test_db.connection_arc();
        let service = RemoteDeploymentService::new(db.clone());
        let deployed = create_test_project_named(db.as_ref(), "deployed").await;
        let neighbour = create_test_project_named(db.as_ref(), "neighbour").await;
        let project = service.deployment_project(deployed).await.unwrap();
        assert_eq!(project.last_deployment, None);

        service
            .stamp_last_deployment(project.clone())
            .await
            .unwrap();

        let stamped = service.deployment_project(deployed).await.unwrap();
        assert!(stamped.last_deployment.is_some());
        assert_eq!(stamped.name, project.name);
        let untouched = service.deployment_project(neighbour).await.unwrap();
        assert_eq!(untouched.last_deployment, None);

        let refusing = service_over(
            mock_db()
                .append_query_errors([sea_orm::DbErr::Custom("connection lost".to_string())])
                .into_connection(),
        );
        let error = refusing.stamp_last_deployment(project).await.unwrap_err();
        assert!(matches!(error, RemoteDeploymentError::Database(_)));
    }

    #[tokio::test]
    async fn another_projects_artifacts_look_missing_and_survive_a_deletion() {
        let test_db = TestDatabase::with_migrations()
            .await
            .expect("Failed to create test database");
        let db_arc = test_db.connection_arc();
        let service = RemoteDeploymentService::new(db_arc.clone());
        let owner = create_test_project_named(db_arc.as_ref(), "owner").await;
        let other = create_test_project_named(db_arc.as_ref(), "other").await;

        let image = service
            .register_external_image(
                owner,
                RegisterExternalImageRequest {
                    image_ref: "registry.example/app:v1".to_string(),
                    digest: None,
                    tag: None,
                    metadata: None,
                },
            )
            .await
            .unwrap();
        let bundle = service
            .register_static_bundle(
                owner,
                "static-bundles/owner/dist.tar.gz".to_string(),
                1024,
                UploadStaticBundleRequest {
                    original_filename: Some("dist.tar.gz".to_string()),
                    content_type: None,
                    metadata: None,
                },
                None,
            )
            .await
            .unwrap();

        // The same answer as for an ID that exists nowhere.
        for image_id in [image.id, image.id + 1000] {
            assert!(matches!(
                service.get_external_image(other, image_id).await,
                Err(RemoteDeploymentError::ImageNotFound { .. })
            ));
            assert!(matches!(
                service.delete_external_image(other, image_id).await,
                Err(RemoteDeploymentError::ImageNotFound { .. })
            ));
        }
        for bundle_id in [bundle.id, bundle.id + 1000] {
            assert!(matches!(
                service.get_static_bundle(other, bundle_id).await,
                Err(RemoteDeploymentError::BundleNotFound { .. })
            ));
            assert!(matches!(
                service.delete_static_bundle(other, bundle_id).await,
                Err(RemoteDeploymentError::BundleNotFound { .. })
            ));
        }

        assert_eq!(
            service
                .get_external_image(owner, image.id)
                .await
                .unwrap()
                .image_ref,
            "registry.example/app:v1"
        );
        assert_eq!(
            service
                .get_static_bundle(owner, bundle.id)
                .await
                .unwrap()
                .blob_path,
            "static-bundles/owner/dist.tar.gz"
        );
        service
            .delete_external_image(owner, image.id)
            .await
            .unwrap();
        service
            .delete_static_bundle(owner, bundle.id)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_register_external_image() {
        let test_db = TestDatabase::with_migrations()
            .await
            .expect("Failed to create test database");
        let db_arc = test_db.connection_arc();
        let service = RemoteDeploymentService::new(db_arc.clone());

        let project_id = create_test_project(db_arc.as_ref()).await;

        let request = RegisterExternalImageRequest {
            image_ref: "ghcr.io/myorg/myapp:v1.0".to_string(),
            digest: Some("sha256:abc123".to_string()),
            tag: Some("v1.0".to_string()),
            metadata: Some(serde_json::json!({"commit": "abc123"})),
        };

        let result = service
            .register_external_image(project_id, request)
            .await
            .unwrap();

        assert_eq!(result.project_id, project_id);
        assert_eq!(result.image_ref, "ghcr.io/myorg/myapp:v1.0");
        assert_eq!(result.tag, Some("v1.0".to_string()));
    }

    /// An oversized image reference was a database 500 (#2466); it is now
    /// refused before the insert, and so is one with a control character.
    #[tokio::test]
    async fn register_external_image_refuses_an_oversized_reference_before_the_insert() {
        // No query results are queued: an insert would fail differently.
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let service = RemoteDeploymentService::new(db);
        let too_long = format!("registry.example/{}", "a".repeat(MAX_IMAGE_REF_LEN));
        for image_ref in [too_long.as_str(), "registry.example/app:v1\n"] {
            let error = service
                .register_external_image(
                    1,
                    RegisterExternalImageRequest {
                        image_ref: image_ref.to_string(),
                        digest: None,
                        tag: None,
                        metadata: None,
                    },
                )
                .await
                .unwrap_err();
            assert!(
                matches!(&error, RemoteDeploymentError::InvalidImageRef(message) if message.starts_with("image_ref")),
                "{error:?}"
            );
        }
    }

    #[tokio::test]
    async fn test_list_external_images() {
        let test_db = TestDatabase::with_migrations()
            .await
            .expect("Failed to create test database");
        let db_arc = test_db.connection_arc();
        let service = RemoteDeploymentService::new(db_arc.clone());

        let project_id = create_test_project(db_arc.as_ref()).await;

        // Register multiple images
        for i in 1..=3 {
            let request = RegisterExternalImageRequest {
                image_ref: format!("myapp:v{}.0", i),
                digest: None,
                tag: Some(format!("v{}.0", i)),
                metadata: None,
            };
            service
                .register_external_image(project_id, request)
                .await
                .unwrap();
        }

        let (images, total) = service
            .list_external_images(project_id, None, None)
            .await
            .unwrap();

        assert_eq!(total, 3);
        assert_eq!(images.len(), 3);
        // Should be ordered by pushed_at DESC
        assert_eq!(images[0].tag, Some("v3.0".to_string()));
    }

    #[tokio::test]
    async fn test_register_static_bundle() {
        let test_db = TestDatabase::with_migrations()
            .await
            .expect("Failed to create test database");
        let db_arc = test_db.connection_arc();
        let service = RemoteDeploymentService::new(db_arc.clone());

        let project_id = create_test_project(db_arc.as_ref()).await;

        let request = UploadStaticBundleRequest {
            original_filename: Some("dist.tar.gz".to_string()),
            content_type: Some("application/gzip".to_string()),
            metadata: Some(serde_json::json!({"build": "123"})),
        };

        let result = service
            .register_static_bundle(
                project_id,
                "static-bundles/project-123/dist.tar.gz".to_string(),
                1024 * 1024,
                request,
                Some("sha256:xyz789".to_string()),
            )
            .await
            .unwrap();

        assert_eq!(result.project_id, project_id);
        assert_eq!(result.original_filename, Some("dist.tar.gz".to_string()));
        assert_eq!(result.content_type, "application/gzip");
        assert_eq!(result.format, Some(".tar.gz".to_string()));
        assert_eq!(result.size_bytes, 1024 * 1024);
    }

    #[tokio::test]
    async fn test_auto_detect_content_type() {
        let test_db = TestDatabase::with_migrations()
            .await
            .expect("Failed to create test database");
        let db_arc = test_db.connection_arc();
        let service = RemoteDeploymentService::new(db_arc.clone());

        let project_id = create_test_project(db_arc.as_ref()).await;

        // Test .tar.gz detection
        let request = UploadStaticBundleRequest {
            original_filename: Some("dist.tar.gz".to_string()),
            content_type: None, // Should auto-detect
            metadata: None,
        };

        let result = service
            .register_static_bundle(
                project_id,
                "static-bundles/project-123/bundle-1.tar.gz".to_string(),
                1024,
                request,
                None,
            )
            .await
            .unwrap();

        assert_eq!(result.content_type, "application/gzip");
        assert_eq!(result.format, Some(".tar.gz".to_string()));

        // Test .zip detection
        let request = UploadStaticBundleRequest {
            original_filename: Some("dist.zip".to_string()),
            content_type: None, // Should auto-detect
            metadata: None,
        };

        let result = service
            .register_static_bundle(
                project_id,
                "static-bundles/project-123/bundle-2.zip".to_string(),
                1024,
                request,
                None,
            )
            .await
            .unwrap();

        assert_eq!(result.content_type, "application/zip");
        assert_eq!(result.format, Some(".zip".to_string()));
    }
}
