// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What processing a queued deployment job can end with other than success.

#[derive(Debug)]
pub enum JobProcessorError {
    QueueError(String),
    PipelineError(String),
    DatabaseError(String),
    /// Loading the deployment a new one repeats failed.
    RepeatedDeployment {
        deployment_id: i32,
        project_id: i32,
        source: sea_orm::DbErr,
    },
    FailoverRecoverySemaphoreClosed {
        project_id: i32,
        environment_id: Option<i32>,
        recovery_kind: &'static str,
        reason: String,
    },
    /// Not a failure: the deployment an image-source scan asked for was
    /// overtaken before it was created (ADR-140), so nothing was created.
    /// The caller settles the job as done.
    ImageAttemptSuperseded {
        project_id: i32,
        environment_id: i32,
        source_id: i32,
        attempt: i64,
        reason: String,
    },
    DeploymentCreationFailed {
        project_id: i32,
        environment_id: i32,
        operation: &'static str,
        reason: String,
    },
    /// Nobody approved a deployment asked for by hand, and its environment
    /// needs that by now (ADR-136).
    NeedsSecondPerson(super::services::DeploymentInsertError),
    Other(String),
}

impl std::fmt::Display for JobProcessorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JobProcessorError::QueueError(msg) => write!(f, "Queue error: {}", msg),
            JobProcessorError::PipelineError(msg) => write!(f, "Pipeline error: {}", msg),
            JobProcessorError::DatabaseError(msg) => write!(f, "Database error: {}", msg),
            JobProcessorError::RepeatedDeployment {
                deployment_id,
                project_id,
                source,
            } => write!(
                f,
                "Could not load deployment {deployment_id} of project {project_id} to repeat its image: {source}"
            ),
            JobProcessorError::FailoverRecoverySemaphoreClosed {
                project_id,
                environment_id,
                recovery_kind,
                reason,
            } => write!(
                f,
                "Failover {recovery_kind} recovery for project {project_id}, environment {environment_id:?} could not acquire its deployment slot: {reason}"
            ),
            JobProcessorError::ImageAttemptSuperseded {
                project_id,
                environment_id,
                source_id,
                attempt,
                reason,
            } => write!(
                f,
                "No deployment was created for attempt {attempt} of image source {source_id} in project {project_id}, environment {environment_id}: {reason}"
            ),
            JobProcessorError::DeploymentCreationFailed {
                project_id,
                environment_id,
                operation,
                reason,
            } => write!(
                f,
                "Failed to {operation} deployment for project {project_id}, environment {environment_id}: {reason}"
            ),
            JobProcessorError::NeedsSecondPerson(refused) => write!(f, "{refused}"),
            JobProcessorError::Other(msg) => write!(f, "Other error: {}", msg),
        }
    }
}

impl std::error::Error for JobProcessorError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            JobProcessorError::RepeatedDeployment { source, .. } => Some(source),
            _ => None,
        }
    }
}
