// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Request and response types for import handlers

use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_import_types::{
    ImportCredentials, ImportPlan, ImportSelector, ImportSource, StepResult, ValidationReport,
    WorkloadDescriptor, WorkloadId,
};
use utoipa::ToSchema;

use crate::services::ImportOrchestrator;

/// Application state for handlers
pub struct AppState {
    pub import_orchestrator: Arc<ImportOrchestrator>,
    pub audit_service: Arc<dyn temps_core::AuditLogger>,
    /// Asked before an import creates anything: an import creates a project,
    /// which cannot be held for a second person here (ADR-136).
    pub sensitive_action_authorizer: Arc<dyn temps_core::SensitiveActionAuthorizer>,
}

/// Information about an import source
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ImportSourceInfo {
    /// Source identifier
    pub source: ImportSource,
    /// Human-readable name
    pub name: String,
    /// Source version
    pub version: String,
    /// Whether the source is currently available
    pub available: bool,
    /// Capabilities
    pub capabilities: ImportSourceCapabilities,
}

/// Source capabilities
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ImportSourceCapabilities {
    pub supports_volumes: bool,
    pub supports_networks: bool,
    pub supports_health_checks: bool,
    pub supports_resource_limits: bool,
    pub supports_build: bool,
    /// Supports service migration (databases, caches, etc.)
    pub supports_services: bool,
    /// Supports custom domain migration
    pub supports_domains: bool,
    /// Supports full project-level snapshots
    pub supports_project_snapshot: bool,
    /// Supports cluster cost + overprovisioning analysis in the plan
    pub supports_cost_analysis: bool,
    /// Whether this source requires API credentials (token, base URL)
    pub requires_credentials: bool,
}

/// Request to discover workloads
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct DiscoverRequest {
    /// Source to discover from
    pub source: ImportSource,
    /// Platform credentials (required for cloud platforms like Vercel, Railway)
    #[serde(default)]
    pub credentials: ImportCredentials,
    /// Optional selector to filter workloads
    #[serde(default)]
    pub selector: ImportSelector,
}

/// Response with discovered workloads
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DiscoverResponse {
    /// Discovered workloads
    pub workloads: Vec<WorkloadDescriptor>,
}

/// Request to create an import plan
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct CreatePlanRequest {
    /// Source to import from
    pub source: ImportSource,
    /// Workload ID to import
    pub workload_id: WorkloadId,
    /// Platform credentials (required for cloud platforms like Vercel, Railway)
    #[serde(default)]
    pub credentials: ImportCredentials,
    /// Optional repository ID to associate with the import
    /// If provided, preset will be detected from the repository
    pub repository_id: Option<i32>,
}

/// Response with created plan
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CreatePlanResponse {
    /// Session ID for tracking
    pub session_id: String,
    /// Generated import plan
    pub plan: ImportPlan,
    /// Validation report
    pub validation: ValidationReport,
    /// Whether the plan can be executed
    pub can_execute: bool,
}

/// Request to execute an import
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct ExecuteImportRequest {
    /// Session ID from plan creation
    pub session_id: String,
    /// Project name to use (overrides the name from the plan)
    #[schema(example = "my-app")]
    pub project_name: String,
    /// Preset to use for the project (e.g., "nextjs", "express", "docker")
    pub preset: String,
    /// Project directory
    #[schema(example = ".")]
    pub directory: String,
    /// Main branch name
    #[schema(example = "main")]
    pub main_branch: String,
    /// Dry run mode (don't create resources)
    pub dry_run: Option<bool>,
    /// Whether to start the application once it is imported. Defaults to
    /// `true`. With `false` everything else in the plan still happens
    /// (project, environment, variables, services, domains, and the data that
    /// can be copied), but no application container starts, and automatic
    /// deploys are off until someone turns them on.
    #[serde(default)]
    #[schema(default = true)]
    pub start: Option<bool>,
}

/// Response from import execution
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ExecuteImportResponse {
    /// Session ID
    pub session_id: String,
    /// Execution status
    pub status: ImportExecutionStatus,
    /// Created project ID (if completed)
    pub project_id: Option<i32>,
    /// Created environment ID (if completed)
    pub environment_id: Option<i32>,
    /// Created deployment ID (if completed)
    pub deployment_id: Option<i32>,
    /// Per-step results (in execution order)
    pub step_results: Vec<StepResult>,
}

/// Import execution status
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ImportExecutionStatus {
    /// Import is pending
    Pending,
    /// Import is in progress
    InProgress,
    /// Import completed successfully
    Completed,
    /// Everything was imported and, as asked, the application was not started
    #[serde(rename = "imported-not-started")]
    ImportedNotStarted,
    /// Import failed
    Failed,
}

/// Response with import status
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ImportStatusResponse {
    /// Session ID
    pub session_id: String,
    /// Current status
    pub status: ImportExecutionStatus,
    /// Import plan
    pub plan: Option<ImportPlan>,
    /// Validation report
    pub validation: Option<ValidationReport>,
    /// Created project ID
    pub project_id: Option<i32>,
    /// Created environment ID
    pub environment_id: Option<i32>,
    /// Created deployment ID
    pub deployment_id: Option<i32>,
    /// Errors (if any)
    pub errors: Vec<String>,
    /// Warnings (if any)
    pub warnings: Vec<String>,
    /// Created at timestamp
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// Updated at timestamp
    #[serde(with = "chrono::serde::ts_seconds")]
    pub updated_at: chrono::DateTime<chrono::Utc>,
}
