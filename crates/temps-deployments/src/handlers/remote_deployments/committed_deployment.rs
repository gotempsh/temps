// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Starting a deployment an API deploy request (remote image, uploaded
//! image, static bundle) has committed: announcing it, planning its jobs,
//! then running it or settling it as failed, and auditing the request. Run
//! as its own task so a client that disconnects cannot cut it short.

use std::sync::Arc;

use axum::http::StatusCode;
use temps_core::docker_socket_grant::DeployCaller;
use temps_core::problemdetails::{self, Problem};
use temps_core::{AuditOperation, DeploymentCreatedJob, Job};
use temps_entities::{deployments, projects};
use tracing::{debug, error, info};

use super::refuse_unplanned_deployment;
use crate::handlers::types::AppState;

/// A deployment whose row is committed as `pending`, with what the request
/// that created it knows and the rest of its start needs.
pub(super) struct CommittedDeployment {
    pub(super) deployment: deployments::Model,
    pub(super) environment_name: String,
    /// The deploy authority of the principal behind the request.
    pub(super) caller: DeployCaller,
    /// The project to stamp as deployed just now, for the deploy that does.
    pub(super) deployed_project: Option<projects::Model>,
    /// The audit entry of the request, written once the deployment started.
    pub(super) audit: Box<dyn AuditOperation>,
}

/// Start `committed` on its own task and wait for it; returns the
/// deployment once its workflow is handed over.
///
/// Axum drops a handler's future when the client disconnects (a proxy or CLI
/// timeout). The row is already committed by then, so everything after it
/// has to finish whoever is still listening: a deployment dropped while it
/// was being planned would stay `pending` with nothing to run or fail it,
/// one dropped after it was recorded failed would never have its
/// `DeploymentFailed` published (no later call can, the row has ended), and
/// either way the request would leave no audit entry. A spawned task is not
/// dropped with the handler; dropping its `JoinHandle` only detaches it.
pub(super) async fn start_committed_deployment(
    state: Arc<AppState>,
    committed: CommittedDeployment,
) -> Result<deployments::Model, Problem> {
    let deployment_id = committed.deployment.id;
    let environment_id = committed.deployment.environment_id;
    // What goes wrong is logged inside the task: once the client is gone
    // nobody else hears of it.
    let start = tokio::spawn(async move { announce_plan_and_start(&state, committed).await });
    match start.await {
        Ok(started) => started,
        Err(join_error) => {
            error!(
                deployment_id,
                environment_id,
                %join_error,
                "The task starting a committed deployment did not finish"
            );
            Err(problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Deployment Start Failed")
                .with_detail(format!(
                    "Starting deployment {deployment_id} of environment {environment_id} did not finish: {join_error}"
                )))
        }
    }
}

/// The stretch itself, in the order the handlers ran it inline: publish
/// `DeploymentCreated`, plan the jobs, hand the deployment to the gate and
/// the workflow (or record it failed and announce that), write the audit
/// entry.
async fn announce_plan_and_start(
    state: &AppState,
    committed: CommittedDeployment,
) -> Result<deployments::Model, Problem> {
    let CommittedDeployment {
        deployment,
        environment_name,
        caller,
        deployed_project,
        audit,
    } = committed;
    let deployment_id = deployment.id;
    let project_id = deployment.project_id;

    let created = Job::DeploymentCreated(DeploymentCreatedJob {
        deployment_id,
        project_id,
        environment_id: deployment.environment_id,
        environment_name: environment_name.clone(),
        branch: None,
        commit_sha: None,
    });
    if let Err(e) = state.queue_service.send(created).await {
        error!("Failed to send DeploymentCreated event: {}", e);
    }

    if let Some(project) = deployed_project {
        match state
            .remote_deployment_service
            .stamp_last_deployment(project)
            .await
        {
            Ok(()) => debug!(
                "Updated last_deployment timestamp for project {}",
                project_id
            ),
            Err(e) => error!(
                "Failed to update last_deployment for project {}: {}",
                project_id, e
            ),
        }
    }

    match state
        .workflow_planner
        .create_deployment_jobs(deployment_id, caller)
        .await
    {
        Ok(created_jobs) => {
            info!(
                "Created {} jobs for deployment {}",
                created_jobs.len(),
                deployment_id
            );

            // Gate check (if a plugin registered one), then transition to
            // Running and execute the workflow. Delegates to the same
            // helper the job-queue dispatch loop uses so this manual-deploy
            // path can't bypass a gate that the git-push / deploy-image job
            // paths honor.
            let workflow_executor = state.workflow_executor.clone();
            let deployment_gate = state.deployment_gate.clone();
            let db = state.db.clone();
            tokio::spawn(async move {
                let _ = crate::services::job_processor::JobProcessorService::gate_check_then_run(
                    &db,
                    &workflow_executor,
                    &deployment_gate,
                    project_id,
                    &environment_name,
                    deployment_id,
                )
                .await;
            });
        }
        Err(e) => return Err(refuse_unplanned_deployment(state, deployment_id, e.as_ref()).await),
    }

    if let Err(e) = state.audit_service.create_audit_log(audit.as_ref()).await {
        error!("Failed to create audit log: {}", e);
    }

    Ok(deployment)
}
