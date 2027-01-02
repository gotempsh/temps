// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! [`DeploymentError`], the deployment service's error type.

use super::*;

#[derive(Error, Debug)]
pub enum DeploymentError {
    #[error("Database connection error: {0}")]
    DatabaseConnectionError(String),

    #[error("Deployment not found")]
    NotFound(String),

    /// The deployment may not come from where it does.
    #[error(transparent)]
    SourceRefused(#[from] temps_core::WorkloadSourceError),

    /// The image a rollback or promotion would run is not allowed in its
    /// environment. `deployment_id` is the new deployment, recorded as failed;
    /// the environment keeps the one it had.
    #[error("Deployment {deployment_id} was not activated: {reason}")]
    ImageRefused { deployment_id: i32, reason: String },

    #[error("Database error: {reason}")]
    DatabaseError { reason: String },

    #[error("Invalid input: {0}")]
    InvalidInput(String),

    #[error("Invalid deployment state: {0}")]
    InvalidDeploymentState(String),

    /// A lifecycle action (pause, resume) was asked of a deployment whose
    /// current state does not allow it, e.g. resuming a stopped or failed
    /// deployment. Mapped to 409: the request is well formed, the
    /// deployment is just not in a state it applies to.
    #[error(
        "Cannot {operation} deployment {deployment_id}: it is '{state}', and only a deployment \
         that is {expected} can be {operation}d"
    )]
    DeploymentStateConflict {
        deployment_id: i32,
        operation: &'static str,
        state: String,
        expected: &'static str,
    },

    /// A pause could not stop every replica, so it put the deployment back in
    /// the state it was paused from, unless something else had already moved
    /// it. Replicas that did stop stay stopped: the operator asked for them
    /// not to run. `state` is what the deployment is now, or "unknown" when
    /// that could not be read, and `next_step` follows from it: a retry is only
    /// advice while a pause would accept it.
    #[error(
        "Pause of deployment {deployment_id} did not complete: stopped {stopped} of {total} \
         replica(s) and could not stop the rest, which are still running ({failures}). The \
         deployment's state is '{state}': {next_step}"
    )]
    DeploymentPauseIncomplete {
        deployment_id: i32,
        stopped: usize,
        total: usize,
        failures: String,
        state: String,
        next_step: &'static str,
    },

    /// A pause was asked of a deployment with a microVM replica, which the
    /// workload plane can only retire for good: there would be nothing for a
    /// resume to bring back. Refused before anything changes. Mapped to 409,
    /// like the other pauses the deployment's current shape does not allow.
    #[error(
        "Cannot pause deployment {deployment_id}: container {container_id} runs in a Firecracker \
         microVM (workload {workload_id}), which cannot be stopped and started again. Redeploy \
         the environment to replace it, or delete the deployment to remove it"
    )]
    MicroVmReplicaCannotBePaused {
        deployment_id: i32,
        container_id: String,
        workload_id: i64,
    },

    #[error("Pipeline error: {0}")]
    PipelineError(String),

    #[error("Deployment error: {0}")]
    DeploymentError(String),

    #[error("Queue error: {0}")]
    QueueError(String),

    /// The caller asked to deploy a project this control plane declares as
    /// requiring the host Docker socket (ADR 045) without instance-admin
    /// authority.
    #[error(
        "{}",
        temps_core::docker_socket_grant::granted_project_deploy_reason(slug)
    )]
    DockerSocketDeployRequiresAdmin { slug: String },

    /// The environment was protected, or second-person approvals turned on,
    /// after the request was checked (ADR-136), so nobody approved the
    /// deployment. Mapped to 409: sent again, the request is held for approval.
    #[error(
        "Environment '{environment_name}' ({environment_id}) of project {project_id} is protected \
         and second-person approvals are on, which was not so when this request was checked. \
         Nothing was deployed; send the request again to have it held for approval"
    )]
    EnvironmentNeedsSecondPerson {
        project_id: i32,
        environment_id: i32,
        environment_name: String,
    },

    /// What was approved is no longer what the deployment would run.
    #[error(transparent)]
    Clearance(#[from] temps_core::ClearanceRefused),

    /// Bundle path (read from DB and joined to data_dir) resolved outside the
    /// data directory.  `path` is the offending resolved path; `reason`
    /// explains how the check failed.
    #[error("Invalid bundle path '{path}': {reason}")]
    InvalidBundlePath { path: String, reason: String },

    #[error("Container {operation} failed for {container_id} on {location}: {reason}")]
    ContainerOperation {
        container_id: String,
        operation: &'static str,
        location: String,
        reason: String,
    },

    /// A container operation was asked of a process that has no local Docker
    /// daemon (e.g. a control plane started with `--profile control-plane`).
    ///
    /// Kept distinct from [`Self::ContainerOperation`] on purpose: that
    /// variant stringifies its cause into a generic 500, which turned "this
    /// host runs no containers, join a worker node" into an opaque server
    /// error. This one is mapped to the shared 409 `WORKER_NODE_REQUIRED`
    /// problem, so the response tells the operator what to do.
    #[error(transparent)]
    DockerUnavailable(#[from] temps_core::DockerUnavailable),

    #[error("Container exec for {container_id} timed out after {timeout_seconds} seconds")]
    ContainerExecTimeout {
        container_id: String,
        timeout_seconds: u64,
    },

    #[error(
        "Cannot resolve the build artifact for deployment {deployment_id} in project {project_id}: source deployment {source_deployment_id} was not found"
    )]
    AssetOriginNotFound {
        project_id: i32,
        deployment_id: i32,
        source_deployment_id: i32,
    },

    #[error(
        "Cannot resolve the build artifact for deployment {deployment_id} in project {project_id}: deployment reuse metadata contains a cycle at deployment {source_deployment_id}"
    )]
    AssetOriginCycle {
        project_id: i32,
        deployment_id: i32,
        source_deployment_id: i32,
    },

    /// The project's app runs outside Temps (`hosting: external`), so Temps
    /// does not create deployments for it. `reason` is the operator-facing
    /// explanation, which already names the project and how to change it.
    #[error("Project {project_id} ('{project_name}') is hosted externally: {reason}")]
    ProjectHostedExternally {
        project_id: i32,
        project_name: String,
        reason: String,
    },

    #[error(transparent)]
    EnvironmentResolution(#[from] super::env_resolver::DeploymentEnvResolutionError),

    /// A replica the workload plane started (a microVM, or a container on
    /// a worker) could not be looked up or retired through the plane.
    #[error(transparent)]
    ReplicaRetire(#[from] crate::services::plane_deployer::ReplicaRetireError),

    /// The project's next deployment number (the `<n>` in its `<project>-<n>`
    /// slug, which is also the container name) could not be allocated.
    #[error("Failed to allocate the next deployment number for project {project_id}: {source}")]
    DeploymentNumberAllocation {
        project_id: i32,
        #[source]
        source: sea_orm::DbErr,
    },

    /// A rollback target's image was built or uploaded on this server and
    /// has since been removed from it, and there is no recorded commit to
    /// build it again from. Refused before a deployment is created.
    #[error(
        "Cannot roll back to deployment {deployment_id} of project {project_id}: its image \
         '{image}' is no longer on this server (removed by image retention or a cleanup), and \
         the deployment records no commit to build it again from. Deploy that version again \
         to restore it"
    )]
    RollbackImageMissing {
        project_id: i32,
        deployment_id: i32,
        image: String,
    },

    /// A host policy file denies the action (ADR-135): this control plane's
    /// own, or the worker's that was asked to perform it.
    #[error("{source}")]
    HostPolicyDenied {
        #[source]
        source: temps_host_policy::HostPolicyDenied,
    },

    /// A worker answered `403` to a terminal the control plane relays, with a
    /// reason this binary cannot read (a capability it does not know). On the
    /// agent's terminal route a `403` comes only from the worker's host policy
    /// gate (ADR-135); bad credentials are `401`.
    #[error(
        "Worker {node} refused to open a terminal in container {container_id}. If its host \
         policy denies container_exec, Settings → Nodes → Host policy shows which machines do."
    )]
    WorkerTerminalRefused { container_id: String, node: String },

    /// A worker could not open a terminal the control plane relays: it was
    /// unreachable, or answered something other than an accepted terminal.
    /// `reason` never carries the worker's address or its token.
    #[error("Worker {node} could not open a terminal in container {container_id}: {reason}")]
    WorkerTerminalUnavailable {
        container_id: String,
        node: String,
        reason: String,
    },

    /// A worker did not answer a terminal request in time.
    #[error(
        "Worker {node} did not answer within {timeout_seconds} seconds when asked to open a \
         terminal in container {container_id}"
    )]
    WorkerTerminalTimeout {
        container_id: String,
        node: String,
        timeout_seconds: u64,
    },

    /// A container created outside a fresh plan (a job cron run, a
    /// promotion, a rollback) in an environment that delivers credentials
    /// as files (ADR-137) needs the environment's declared secrets, and they
    /// could not be read. The container is refused rather than created with
    /// a secret's value possibly left in its configured environment.
    #[error(
        "Cannot read the declared secrets for {what} (project {project_id}, environment \
         {environment_id}), whose environment delivers credentials as files: {source}"
    )]
    DeclaredSecretsUnreadable {
        project_id: i32,
        environment_id: i32,
        what: String,
        #[source]
        source: crate::services::credential_delivery::GatherSecretsError,
    },

    /// The same read, refused because the workflow planner that gathers
    /// declared secrets was never wired into the deployment service: a
    /// startup wiring fault, not something the request can fix.
    #[error(
        "Cannot read the declared secrets for {what} (project {project_id}, environment \
         {environment_id}), whose environment delivers credentials as files: the workflow \
         planner is not wired into the deployment service"
    )]
    DeclaredSecretsPlannerMissing {
        project_id: i32,
        environment_id: i32,
        what: String,
    },

    /// The container a job run starts beside could not be inspected, so how
    /// it got its credentials, and its variables, are unknown.
    #[error(
        "Cannot read container {container_id} (project {project_id}, environment \
         {environment_id}) for the job run beside it: {source}"
    )]
    JobContainerUnreadable {
        project_id: i32,
        environment_id: i32,
        container_id: String,
        #[source]
        source: temps_deployer::DeployerError,
    },

    /// The variables recomputed for a job run beside a container cannot be
    /// delivered as files (ADR-137), e.g. a credential's name cannot be a file
    /// name. The run is refused rather than started with the credential left
    /// in its environment. `source` names the variable, never its value.
    #[error(
        "The variables of container {container_id} (deployment {deployment_id}, project \
         {project_id}, environment {environment_id}) cannot be delivered as files to a job run: \
         {source}"
    )]
    JobVariablesUndeliverable {
        project_id: i32,
        environment_id: i32,
        deployment_id: i32,
        container_id: String,
        #[source]
        source: temps_workload_env::EnvError,
    },

    #[error("Other error: {0}")]
    Other(String),
}

impl From<sea_orm::DbErr> for DeploymentError {
    fn from(error: sea_orm::DbErr) -> Self {
        match error {
            sea_orm::DbErr::RecordNotFound(_) => DeploymentError::NotFound(error.to_string()),
            _ => DeploymentError::DatabaseError {
                reason: error.to_string(),
            },
        }
    }
}

impl DeploymentError {
    /// Why the new `kind` of deployment ("promoted", "rollback") was not
    /// created.
    pub(super) fn not_inserted(kind: &'static str, error: DeploymentInsertError) -> Self {
        match error {
            DeploymentInsertError::NeedsSecondPerson {
                project_id,
                environment_id,
                environment_name,
            } => Self::EnvironmentNeedsSecondPerson {
                project_id,
                environment_id,
                environment_name,
            },
            DeploymentInsertError::Clearance(refused) => Self::Clearance(refused),
            DeploymentInsertError::Number { project_id, source } => {
                Self::DeploymentNumberAllocation { project_id, source }
            }
            error @ DeploymentInsertError::Database { .. } => {
                Self::Other(format!("Failed to create {kind} deployment: {error}"))
            }
        }
    }
}
