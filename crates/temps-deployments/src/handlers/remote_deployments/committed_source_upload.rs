// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Starting a source upload once its deployment is committed under its
//! `upload_request_id`: planning, queueing and running it, or settling it as
//! failed. Run as its own task so a client that disconnects cannot strand the
//! deployment pending.

use std::sync::Arc;

use axum::http::StatusCode;
use temps_auth::AuthContext;
use temps_core::problemdetails::{self, Problem};
use temps_core::{AuditContext, DeploymentCreatedJob, Job, RequestMetadata};
use temps_entities::deployments;
use tracing::error;

use super::{job_creation_problem, uploaded_source_response, RemoteDeploymentResponse};
use crate::handlers::audit::DeployFromUploadedSourceAudit;
use crate::handlers::types::AppState;
use crate::services::uploaded_source::{
    abandon_uploaded_source, planned_source_upload, run_or_fail_planned_source_upload,
    PlannedSourceUpload,
};

/// A source upload whose bundle and deployment rows are committed, waiting
/// to be planned and queued.
pub(super) struct CommittedSourceUpload {
    pub(super) deployment: deployments::Model,
    pub(super) bundle_id: i32,
    pub(super) archive_path: std::path::PathBuf,
    pub(super) environment_name: String,
}

/// Plan, queue and start a committed source upload, or settle it as failed
/// when it cannot be. Run as its own task by [`deploy_from_uploaded_source`](super::deploy_from_uploaded_source),
/// so a client that disconnects mid-way cannot leave the deployment pending
/// with nothing to run it while retries with its upload_request_id are told
/// it started.
pub(super) async fn start_committed_source_upload(
    state: Arc<AppState>,
    auth: AuthContext,
    metadata: RequestMetadata,
    upload: CommittedSourceUpload,
) -> Result<RemoteDeploymentResponse, Problem> {
    let CommittedSourceUpload {
        deployment,
        bundle_id,
        archive_path,
        environment_name,
    } = upload;
    let project_id = deployment.project_id;
    let environment_id = deployment.environment_id;
    let deployment_id = deployment.id;

    if let Err(error) = state
        .workflow_planner
        .create_deployment_jobs(
            deployment_id,
            super::super::docker_socket::deploy_caller(&auth),
        )
        .await
    {
        abandon_uploaded_source(
            &state.db,
            &state.log_service,
            &state.workflow_executor,
            &deployment,
            bundle_id,
            &archive_path,
            format!("Planning the deployment failed: {error}"),
        )
        .await;
        return Err(job_creation_problem(error.as_ref()));
    }

    // Cancelling a pending deployment is allowed while it is being planned,
    // and planning still writes its job rows. One that is no longer pending
    // is not announced or started: its planned jobs are closed instead, or
    // its stages would poll them forever.
    match planned_source_upload(state.db.as_ref(), deployment_id).await {
        PlannedSourceUpload::StillPending => {}
        PlannedSourceUpload::Ended(current) => return Ok(uploaded_source_response(*current)),
        PlannedSourceUpload::Removed => {
            return Err(problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Deployment Not Found")
                .with_detail(format!(
                    "Source deployment {deployment_id} of environment {environment_id} was removed before it started"
                )));
        }
    }

    if let Err(error) = state
        .queue_service
        .send(Job::DeploymentCreated(DeploymentCreatedJob {
            deployment_id,
            project_id,
            environment_id,
            environment_name: environment_name.clone(),
            branch: None,
            commit_sha: None,
        }))
        .await
    {
        abandon_uploaded_source(
            &state.db,
            &state.log_service,
            &state.workflow_executor,
            &deployment,
            bundle_id,
            &archive_path,
            format!("Queueing the deployment failed: {error}"),
        )
        .await;
        return Err(problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
            .with_title("Deployment Queue Failed")
            .with_detail(error.to_string()));
    }
    tokio::spawn(run_or_fail_planned_source_upload(
        state.db.clone(),
        state.workflow_executor.clone(),
        state.deployment_gate.clone(),
        deployment.clone(),
        environment_name,
    ));

    let audit = DeployFromUploadedSourceAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        project_id,
        environment_id,
        deployment_id,
        source_bundle_id: bundle_id,
    };
    if let Err(error) = state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create uploaded-source audit log: {error}");
    }

    Ok(uploaded_source_response(deployment))
}
