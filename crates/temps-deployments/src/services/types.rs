// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use serde::{Deserialize, Serialize};
use temps_core::UtcDateTime;
use temps_entities::{deployment_config::DeploymentConfigSnapshot, prelude::DeploymentMetadata};

// Deployment-related types
#[derive(Debug, Serialize)]
pub struct Deployment {
    pub id: i32,
    pub project_id: i32,
    pub environment_id: i32,
    pub environment: DeploymentEnvironment,
    pub status: String,
    pub url: String,
    pub commit_hash: Option<String>,
    pub commit_message: Option<String>,
    pub branch: Option<String>,
    pub tag: Option<String>,
    pub created_at: UtcDateTime,
    pub started_at: Option<UtcDateTime>,
    pub finished_at: Option<UtcDateTime>,
    pub screenshot_location: Option<String>,
    pub commit_author: Option<String>,
    pub commit_date: Option<UtcDateTime>,
    pub is_current: bool,
    pub cancelled_reason: Option<String>,
    /// Deployment configuration snapshot (resources, replicas, environment variables, etc.)
    pub deployment_config: Option<DeploymentConfigSnapshot>,
    /// Deployment metadata (build info, git event, etc.)
    pub metadata: Option<DeploymentMetadata>,
    /// Whether the deployment's image runs as root (uid 0), as the deploy
    /// pipeline recorded it.
    pub runs_as_root: bool,
    /// The `USER` the deployment's image declares, as written.
    pub image_user: Option<String>,
    /// The registry image the deployment runs, by digest.
    pub resolved_image: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct DeploymentListResponse {
    pub deployments: Vec<Deployment>,
    pub total: i64,
    pub page: i64,
    pub per_page: i64,
}

/// Minimal deployment presentation data used by batch project-card queries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LatestDeploymentMedia {
    pub project_id: i32,
    /// State of the newest deployment attempt, which may differ from the
    /// older deployment that is still serving traffic and supplying media.
    pub latest_attempt_status: String,
    /// Public deployment URL when this is a currently served deployment.
    /// Historical screenshot fallbacks deliberately omit the URL.
    pub url: Option<String>,
    pub screenshot_location: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct DeploymentDomain {
    pub id: i32,
    pub domain: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeploymentEnvironment {
    pub id: i32,
    pub name: String,
    pub slug: String,
    /// Best first: the primary address (ADR 068 D4) when it is known.
    pub domains: Vec<String>,
    /// The primary address as a URL; `None` while it is unknown or there is
    /// none.
    pub primary_url: Option<String>,
    /// Who can open the primary address, as far as Temps checked.
    pub primary_extent: Option<temps_core::environment_address::ReachExtent>,
    /// Why nobody can reach the environment, when reachability is sure.
    pub no_address_reason: Option<String>,
    /// ADR 068 D5, for the environment's current deployment.
    pub reachability_warning: Option<temps_core::environment_address::ReachabilityWarning>,
}

#[derive(Debug, Serialize)]
pub struct DeploymentPipeline {
    pub id: i32,
    pub status: String,
    pub created_at: UtcDateTime,
    pub updated_at: UtcDateTime,
    pub log_id: String,
    pub result: Option<serde_json::Value>,
    pub started_at: Option<UtcDateTime>,
    pub finished_at: Option<UtcDateTime>,
    pub branch_ref: Option<String>,
    pub tag_ref: Option<String>,
    pub commit_sha: Option<String>,
    pub commit_message: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct DeploymentStage {
    pub id: i32,
    pub deployment_id: i32,
    pub stage_name: String,
    pub status: String,
    pub log_file_path: String,
    pub created_at: UtcDateTime,
    pub updated_at: UtcDateTime,
    pub started_at: Option<UtcDateTime>,
    pub finished_at: Option<UtcDateTime>,
}

#[derive(Deserialize)]
pub struct UpdateDeploymentSettingsRequest {
    pub cpu_request: Option<i32>,
    pub cpu_limit: Option<i32>,
    pub memory_request: Option<i32>,
    pub memory_limit: Option<i32>,
}

#[derive(Debug, Serialize)]
pub struct Pipeline {
    pub id: i32,
    pub project_id: i32,
    pub environment_id: i32,
    pub status: String,
    pub created_at: UtcDateTime,
    pub updated_at: UtcDateTime,
    pub log_id: String,
    pub result: Option<serde_json::Value>,
    pub started_at: Option<UtcDateTime>,
    pub finished_at: Option<UtcDateTime>,
    pub branch_ref: Option<String>,
    pub tag_ref: Option<String>,
    pub commit_sha: Option<String>,
    pub commit_message: Option<String>,
    pub commit_json: Option<serde_json::Value>,
}
