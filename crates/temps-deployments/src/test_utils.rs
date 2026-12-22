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
