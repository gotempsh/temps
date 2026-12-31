// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr, FromJsonQueryResult};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;
use utoipa::ToSchema;

use super::deployment_config::DeploymentConfigSnapshot;

/// Git push event information that triggered the deployment
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GitPushEvent {
    /// Repository name
    pub repo: String,
    /// Repository owner/organization
    pub owner: String,
    /// Branch that was pushed
    pub branch: String,
    /// Commit SHA
    pub commit: String,
}

/// Deployment metadata - typed information about the deployment
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, FromJsonQueryResult, ToSchema)]
#[serde(rename_all = "camelCase")]
#[derive(Default)]
pub struct DeploymentMetadata {
    /// Git push event that triggered this deployment (if from webhook)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_push_event: Option<GitPushEvent>,

    /// Build duration in milliseconds
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_duration_ms: Option<i64>,

    /// Deployment duration in milliseconds
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deployment_duration_ms: Option<i64>,

    /// Total size of the built image in bytes
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_size_bytes: Option<i64>,

    /// Number of files in the build output
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_count: Option<i32>,

    /// Docker builder used (e.g., "nixpacks", "dockerfile")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub builder: Option<String>,

    /// Dockerfile path if using Dockerfile builder
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dockerfile_path: Option<String>,

    /// Whether this is a rollback deployment
    #[serde(default)]
    pub is_rollback: bool,

    /// ID of the deployment this was rolled back from (if applicable)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rolled_back_from_id: Option<i32>,

    /// Custom labels/tags for the deployment
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,

    // =========================================================================
    // Remote deployment fields (for Git-less deployments)
    // =========================================================================
    /// External Docker image reference (for docker_image source type)
    /// e.g., "ghcr.io/org/app:v1.0" or "docker.io/myapp:sha-abc123"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_image_ref: Option<String>,

    /// External image ID (reference to external_images table)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_image_id: Option<i32>,

    /// Static bundle ID (reference to static_bundles table, for static_files source type)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub static_bundle_id: Option<i32>,

    /// Static bundle path in blob storage (for static_files source type)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub static_bundle_path: Option<String>,

    /// Static bundle content type (for proper extraction: application/gzip or application/zip)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub static_bundle_content_type: Option<String>,

    /// Uploaded source archive ID. Source archives are extracted before the
    /// regular preset build pipeline and do not require Git metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_bundle_id: Option<i32>,

    /// Uploaded source archive path in the Temps data directory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_bundle_path: Option<String>,

    /// Uploaded source archive content type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_bundle_content_type: Option<String>,

    /// Source type for THIS specific deployment (for Manual/flexible projects)
    /// This allows Manual projects to have deployments via different methods
    /// (docker_image, static_files, or git) while keeping per-deployment tracking
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deployment_source_type: Option<crate::source_type::SourceType>,

    /// Whether the image was uploaded directly (via docker save/load) rather than pulled from registry
    /// When true, the PullExternalImageJob is skipped since the image is already loaded locally
    #[serde(default)]
    pub image_uploaded_locally: bool,

    /// Docker image ID of the locally uploaded image (sha256:...)
    /// Used to verify the image exists before deployment
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uploaded_image_id: Option<String>,

    /// Docker image ID (sha256:...) a registry image resolved to when this
    /// deployment pulled it. A tag can be moved to other content later; this
    /// is the content this deployment's containers were created from. Absent
    /// when a worker node pulled the image itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pulled_image_id: Option<String>,

    /// Explicit deploy-time HTTP health-check path override.
    /// Image/static deploys can't read `.temps.yaml`, so this lets the deploy
    /// request set a custom path (e.g. "/api/healthz"). When present it takes
    /// priority over any `.temps.yaml` `health.path` value. Always starts with '/'.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health_check_path: Option<String>,

    /// Container startup settings captured when planning this deployment.
    /// Keeping an explicit empty snapshot prevents later project edits from
    /// changing a rollback or promotion's image defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_overrides: Option<super::preset::ContainerRuntimeOverrides>,

    /// Command passed to a prebuilt image entrypoint. Stored in deployment
    /// metadata so redeploy, rollback, and node failover reproduce the exact
    /// workload rather than falling back to the image default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
}

impl DeploymentMetadata {
    pub fn container_runtime(&self) -> super::preset::ContainerRuntimeOverrides {
        let mut runtime = self.runtime_overrides.clone().unwrap_or_default();
        // An explicit image-deploy command keeps its existing precedence.
        if self.command.is_some() {
            runtime.command = self.command.clone();
        }
        runtime
    }
}

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "deployments")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub project_id: i32,
    pub environment_id: i32,
    pub created_at: DBDateTime,
    pub updated_at: DBDateTime,
    pub slug: String,
    pub state: String,
    /// Typed deployment metadata (build info, rollback info, etc.)
    pub metadata: Option<DeploymentMetadata>,
    pub deploying_at: Option<DBDateTime>,
    pub ready_at: Option<DBDateTime>,
    // Workflow fields (replacing pipeline_id)
    pub started_at: Option<DBDateTime>,
    pub finished_at: Option<DBDateTime>,
    pub context_vars: Option<Json>, // Global context variables for the workflow
    pub branch_ref: Option<String>,
    pub tag_ref: Option<String>,
    pub commit_sha: Option<String>,
    pub commit_message: Option<String>,
    pub commit_author: Option<String>,
    pub commit_json: Option<Json>,
    pub cancelled_reason: Option<String>,
    // Static deployment fields
    pub static_dir_location: Option<String>,
    pub screenshot_location: Option<String>,
    pub image_name: Option<String>,
    /// Deployment configuration snapshot at the time of deployment
    /// This captures what resources, replicas, environment variables, and settings were used for this specific deployment
    /// Allows tracking changes in configuration over time
    pub deployment_config: Option<DeploymentConfigSnapshot>,
    /// ID of the source deployment this was promoted from (if applicable)
    pub promoted_from_deployment_id: Option<i32>,
    /// Client-generated correlation ID for a local-image-upload deployment.
    /// Lets a client that lost the HTTP response (e.g. after a timeout) look
    /// up the exact deployment its upload produced instead of guessing from
    /// timing, and lets the server reject a literal retry of the same
    /// upload attempt instead of importing and deploying the image twice.
    pub upload_request_id: Option<String>,
    /// ADR 045: true once any container of this deployment has ever had the
    /// host Docker socket mounted into it, per the executing host's own
    /// `DeployResult.docker_socket_mounted`. Never cleared once set --
    /// exec/terminal authorization checks this instead of the project's
    /// *current* slug, since renaming a project away from a granted slug
    /// (admin-only) does not stop or recreate its already-running
    /// containers.
    pub docker_socket_mounted: bool,
    /// Whether this deployment's image runs its process as root (uid 0),
    /// resolved once by the deploy pipeline against the image's own
    /// `/etc/passwd`. `false` when the image runs as another user, its user
    /// could not be resolved, or it was never checked. A serialized row
    /// written before the column existed reads as `false`, the column's own
    /// default.
    #[serde(default)]
    pub runs_as_root: bool,
    /// The `USER` the deployment's image declares, as written; `None` when
    /// it declares none (it then runs as root) or was never checked.
    pub image_user: Option<String>,
    /// The registry image this deployment runs, by digest:
    /// `registry/repository@sha256:…`. `image_name` keeps the reference that
    /// was asked for. Restarts, replicas, other nodes, rollbacks and
    /// promotions use this one, so a tag moved later changes nothing. `None`
    /// for an image built or uploaded here and for a deployment made before
    /// the column existed.
    #[serde(default)]
    pub resolved_image: Option<String>,
}

impl Model {
    /// The image this deployment runs: the recorded digest, or the reference
    /// that was asked for when there is none. A tag may have moved since, so
    /// anything that looks at the image again starts here.
    pub fn running_image(&self) -> Option<&str> {
        self.resolved_image
            .as_deref()
            .or(self.image_name.as_deref())
    }
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::projects::Entity",
        from = "Column::ProjectId",
        to = "super::projects::Column::Id"
    )]
    Project,
    #[sea_orm(
        belongs_to = "super::environments::Entity",
        from = "Column::EnvironmentId",
        to = "super::environments::Column::Id"
    )]
    Environment,
    #[sea_orm(has_many = "super::deployment_jobs::Entity")]
    Jobs,
    #[sea_orm(has_many = "super::deployment_containers::Entity")]
    Containers,
    #[sea_orm(has_many = "super::deployment_domains::Entity")]
    Domains,
}

impl Related<super::projects::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Project.def()
    }
}

impl Related<super::environments::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Environment.def()
    }
}

impl Related<super::deployment_jobs::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Jobs.def()
    }
}

impl Related<super::deployment_containers::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Containers.def()
    }
}

impl Related<super::deployment_domains::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Domains.def()
    }
}

#[async_trait]
impl ActiveModelBehavior for ActiveModel {
    async fn before_save<C>(mut self, _db: &C, insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        let now = chrono::Utc::now();

        if insert {
            if self.created_at.is_not_set() {
                self.created_at = Set(now);
            }
            if self.updated_at.is_not_set() {
                self.updated_at = Set(now);
            }
        } else {
            self.updated_at = Set(now);
        }

        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preset::ContainerRuntimeOverrides;

    #[test]
    fn container_runtime_snapshot_preserves_arguments_and_image_deploy_precedence() {
        let mut metadata = DeploymentMetadata {
            runtime_overrides: Some(ContainerRuntimeOverrides {
                command: Some(vec![
                    "worker".into(),
                    "argument with spaces".into(),
                    "".into(),
                ]),
                entrypoint: Some(vec![]),
            }),
            ..Default::default()
        };
        let json = serde_json::to_value(&metadata).unwrap();
        let restored: DeploymentMetadata = serde_json::from_value(json).unwrap();
        assert_eq!(
            restored.container_runtime(),
            metadata.runtime_overrides.clone().unwrap()
        );
        metadata.command = Some(vec!["explicit-image-command".into()]);
        assert_eq!(metadata.container_runtime().command, metadata.command);
        assert_eq!(metadata.container_runtime().entrypoint, Some(vec![]));
        assert_eq!(
            DeploymentMetadata::default().container_runtime(),
            ContainerRuntimeOverrides::default()
        );
    }

    /// A deployment serialized before the image-user columns existed still
    /// reads, as "not checked": the columns' own defaults.
    #[test]
    fn a_deployment_without_the_image_user_fields_reads_as_not_checked() {
        let now = chrono::Utc::now();
        let deployment: Model = serde_json::from_value(serde_json::json!({
            "id": 1, "project_id": 1, "environment_id": 1, "slug": "my-app-1",
            "state": "running", "created_at": now, "updated_at": now,
            "docker_socket_mounted": false
        }))
        .unwrap();
        assert!(!deployment.runs_as_root);
        assert_eq!(deployment.image_user, None);
    }

    #[test]
    fn the_running_image_is_the_recorded_digest_before_the_requested_tag() {
        let now = chrono::Utc::now();
        let mut deployment: Model = serde_json::from_value(serde_json::json!({
            "id": 1, "project_id": 1, "environment_id": 1, "slug": "my-app-1",
            "state": "running", "created_at": now, "updated_at": now,
            "docker_socket_mounted": false
        }))
        .unwrap();
        assert_eq!(deployment.running_image(), None);

        deployment.image_name = Some("registry.example.com/app:main".into());
        assert_eq!(
            deployment.running_image(),
            Some("registry.example.com/app:main")
        );

        let digest = format!("registry.example.com/app@sha256:{}", "a".repeat(64));
        deployment.resolved_image = Some(digest.clone());
        assert_eq!(deployment.running_image(), Some(digest.as_str()));
    }
}
