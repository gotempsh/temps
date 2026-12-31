// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What each [`DeploymentError`] is over HTTP.
//!
//! Every variant is matched by name, so a new one does not compile until it
//! has a status, a title and a detail here.
//!
//! [`DeploymentError`]: crate::services::services::DeploymentError

use axum::http::StatusCode;
use temps_core::problemdetails;
use temps_core::problemdetails::Problem;

impl From<crate::services::services::DeploymentError> for Problem {
    fn from(err: crate::services::services::DeploymentError) -> Self {
        use crate::services::services::DeploymentError;
        match err {
            DeploymentError::QueueError(msg) => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Queue Error")
                    .with_detail(msg)
            }
            DeploymentError::DatabaseConnectionError(reason) => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Database Connection Error")
                    .with_detail(reason)
            }
            DeploymentError::NotFound(msg) => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Deployment Not Found")
                .with_detail(msg),
            // ADR 045: the caller may deploy this project in general, but not
            // this one — its containers run as host root. An admin sending the
            // same request succeeds, so 403, not 400.
            DeploymentError::DockerSocketDeployRequiresAdmin { .. } => {
                problemdetails::new(StatusCode::FORBIDDEN)
                    .with_title("Host Docker Access Deployment Requires An Admin")
                    .with_detail(err.to_string())
            }
            DeploymentError::DatabaseError { reason } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Database Error")
                    .with_detail(reason)
            }
            DeploymentError::SourceRefused(refusal) => refusal.into(),
            // As for a source that is refused before anything is created: the
            // same request gets the same answer until the image or the rule
            // changes.
            DeploymentError::ImageRefused { .. } => {
                problemdetails::new(StatusCode::UNPROCESSABLE_ENTITY)
                    .with_title("Image Not Accepted")
                    .with_detail(err.to_string())
            }
            DeploymentError::InvalidInput(msg) => problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Input")
                .with_detail(msg),
            DeploymentError::InvalidDeploymentState(msg) => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Invalid Deployment State")
                    .with_detail(msg)
            }
            DeploymentError::DeploymentStateConflict { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Deployment State Conflict")
                    .with_detail(err.to_string())
            }
            // The request is well-formed, but the artifact it would reuse
            // is gone: the deployment's state does not allow it, not a fault.
            DeploymentError::RollbackImageMissing { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Rollback Image Missing")
                    .with_detail(err.to_string())
            }
            DeploymentError::EnvironmentNeedsSecondPerson { .. } => {
                super::protected_environment::became_protected_problem(err.to_string())
            }
            DeploymentError::Clearance(refused) => Problem::from(refused),
            DeploymentError::MicroVmReplicaCannotBePaused { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Deployment Cannot Be Paused")
                    .with_detail(err.to_string())
            }
            DeploymentError::DeploymentPauseIncomplete { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Deployment Pause Incomplete")
                    .with_detail(err.to_string())
            }
            DeploymentError::PipelineError(msg) => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Pipeline Error")
                    .with_detail(msg)
            }
            DeploymentError::DeploymentError(msg) => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Deployment Error")
                    .with_detail(msg)
            }
            DeploymentError::InvalidBundlePath { path, reason } => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Invalid Bundle Path")
                    .with_detail(format!("Bundle path '{path}' is invalid: {reason}"))
            }
            DeploymentError::ContainerOperation {
                container_id,
                operation,
                location,
                reason,
            } => problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Container Operation Failed")
                .with_detail(format!(
                    "Container {operation} failed for {container_id} on {location}: {reason}"
                )),
            // Never a 500: this host structurally cannot run containers, and
            // the single shared mapping in `temps_core` carries the remedy.
            DeploymentError::DockerUnavailable(ref error) => Problem::from(error),
            DeploymentError::ContainerExecTimeout {
                container_id,
                timeout_seconds,
            } => problemdetails::new(StatusCode::GATEWAY_TIMEOUT)
                .with_title("Container Exec Timeout")
                .with_detail(format!(
                    "Container exec for {container_id} timed out after {timeout_seconds} seconds"
                )),
            // Same response the other external-hosting refusals give
            // (`refuse_external_project`): the request is well-formed, but
            // the project's state does not allow it.
            DeploymentError::ProjectHostedExternally { reason, .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_type("https://temps.sh/probs/project-hosted-externally")
                    .with_title("Project Runs Outside Temps")
                    .with_detail(reason)
            }
            error @ (DeploymentError::AssetOriginNotFound { .. }
            | DeploymentError::AssetOriginCycle { .. }
            | DeploymentError::EnvironmentResolution(_)) => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Deployment Configuration Error")
                    .with_detail(error.to_string())
            }
            DeploymentError::ReplicaRetire(ref error) => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Replica Retirement Failed")
                    .with_detail(error.to_string())
            }
            DeploymentError::DeploymentNumberAllocation { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Deployment Number Allocation Failed")
                    .with_detail(err.to_string())
            }
            // ADR-135: the typed 403 naming the capability and the machine.
            DeploymentError::HostPolicyDenied { source } => source.into(),
            DeploymentError::WorkerTerminalRefused { .. } => {
                problemdetails::new(StatusCode::FORBIDDEN)
                    .with_title("Terminal Refused By Worker")
                    .with_detail(err.to_string())
            }
            DeploymentError::WorkerTerminalUnavailable { .. } => {
                problemdetails::new(StatusCode::BAD_GATEWAY)
                    .with_title("Worker Terminal Unavailable")
                    .with_detail(err.to_string())
            }
            DeploymentError::WorkerTerminalTimeout { .. } => {
                problemdetails::new(StatusCode::GATEWAY_TIMEOUT)
                    .with_title("Worker Terminal Timeout")
                    .with_detail(err.to_string())
            }
            DeploymentError::DeclaredSecretsUnreadable { .. }
            | DeploymentError::DeclaredSecretsPlannerMissing { .. }
            | DeploymentError::JobContainerUnreadable { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Container Credentials Unavailable")
                    .with_detail(err.to_string())
            }
            // Fixed by renaming the variable the detail names, not by a retry.
            DeploymentError::JobVariablesUndeliverable { .. } => {
                problemdetails::new(StatusCode::UNPROCESSABLE_ENTITY)
                    .with_title("Variables Cannot Be Delivered as Files")
                    .with_detail(err.to_string())
            }
            DeploymentError::Other(msg) => problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Internal Server Error")
                .with_detail(msg),
        }
    }
}
