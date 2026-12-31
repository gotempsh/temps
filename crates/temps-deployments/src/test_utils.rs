// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Test utilities for workflow tests

use crate::workflow::LogWriter;
use crate::workflow::WorkflowContext;
use crate::workflow::WorkflowError;
use async_trait::async_trait;
use std::sync::Arc;

/// Mock LogWriter for testing that doesn't actually write anything
pub struct MockLogWriter {
    stage_id: i32,
}

impl MockLogWriter {
    pub fn new(stage_id: i32) -> Self {
        Self { stage_id }
    }
}

#[async_trait]
impl LogWriter for MockLogWriter {
    async fn write_log(&self, _message: String) -> Result<(), WorkflowError> {
        // No-op for testing
        Ok(())
    }

    fn stage_id(&self) -> i32 {
        self.stage_id
    }
}

/// Create a test WorkflowContext with a mock log writer
pub fn create_test_context(
    workflow_run_id: String,
    deployment_id: i32,
    project_id: i32,
    environment_id: i32,
) -> WorkflowContext {
    let log_writer = Arc::new(MockLogWriter::new(1));
    WorkflowContext::new(
        workflow_run_id,
        deployment_id,
        project_id,
        environment_id,
        log_writer,
    )
}

/// A stored project with nothing but its id and slug set.
#[cfg(test)]
pub(crate) fn project_row(id: i32, slug: &str) -> temps_entities::projects::Model {
    temps_entities::projects::Model {
        name: slug.to_string(),
        slug: slug.to_string(),
        repo_owner: "example-owner".to_string(),
        repo_name: "example-repository".to_string(),
        source_type: temps_entities::source_type::SourceType::Git,
        ..crate::jobs::temps_yaml::test_support::uploaded_source_project(id)
    }
}

/// A stored production-like environment of a project.
#[cfg(test)]
pub(crate) fn environment_row(
    id: i32,
    project_id: i32,
    slug: &str,
) -> temps_entities::environments::Model {
    temps_entities::environments::Model {
        id,
        name: slug.to_string(),
        slug: slug.to_string(),
        subdomain: format!("{slug}.example.com"),
        last_deployment: None,
        host: format!("{slug}.example.com"),
        upstreams: Default::default(),
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        project_id,
        current_deployment_id: None,
        branch: Some("main".to_string()),
        deleted_at: None,
        deployment_config: None,
        is_preview: false,
        protected: false,
        sleeping: false,
        attack_mode: None,
        shield_mode: None,
        shield_exempt_paths: Default::default(),
        force_https: None,
        last_activity_at: None,
        ingress_mode: Default::default(),
        egress_recording: false,
        credential_delivery: Default::default(),
        workload_mode: Default::default(),
    }
}

/// A stored pending deployment with nothing else set.
#[cfg(test)]
pub(crate) fn deployment_row(
    id: i32,
    project_id: i32,
    environment_id: i32,
) -> temps_entities::deployments::Model {
    temps_entities::deployments::Model {
        id,
        project_id,
        environment_id,
        slug: format!("deployment-{id}"),
        state: "pending".to_string(),
        metadata: None,
        deploying_at: None,
        ready_at: None,
        started_at: None,
        finished_at: None,
        context_vars: None,
        branch_ref: None,
        tag_ref: None,
        commit_sha: None,
        commit_message: None,
        commit_author: None,
        commit_json: None,
        cancelled_reason: None,
        static_dir_location: None,
        screenshot_location: None,
        image_name: None,
        deployment_config: None,
        promoted_from_deployment_id: None,
        upload_request_id: None,
        docker_socket_mounted: false,
        runs_as_root: false,
        image_user: None,
        resolved_image: None,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}
