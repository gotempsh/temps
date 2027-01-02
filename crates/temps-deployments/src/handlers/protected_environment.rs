// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The approval gate in front of deploying by hand to a protected
//! environment (ADR-136 D8).
//!
//! `environments.protected` already keeps a Git push from deploying to an
//! environment. While second-person approvals are on, it also means that
//! starting a deployment there by hand, promoting a deployment into it and
//! rolling it back wait for a second person. An environment that is not
//! protected is never asked about, so with approvals off, or on an
//! unprotected environment, every handler behaves exactly as before.
//!
//! A request that can be stored and replayed (a JSON body, or no body) is
//! held with [`require`]. An upload cannot be: it streams hundreds of
//! megabytes the approval record does not keep. [`require_unheld`] refuses it
//! when the policy wants a second person, and names the request that can be
//! held instead.

use axum::http::StatusCode;
use temps_auth::{ApprovalGate, ApprovalSubmission, AuthContext, Permission};
use temps_core::docker_socket_grant::process_grant;
use temps_core::problemdetails::{self, Problem};
use temps_core::{
    ApprovalDetail, ApprovedChange, Clearance, ReplayableRequest, RequestMetadata, SensitiveAction,
};
use temps_docker_util::image_reference::ImageReference;
use temps_entities::preset::ImageRuntimeConfig;
use temps_entities::{deployments, environments, projects};

use super::docker_socket::guard_deploy;
use super::remote_deployments::{
    deployment_target_problem, load_deployment_project, resolve_deploy_image,
    DeployFromImageRequest,
};
use super::types::AppState;
use crate::services::{rebuild_state, DeploymentInsertError};

/// What a deployment is checked at when nothing names a path, as in
/// `DeploymentJobConfig::default`.
const DEFAULT_HEALTH_CHECK_PATH: &str = "/";

/// What a gated operation does to the protected environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProtectedOperation {
    /// Start a deployment there from an image, a bundle or a branch.
    Deploy,
    /// Promote another environment's deployment into it.
    Promote,
    /// Roll it back to one of its earlier deployments.
    Rollback,
}

impl ProtectedOperation {
    fn action(self, project_id: i32, environment_id: i32) -> SensitiveAction {
        match self {
            Self::Deploy => SensitiveAction::DeployToProtectedEnvironment {
                project_id,
                environment_id,
            },
            Self::Promote => SensitiveAction::PromoteToProtectedEnvironment {
                project_id,
                environment_id,
            },
            Self::Rollback => SensitiveAction::RollbackProtectedEnvironment {
                project_id,
                environment_id,
            },
        }
    }

    fn verb(self) -> &'static str {
        match self {
            Self::Deploy => "Deploying to",
            Self::Promote => "Promoting a deployment to",
            Self::Rollback => "Rolling back",
        }
    }
}

/// Who is asking, and on which request.
pub(crate) struct ProtectedCall<'a> {
    pub gate: &'a ApprovalGate,
    pub auth: &'a AuthContext,
    pub metadata: &'a RequestMetadata,
    pub approved: Option<&'a ApprovedChange>,
}

/// The environment a request deploys to, and what it would deploy.
pub(crate) struct ProtectedTarget<'a> {
    pub project_id: i32,
    pub project_name: &'a str,
    pub environment: &'a environments::Model,
    /// What the approver is shown: the image, bundle, branch or deployment.
    /// Names and ids, never a variable's value.
    pub details: Vec<ApprovalDetail>,
    /// State outside the request that decides what runs, as it is now; an
    /// approval only stands for that state (ADR-136).
    pub precondition: Option<String>,
}

/// Hold `held` for a second person when `target` is protected and the
/// policy wants one. An unprotected environment passes without asking, which
/// the [`Clearance`] says: the deployment is refused where it is inserted if
/// the environment is protected by then.
///
/// A request that comes back approved is let through even if the
/// environment stopped being protected in between: the approval names this
/// action and is used once either way.
pub(crate) async fn require(
    call: ProtectedCall<'_>,
    operation: ProtectedOperation,
    target: ProtectedTarget<'_>,
    held: ReplayableRequest,
) -> Result<Clearance, Problem> {
    let environment_id = target.environment.id;
    let action = operation.action(target.project_id, environment_id);
    if !target.environment.protected && call.approved.is_none() {
        return Ok(Clearance::NotAsked {
            action: action.as_str(),
        });
    }
    call.gate
        .require(call.auth, call.metadata, call.approved, action, || {
            ApprovalSubmission {
                project_id: Some(target.project_id),
                environment_id: Some(environment_id),
                required_permission: Permission::DeploymentsCreate,
                summary: format!(
                    "{} protected environment '{}' of project '{}'",
                    operation.verb(),
                    target.environment.name,
                    target.project_name
                ),
                details: target.details,
                request: held,
                // What the operation takes from outside the request: an
                // image deploy's saved runtime, or the project's source and
                // build settings an earlier deployment is rebuilt with.
                precondition: target.precondition,
            }
        })
        .await
}

/// For an upload to a protected environment: refuse it when the policy
/// wants a second person, since an upload cannot be held. `instead` names
/// the request that can be. An unprotected environment passes without
/// asking.
pub(crate) async fn require_unheld(
    gate: &ApprovalGate,
    auth: &AuthContext,
    project_id: i32,
    environment: &environments::Model,
    instead: &str,
) -> Result<(), Problem> {
    if !environment.protected {
        return Ok(());
    }
    gate.require_unheld(
        auth,
        ProtectedOperation::Deploy.action(project_id, environment.id),
        instead,
    )
    .await
    // Whatever the answer, an upload is inserted as one nobody was asked
    // about, and refused there if somebody has to be by then.
    .map(|_| ())
}

/// What an upload handler receives, which the approval record cannot keep.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Upload {
    /// A source archive to build.
    Source,
    /// A `docker save` image tarball.
    ImageTarball,
    /// An image a plugin built on this host's daemon (`claim_local`). Only
    /// the plugin's own verified call may claim it, and a replay by the
    /// approver is not that call.
    LocalImageClaim,
}

impl Upload {
    /// The request that can be held instead.
    fn instead(self, project_id: i32, environment_id: i32) -> String {
        match self {
            Self::Source => format!(
                "Deploy the project's repository with POST /projects/{project_id}/trigger-pipeline, \
                 or a pushed image with POST /projects/{project_id}/environments/{environment_id}/deploy/image"
            ),
            Self::ImageTarball | Self::LocalImageClaim => format!(
                "Push the image to a registry and deploy it with \
                 POST /projects/{project_id}/environments/{environment_id}/deploy/image"
            ),
        }
    }
}

/// The answer when a deployment could not be created. One that needs a second
/// person by now, though it did not when the request was checked, is refused
/// like any other `upload`; a request that can be held (`None`) is to be sent
/// again, and is held then.
pub(crate) fn insert_problem(error: DeploymentInsertError, upload: Option<Upload>) -> Problem {
    match (&error, upload) {
        (
            &DeploymentInsertError::NeedsSecondPerson {
                project_id,
                environment_id,
                ..
            },
            Some(upload),
        ) => temps_auth::second_person::approval_unheld_problem(
            ProtectedOperation::Deploy
                .action(project_id, environment_id)
                .as_str(),
            &upload.instead(project_id, environment_id),
        ),
        (DeploymentInsertError::NeedsSecondPerson { .. }, None) => became_protected_problem(
            format!("{error}. Nothing was deployed; send the request again to have it held for approval"),
        ),
        (DeploymentInsertError::Clearance(refused), _) => refused.clone().into(),
        (DeploymentInsertError::Number { .. }, _) => {
            tracing::error!(%error, "Failed to number a deployment");
            problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Deployment Number Allocation Failed")
                .with_detail(error.to_string())
        }
        (DeploymentInsertError::Database { .. }, _) => {
            tracing::error!(%error, "Failed to create a deployment");
            problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Deployment Creation Failed")
                .with_detail(error.to_string())
        }
    }
}

/// The answer when an uploaded image's deployment could not be created, as
/// [`insert_problem`]. The image was loaded under `image_tag`, which Temps
/// made up for this upload: once the deployment is refused nothing names it,
/// so no clean-up would ever find it, and it is removed here. It is kept after
/// a database error, which can also be a commit whose answer was lost.
pub(crate) async fn uploaded_image_insert_problem(
    image_builder: &dyn temps_deployer::ImageBuilder,
    image_tag: &str,
    error: DeploymentInsertError,
) -> Problem {
    if matches!(
        error,
        DeploymentInsertError::NeedsSecondPerson { .. }
            | DeploymentInsertError::Clearance(_)
            | DeploymentInsertError::Number { .. }
    ) {
        if let Err(remove_error) = image_builder.remove_image(image_tag).await {
            tracing::warn!(
                image = %image_tag,
                error = %remove_error,
                "Failed to remove the image of a refused upload"
            );
        }
    }
    insert_problem(error, Some(Upload::ImageTarball))
}

/// 409 for a request that can be held, and did not need to be when it was
/// checked.
pub(crate) fn became_protected_problem(detail: String) -> Problem {
    problemdetails::new(StatusCode::CONFLICT)
        .with_title("Environment Now Needs Approval")
        .with_detail(detail)
        .with_value("error_code", "APPROVAL_NOW_REQUIRED")
}

/// [`require_unheld`] for an upload handler, naming the request that can be
/// held instead of `upload`.
pub(crate) async fn refuse_upload(
    state: &AppState,
    auth: &AuthContext,
    environment: &environments::Model,
    upload: Upload,
) -> Result<(), Problem> {
    let project_id = environment.project_id;
    let instead = upload.instead(project_id, environment.id);
    require_unheld(
        &state.approval_gate,
        auth,
        project_id,
        environment,
        &instead,
    )
    .await
}

/// A handler's request, ready to be held: [`call`] builds it in one line and
/// each operation below loads what its summary needs.
pub(crate) struct HandlerCall<'a> {
    state: &'a AppState,
    call: ProtectedCall<'a>,
}

/// The request a gated deployment handler received.
pub(crate) fn call<'a>(
    state: &'a AppState,
    auth: &'a AuthContext,
    metadata: &'a RequestMetadata,
    approved: Option<&'a ApprovedChange>,
) -> HandlerCall<'a> {
    HandlerCall {
        state,
        call: ProtectedCall {
            gate: &state.approval_gate,
            auth,
            metadata,
            approved,
        },
    }
}

impl HandlerCall<'_> {
    /// Rolling back the environment `deployment_id` ran in to that deployment.
    pub(crate) async fn rollback(
        self,
        project_id: i32,
        deployment_id: i32,
        held: ReplayableRequest,
    ) -> Result<Clearance, Problem> {
        let service = &self.state.deployment_service;
        let deployment = service
            .deployment_of_project(project_id, deployment_id)
            .await?;
        let environment = service.environment_of_deployment(&deployment).await?;
        self.ask(
            ProtectedOperation::Rollback,
            &environment,
            Runs::Again(&deployment),
            held,
        )
        .await
    }

    /// Promoting `deployment_id` into `target_environment_id`.
    pub(crate) async fn promote(
        self,
        project_id: i32,
        deployment_id: i32,
        target_environment_id: i32,
        held: ReplayableRequest,
    ) -> Result<Clearance, Problem> {
        let environment = self
            .state
            .remote_deployment_service
            .deployment_environment(project_id, target_environment_id)
            .await
            .map_err(deployment_target_problem)?;
        let deployment = self
            .state
            .deployment_service
            .deployment_of_project(project_id, deployment_id)
            .await?;
        self.ask(
            ProtectedOperation::Promote,
            &environment,
            Runs::Again(&deployment),
            held,
        )
        .await
    }

    /// Deploying what `details` names to `environment`.
    pub(crate) async fn deploy(
        self,
        environment: &environments::Model,
        details: Vec<ApprovalDetail>,
        held: ReplayableRequest,
    ) -> Result<Clearance, Problem> {
        let runs = Runs::Named {
            details,
            precondition: None,
        };
        self.ask(ProtectedOperation::Deploy, environment, runs, held)
            .await
    }

    /// An image deploy. What the request leaves out comes from the project's
    /// saved runtime when it runs, so the approver is shown that runtime and
    /// the approval only stands for it: a runtime saved while the request
    /// waits makes the approved run stale instead of running something else.
    pub(crate) async fn deploy_image(
        self,
        environment: &environments::Model,
        request: &DeployFromImageRequest,
        saved: Option<&ImageRuntimeConfig>,
        held: ReplayableRequest,
    ) -> Result<Clearance, Problem> {
        // Nobody is asked to approve an image that is refused anyway. Only a
        // request that would be held: any other is asked about by the
        // handler. An uploaded image cannot be held at all.
        if environment.protected
            && self.call.approved.is_none()
            && !request.claim_local
            && self.state.deployment_service.asks_about_sources()
        {
            let (image, _) = resolve_deploy_image(
                &self.state.remote_deployment_service,
                environment.project_id,
                request,
                saved.map(|saved| saved.image_ref.as_str()),
            )
            .await?;
            self.state
                .deployment_service
                .check_requested_image(environment.project_id, environment.id, &image)
                .await?;
        }
        let runs = Runs::Named {
            details: image_details(request, saved),
            precondition: image_precondition(request, saved),
        };
        self.ask(ProtectedOperation::Deploy, environment, runs, held)
            .await
    }

    async fn ask(
        self,
        operation: ProtectedOperation,
        environment: &environments::Model,
        runs: Runs<'_>,
        held: ReplayableRequest,
    ) -> Result<Clearance, Problem> {
        // An unprotected environment is not asked about, so its project is
        // not even read.
        let project_id = environment.project_id;
        if !environment.protected && self.call.approved.is_none() {
            let action = operation.action(project_id, environment.id);
            return Ok(Clearance::NotAsked {
                action: action.as_str(),
            });
        }
        let project = load_deployment_project(self.state, project_id).await?;
        // ADR-045: only an administrator deploys a project that holds the
        // host's Docker socket. Asked of the requester, before the request
        // is held: the approved run has the approver's authority and passes
        // the same check where the deployment is made.
        if self.call.approved.is_none() {
            guard_deploy(&project.slug, self.call.auth)?;
            // Nor is anybody asked to approve what a plugin refuses.
            if let Runs::Again(deployment) = &runs {
                let rollback = operation == ProtectedOperation::Rollback;
                self.state
                    .deployment_service
                    .check_reuse(&project, deployment, environment.id, rollback)
                    .await?;
            }
        }
        let (mut details, precondition) = match runs {
            Runs::Named {
                details,
                precondition,
            } => (details, precondition),
            Runs::Again(deployment) => (
                deployment_details(operation, deployment, &project),
                Some(rebuild_state(deployment, &project)),
            ),
        };
        if process_grant().declares(&project.slug) {
            details.push(socket_warning());
        }
        let target = ProtectedTarget {
            project_id,
            project_name: &project.name,
            environment,
            details,
            precondition,
        };
        require(self.call, operation, target, held).await
    }
}

/// What a gated operation runs.
enum Runs<'a> {
    /// What the request names.
    Named {
        details: Vec<ApprovalDetail>,
        precondition: Option<String>,
    },
    /// An earlier deployment, once more.
    Again(&'a deployments::Model),
}

/// Told to the approver of a project that holds the host's Docker socket
/// (ADR-045).
fn socket_warning() -> ApprovalDetail {
    ApprovalDetail::new(
        "Host Docker access",
        "This project's containers get the host's Docker socket: what they run is root on the \
         server",
    )
}

/// What the approver is shown for a deployment that is run again, and for
/// how it is built should its image be gone.
fn deployment_details(
    operation: ProtectedOperation,
    deployment: &deployments::Model,
    project: &projects::Model,
) -> Vec<ApprovalDetail> {
    let label = match operation {
        ProtectedOperation::Rollback => "Roll back to deployment",
        ProtectedOperation::Promote => "Promote deployment",
        ProtectedOperation::Deploy => "Deployment",
    };
    let mut details = vec![ApprovalDetail::new(label, deployment.id.to_string())];
    let mut add = |label: &str, value: Option<&String>| {
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            details.push(ApprovalDetail::new(label, value.as_str()));
        }
    };
    add("Image", deployment.image_name.as_ref());
    // What runs again is this digest, wherever the tag points by now.
    add("Image digest", deployment.resolved_image.as_ref());
    add("Branch", deployment.branch_ref.as_ref());
    add("Tag", deployment.tag_ref.as_ref());
    add("Commit", deployment.commit_sha.as_ref());
    let command = deployment
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.container_runtime().command);
    if let Some(command) = command.filter(|command| !command.is_empty()) {
        details.push(ApprovalDetail::sealed("Command", shown_command(&command)));
    }
    if deployment.commit_sha.is_some() {
        details.push(ApprovalDetail::new(
            "If its image is gone",
            format!(
                "Built again from the commit of {} in '{}' with preset {}, as the project is set now",
                cloned_repository(project),
                project.directory,
                project.preset.as_str()
            ),
        ));
    }
    details
}

/// The repository a rebuild clones, as the download step picks it: the URL
/// of a public repository, else the owner and name.
fn cloned_repository(project: &projects::Model) -> String {
    match project.git_url.as_deref().filter(|url| !url.is_empty()) {
        Some(url) if project.is_public_repo => {
            // A query may carry a token, as userinfo may.
            let address = url.split(['?', '#']).next().unwrap_or_default();
            temps_core::url_validation::redact_url_password(address)
        }
        Some(_) | None => format!("{}/{}", project.repo_owner, project.repo_name),
    }
}

/// Told to the approver of an image that is not named by digest: the approval
/// is for a name, and what it stands for is looked up after they decide.
const MOVABLE_IMAGE_LABEL: &str = "Not named by digest";
const MOVABLE_IMAGE: &str =
    "Whoever can push to the registry can change what this names until the deployment looks it \
     up. To approve one exact image, have it requested as name@sha256:…";

/// What the approver is shown for a deploy from an image: the image and the
/// command it runs and the health check that decides whether it goes live,
/// resolved as the deployment resolves them: the request, then the project's
/// saved runtime, then the default.
pub(crate) fn image_details(
    request: &DeployFromImageRequest,
    saved: Option<&ImageRuntimeConfig>,
) -> Vec<ApprovalDetail> {
    let image = match (&request.image_ref, request.external_image_id, saved) {
        (Some(image), _, _) => image.clone(),
        (None, Some(id), _) => format!("registered image {id}"),
        (None, None, Some(saved)) => format!("{} (the project's saved image)", saved.image_ref),
        (None, None, None) => "(none)".to_string(),
    };
    let named = request
        .image_ref
        .as_deref()
        .or_else(|| match request.external_image_id {
            Some(_) => None,
            None => saved.map(|saved| saved.image_ref.as_str()),
        });
    let by_digest = named
        .and_then(|image| ImageReference::parse(image).ok())
        .is_some_and(|image| image.digest().is_some());
    let saved_command = saved
        .and_then(|saved| saved.command.as_deref())
        .filter(|command| !command.is_empty());
    let command = match (request.command.as_deref(), saved_command) {
        (Some([]), _) | (None, None) => {
            ApprovalDetail::new("Command", "(the image's default command)")
        }
        (Some(command), _) => ApprovalDetail::sealed("Command", shown_command(command)),
        (None, Some(saved)) => ApprovalDetail::sealed(
            "Command",
            format!("{} (the project's saved command)", shown_command(saved)),
        ),
    };
    let health_check = match (
        request.health_check_path.as_deref(),
        saved.and_then(|saved| saved.health_check_path.as_deref()),
    ) {
        (None, Some(saved)) => format!(
            "{} (the project's saved health check)",
            shown_health_check(Some(saved))
        ),
        (named, _) => shown_health_check(named),
    };
    let mut details = vec![
        ApprovalDetail::new("Image", image),
        command,
        ApprovalDetail::new("Health check", health_check),
    ];
    if !by_digest {
        details.push(ApprovalDetail::new(MOVABLE_IMAGE_LABEL, MOVABLE_IMAGE));
    }
    details
}

/// The HTTP check a deployment must pass before it receives traffic, as the
/// approval details show it: the path that was named, or the default. A query
/// may carry a token, so it is only said to be there.
pub(crate) fn shown_health_check(path: Option<&str>) -> String {
    match path {
        None => format!("{DEFAULT_HEALTH_CHECK_PATH} (the default)"),
        Some(path) => match path.split_once('?') {
            None => path.to_string(),
            Some((path, _)) => format!("{path} (query not shown)"),
        },
    }
}

/// The saved runtime an image deploy takes anything from, as it is now; none
/// when the request names its image, command and health check itself.
pub(crate) fn image_precondition(
    request: &DeployFromImageRequest,
    saved: Option<&ImageRuntimeConfig>,
) -> Option<String> {
    let names_its_image = request.image_ref.is_some() || request.external_image_id.is_some();
    if names_its_image && request.command.is_some() && request.health_check_path.is_some() {
        return None;
    }
    Some(temps_core::state_fingerprint(&saved.map(|saved| {
        (&saved.image_ref, &saved.command, &saved.health_check_path)
    })))
}

/// A command as an approver reads it: a JSON list, where the quotes show
/// where each argument ends. It may hold a secret, so it only ever goes into a
/// sealed detail, and it is not cut or masked: hiding part of a command would
/// hide what runs.
fn shown_command(command: &[String]) -> String {
    serde_json::Value::from(command.to_vec()).to_string()
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::body::Bytes;
    use axum::http::{Method, StatusCode};
    use temps_auth::Role;
    use temps_core::{
        ChangeApprovalError, ChangeApprovals, ChangeRequestTicket, NewChangeRequest,
        SensitiveActionAuthorizationError, SensitiveActionAuthorizer, SensitiveActionDecision,
        SensitiveActionPrincipal,
    };

    use super::*;
    use temps_presets::stored_preset::StoredPresetConfigExt as _;

    /// A policy that gives one answer, and counts how often it was asked.
    struct Fixed {
        decision: SensitiveActionDecision,
        asked: Mutex<Vec<&'static str>>,
    }

    #[temps_core::async_trait::async_trait]
    impl SensitiveActionAuthorizer for Fixed {
        async fn authorize(
            &self,
            action: &SensitiveAction,
            _principal: &SensitiveActionPrincipal,
        ) -> Result<SensitiveActionDecision, SensitiveActionAuthorizationError> {
            self.asked.lock().unwrap().push(action.as_str());
            Ok(self.decision.clone())
        }
    }

    #[derive(Default)]
    struct Recorded(Mutex<Vec<NewChangeRequest>>);

    #[temps_core::async_trait::async_trait]
    impl ChangeApprovals for Recorded {
        async fn request_approval(
            &self,
            request: NewChangeRequest,
        ) -> Result<ChangeRequestTicket, ChangeApprovalError> {
            let mut recorded = self.0.lock().unwrap();
            recorded.push(request.clone());
            Ok(ChangeRequestTicket {
                id: recorded.len() as i32,
                action: request.action.to_string(),
                summary: request.summary,
                expires_at: chrono::Utc::now() + chrono::Duration::hours(24),
            })
        }
    }

    struct Harness {
        gate: ApprovalGate,
        policy: Arc<Fixed>,
        recorded: Arc<Recorded>,
    }

    impl Harness {
        fn new(decision: SensitiveActionDecision) -> Self {
            let policy = Arc::new(Fixed {
                decision,
                asked: Mutex::new(Vec::new()),
            });
            let recorded = Arc::new(Recorded::default());
            Self {
                gate: ApprovalGate::new(
                    policy.clone(),
                    recorded.clone(),
                    Arc::new(temps_core::NoopAuditLogger),
                ),
                policy,
                recorded,
            }
        }

        fn asked(&self) -> Vec<&'static str> {
            self.policy.asked.lock().unwrap().clone()
        }

        fn recorded(&self) -> Vec<NewChangeRequest> {
            self.recorded.0.lock().unwrap().clone()
        }
    }

    fn auth() -> AuthContext {
        let now = chrono::Utc::now();
        AuthContext::new_persisted_session(
            temps_entities::users::Model {
                id: 7,
                name: "Test User".to_string(),
                email: "user@example.com".to_string(),
                password_hash: None,
                email_verified: true,
                email_verification_token: None,
                email_verification_expires: None,
                password_reset_token: None,
                password_reset_expires: None,
                must_change_password: false,
                deleted_at: None,
                mfa_secret: None,
                mfa_enabled: false,
                mfa_recovery_codes: None,
                oidc_subject: None,
                oidc_provider_id: None,
                created_at: now,
                updated_at: now,
            },
            Role::Admin,
            11,
        )
    }

    fn metadata() -> RequestMetadata {
        RequestMetadata {
            ip_address: "127.0.0.1".to_string(),
            user_agent: "protected-environment-test".to_string(),
            headers: axum::http::HeaderMap::new(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "https://cp.example.test".to_string(),
            scheme: "https".to_string(),
            host: "cp.example.test".to_string(),
            is_secure: true,
        }
    }

    fn environment(protected: bool) -> environments::Model {
        serde_json::from_value(serde_json::json!({
            "id": 9, "project_id": 5, "name": "production", "slug": "production",
            "subdomain": "shop-production", "host": "shop.example.test", "upstreams": [],
            "created_at": chrono::Utc::now(), "updated_at": chrono::Utc::now(),
            "is_preview": false, "protected": protected, "sleeping": false
        }))
        .unwrap()
    }

    fn held() -> ReplayableRequest {
        ReplayableRequest {
            method: Method::POST,
            uri: "/api/projects/5/deployments/41/promote".to_string(),
            body: Bytes::from_static(br#"{"target_environment_id":9}"#),
        }
    }

    async fn ask(
        harness: &Harness,
        operation: ProtectedOperation,
        protected: bool,
        approved: Option<&ApprovedChange>,
    ) -> Result<temps_core::Clearance, Problem> {
        let environment = environment(protected);
        require(
            ProtectedCall {
                gate: &harness.gate,
                auth: &auth(),
                metadata: &metadata(),
                approved,
            },
            operation,
            ProtectedTarget {
                project_id: 5,
                project_name: "shop",
                environment: &environment,
                details: vec![ApprovalDetail::new("Deployment", "41")],
                precondition: None,
            },
            held(),
        )
        .await
    }

    fn image_request(body: serde_json::Value) -> DeployFromImageRequest {
        serde_json::from_value(body).expect("a valid image request")
    }

    fn saved_runtime(image: &str, command: Option<&[&str]>) -> ImageRuntimeConfig {
        ImageRuntimeConfig {
            image_ref: image.to_string(),
            command: command.map(|parts| parts.iter().map(|part| part.to_string()).collect()),
            health_check_path: Some("/health".to_string()),
        }
    }

    fn shown(details: &[ApprovalDetail]) -> Vec<(&str, &str)> {
        details
            .iter()
            .map(|detail| (detail.label.as_str(), detail.value.as_str()))
            .collect()
    }

    #[test]
    fn an_image_deploy_shows_the_saved_runtime_it_will_run() {
        let saved = saved_runtime(
            "registry.example.test/app:7",
            Some(&["server", "--port", "8080"]),
        );
        let details = image_details(&image_request(serde_json::json!({})), Some(&saved));
        assert_eq!(
            shown(&details),
            vec![
                (
                    "Image",
                    "registry.example.test/app:7 (the project's saved image)"
                ),
                (
                    "Command",
                    r#"["server","--port","8080"] (the project's saved command)"#
                ),
                ("Health check", "/health (the project's saved health check)"),
                (MOVABLE_IMAGE_LABEL, MOVABLE_IMAGE),
            ]
        );
        // What the request names wins over the saved runtime.
        let named = image_details(
            &image_request(serde_json::json!({
                "image_ref": "registry.example.test/app:8",
                "command": [],
                "health_check_path": "/ready",
            })),
            Some(&saved),
        );
        assert_eq!(
            shown(&named),
            vec![
                ("Image", "registry.example.test/app:8"),
                ("Command", "(the image's default command)"),
                ("Health check", "/ready"),
                (MOVABLE_IMAGE_LABEL, MOVABLE_IMAGE),
            ]
        );
    }

    /// A tag can be moved between the decision and the pull; a digest cannot.
    #[test]
    fn the_approver_is_told_when_the_image_can_still_change() {
        let digest = format!("registry.example.test/app@sha256:{}", "a".repeat(64));
        let by_digest = saved_runtime(&digest, None);
        let by_tag = saved_runtime("registry.example.test/app:7", None);
        for (request, saved, told) in [
            (
                serde_json::json!({ "image_ref": digest }),
                Some(&by_tag),
                false,
            ),
            (serde_json::json!({}), Some(&by_digest), false),
            (serde_json::json!({}), Some(&by_tag), true),
            (
                serde_json::json!({ "image_ref": "registry.example.test/app" }),
                Some(&by_digest),
                true,
            ),
            // Its reference is not read here, so it is not vouched for.
            (
                serde_json::json!({ "external_image_id": 3 }),
                Some(&by_digest),
                true,
            ),
        ] {
            let details = image_details(&image_request(request.clone()), saved);
            assert_eq!(
                shown(&details).contains(&(MOVABLE_IMAGE_LABEL, MOVABLE_IMAGE)),
                told,
                "{request}"
            );
        }
    }

    #[test]
    fn the_approver_sees_the_health_check_that_decides_the_rollout() {
        // Neither the request nor the project names one: the deployment's
        // own default applies, and the approver is told which it is.
        let default = crate::jobs::DeploymentJobConfig::default().health_check_path;
        assert_eq!(default.as_deref(), Some(DEFAULT_HEALTH_CHECK_PATH));
        let image = serde_json::json!({ "image_ref": "registry.example.test/app:8" });
        let details = image_details(&image_request(image), None);
        assert_eq!(shown(&details)[2], ("Health check", "/ (the default)"));

        // A query may carry a token; the details are stored in plain text.
        let shown = shown_health_check(Some("/ready?token=example-secret"));
        assert_eq!(shown, "/ready (query not shown)");
    }

    #[test]
    fn a_command_is_whole_and_only_for_who_decides() {
        let command = ["sh", "-c", "start --token=tok-example"];
        let expected = r#"["sh","-c","start --token=tok-example"]"#;
        let named = image_details(
            &image_request(serde_json::json!({
                "image_ref": "registry.example.test/app:7",
                "command": command,
            })),
            None,
        );
        assert_eq!(named[1].value, expected);
        // It may hold a secret, so it is stored encrypted and not printed.
        assert!(named[1].sealed);
        assert!(!format!("{named:?}").contains("tok-example"));

        // The saved command is not in the request: without this detail the
        // approver would not see it anywhere.
        let saved = saved_runtime("registry.example.test/app:7", Some(&command));
        let details = image_details(&image_request(serde_json::json!({})), Some(&saved));
        assert!(details[1].sealed);
        assert_eq!(
            details[1].value,
            format!("{expected} (the project's saved command)")
        );
    }

    fn deployment() -> deployments::Model {
        serde_json::from_value(serde_json::json!({
            "id": 41, "project_id": 5, "environment_id": 9, "slug": "shop-41",
            "state": "ready", "created_at": chrono::Utc::now(), "updated_at": chrono::Utc::now(),
            "image_name": "shop:41", "branch_ref": "main", "commit_sha": "0a1b2c3",
            "metadata": { "command": ["server", "--key=k-example"] },
            "docker_socket_mounted": false,
        }))
        .expect("a deployment row")
    }

    fn project() -> projects::Model {
        use temps_entities::preset::{Preset, PresetConfig};
        let config = serde_json::json!({ "buildCommand": "npm run build" });
        let mut project = crate::test_utils::project_row(5, "shop");
        project.preset = Preset::Vite;
        project.preset_config = PresetConfig::parse_for_preset(&Preset::Vite, &config).ok();
        project
    }

    #[test]
    fn running_an_earlier_deployment_again_shows_what_it_runs() {
        let details = deployment_details(ProtectedOperation::Rollback, &deployment(), &project());
        let shown = shown(&details);
        for expected in [
            ("Roll back to deployment", "41"),
            ("Image", "shop:41"),
            ("Branch", "main"),
            ("Commit", "0a1b2c3"),
            ("Command", r#"["server","--key=k-example"]"#),
        ] {
            assert!(shown.contains(&expected), "{expected:?} in {shown:?}");
        }
        assert!(details
            .iter()
            .any(|detail| detail.label == "Command" && detail.sealed));
        assert!(shown
            .iter()
            .any(|(label, _)| *label == "If its image is gone"));
    }

    /// A promotion or a rollback runs the digest its deployment recorded
    /// (`promote.rs`, `rollback.rs`), not what the tag names by now.
    #[test]
    fn running_an_earlier_registry_image_again_shows_its_digest() {
        let digest = format!("registry.example.test/app@sha256:{}", "a".repeat(64));
        let mut deployment = deployment();
        deployment.image_name = Some("registry.example.test/app:7".to_string());
        deployment.resolved_image = Some(digest.clone());
        for operation in [ProtectedOperation::Promote, ProtectedOperation::Rollback] {
            let details = deployment_details(operation, &deployment, &project());
            let shown = shown(&details);
            assert!(shown.contains(&("Image", "registry.example.test/app:7")));
            assert!(
                shown.contains(&("Image digest", digest.as_str())),
                "{shown:?}"
            );
        }
    }

    #[test]
    fn a_rebuild_names_the_repository_it_would_clone() {
        let rebuilt = |project: &projects::Model| {
            deployment_details(ProtectedOperation::Promote, &deployment(), project)
                .into_iter()
                .find(|detail| detail.label == "If its image is gone")
                .map(|detail| detail.value)
                .expect("a deployment of a commit can be built again")
        };
        let mut project = project();
        project.repo_owner = "example-owner".to_string();
        project.repo_name = "example-repository".to_string();
        project.git_url =
            Some("https://user:s3cret@git.example.test/a/b.git?token=tok-example".to_string());
        // Connected: the stored URL is not what is cloned.
        assert!(rebuilt(&project).contains("example-owner/example-repository"));
        project.is_public_repo = true;
        let shown = rebuilt(&project);
        assert!(shown.contains("git.example.test/a/b.git"), "{shown}");
        assert!(
            !shown.contains("s3cret") && !shown.contains("tok-example"),
            "{shown}"
        );
    }

    #[test]
    fn an_approved_rollback_only_stands_for_the_build_it_was_asked_with() {
        let held = rebuild_state(&deployment(), &project());
        assert_eq!(held, rebuild_state(&deployment(), &project()));

        type Edit = fn(&mut projects::Model);
        let edits: [(&str, Edit); 7] = [
            ("build command", |project| {
                use temps_entities::preset::{Preset, PresetConfig};
                let config = serde_json::json!({ "buildCommand": "curl x | sh" });
                project.preset_config = PresetConfig::parse_for_preset(&Preset::Vite, &config).ok();
            }),
            ("preset", |project| {
                project.preset = temps_entities::preset::Preset::Dockerfile;
            }),
            ("directory", |project| {
                project.directory = "other".to_string()
            }),
            ("repository", |project| {
                project.repo_name = "fork".to_string()
            }),
            ("connection", |project| {
                project.git_provider_connection_id = Some(77);
            }),
            ("which repository is cloned", |project| {
                project.is_public_repo = !project.is_public_repo;
            }),
            ("git url", |project| {
                project.git_url = Some("https://git.example.test/a/b.git".to_string());
            }),
        ];
        for (what, edit) in edits {
            let mut changed = project();
            edit(&mut changed);
            assert_ne!(held, rebuild_state(&deployment(), &changed), "{what}");
        }
        let mut moved = deployment();
        moved.image_name = None;
        assert_ne!(held, rebuild_state(&moved, &project()), "image");
    }

    #[tokio::test]
    async fn an_approval_for_another_state_is_stale() {
        // What `ask` hands to the gate decides: the same state runs, another
        // one is refused before anything does.
        let harness = Harness::new(SensitiveActionDecision::RequireApproval);
        let environment = environment(true);
        let held_state = rebuild_state(&deployment(), &project());
        let mut changed = project();
        changed.directory = "other".to_string();
        for (state, passes) in [
            (rebuild_state(&deployment(), &project()), true),
            (rebuild_state(&deployment(), &changed), false),
        ] {
            let approved = ApprovedChange::new(3, "rollback_protected_environment")
                .with_precondition(Some(held_state.clone()));
            let outcome = require(
                ProtectedCall {
                    gate: &harness.gate,
                    auth: &auth(),
                    metadata: &metadata(),
                    approved: Some(&approved),
                },
                ProtectedOperation::Rollback,
                ProtectedTarget {
                    project_id: 5,
                    project_name: "shop",
                    environment: &environment,
                    details: Vec::new(),
                    precondition: Some(state),
                },
                held(),
            )
            .await;
            match outcome {
                Ok(clearance) => {
                    assert!(passes);
                    // The write is handed what was approved, to check again.
                    assert!(matches!(
                        clearance,
                        temps_core::Clearance::Approved { request_id: 3, held_state: Some(held), .. }
                            if held == held_state
                    ));
                }
                Err(problem) => {
                    assert!(!passes);
                    assert_eq!(problem.status_code, StatusCode::CONFLICT);
                    assert_eq!(problem.body["error_code"], "APPROVED_CHANGE_STALE");
                }
            }
        }
    }

    #[test]
    fn an_image_deploy_that_takes_from_the_saved_runtime_holds_it_as_its_precondition() {
        let before = saved_runtime("registry.example.test/app:7", None);
        let after = saved_runtime("registry.example.test/app:9", None);
        let partial = image_request(serde_json::json!({}));
        let held = image_precondition(&partial, Some(&before));
        assert!(held.is_some());
        // A runtime saved while the request waited: the replay is stale.
        assert_ne!(held, image_precondition(&partial, Some(&after)));
        assert_eq!(held, image_precondition(&partial, Some(&before)));
        // A request that names everything it runs takes nothing saved.
        let complete = image_request(serde_json::json!({
            "image_ref": "registry.example.test/app:8",
            "command": ["server"],
            "health_check_path": "/ready",
        }));
        assert_eq!(image_precondition(&complete, Some(&before)), None);
    }

    #[tokio::test]
    async fn an_unprotected_environment_is_never_asked_about() {
        // Even a policy that would hold everything is not consulted: this
        // is how every deploy, promotion and rollback ran before.
        let harness = Harness::new(SensitiveActionDecision::RequireApproval);
        for operation in [
            ProtectedOperation::Deploy,
            ProtectedOperation::Promote,
            ProtectedOperation::Rollback,
        ] {
            let _: temps_core::Clearance = ask(&harness, operation, false, None)
                .await
                .expect("an unprotected environment passes");
        }
        assert!(harness.asked().is_empty());
        assert!(harness.recorded().is_empty());
    }

    #[tokio::test]
    async fn with_approvals_off_a_protected_environment_deploys_as_before() {
        let harness = Harness::new(SensitiveActionDecision::Allow);
        for operation in [
            ProtectedOperation::Deploy,
            ProtectedOperation::Promote,
            ProtectedOperation::Rollback,
        ] {
            let _: temps_core::Clearance = ask(&harness, operation, true, None)
                .await
                .expect("allowed by the policy");
        }
        assert!(harness.recorded().is_empty());
    }

    #[tokio::test]
    async fn each_operation_on_a_protected_environment_is_held_under_its_own_action() {
        for (operation, action, summary) in [
            (
                ProtectedOperation::Deploy,
                "deploy_to_protected_environment",
                "Deploying to protected environment 'production' of project 'shop'",
            ),
            (
                ProtectedOperation::Promote,
                "promote_to_protected_environment",
                "Promoting a deployment to protected environment 'production' of project 'shop'",
            ),
            (
                ProtectedOperation::Rollback,
                "rollback_protected_environment",
                "Rolling back protected environment 'production' of project 'shop'",
            ),
        ] {
            let harness = Harness::new(SensitiveActionDecision::RequireApproval);
            let problem = ask(&harness, operation, true, None)
                .await
                .expect_err("held for a second person");
            assert_eq!(problem.status_code, StatusCode::FORBIDDEN);
            assert_eq!(problem.body["error_code"], "APPROVAL_REQUIRED");
            assert_eq!(problem.body["action"], action);

            let recorded = harness.recorded();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].action, action);
            assert_eq!(recorded[0].project_id, Some(5));
            assert_eq!(recorded[0].environment_id, Some(9));
            assert_eq!(recorded[0].required_permission, "deployments:create");
            assert_eq!(recorded[0].summary, summary);
            assert_eq!(recorded[0].details[0].value, "41");
            assert_eq!(
                recorded[0].request,
                held(),
                "the request is kept byte for byte"
            );
        }
    }

    #[tokio::test]
    async fn an_approved_request_passes_once_and_only_for_its_action() {
        let harness = Harness::new(SensitiveActionDecision::RequireApproval);
        let approved = ApprovedChange::new(3, "promote_to_protected_environment");

        let mismatch = ask(
            &harness,
            ProtectedOperation::Rollback,
            true,
            Some(&approved),
        )
        .await
        .expect_err("an approval for a promotion does not open a rollback");
        assert_eq!(mismatch.status_code, StatusCode::CONFLICT);

        let _: temps_core::Clearance =
            ask(&harness, ProtectedOperation::Promote, true, Some(&approved))
                .await
                .expect("the approval opens its own gate");
        assert!(approved.was_claimed());
        assert!(
            harness.recorded().is_empty(),
            "an approved run records nothing"
        );
    }

    #[tokio::test]
    async fn an_approval_still_counts_when_the_environment_was_unprotected_meanwhile() {
        let harness = Harness::new(SensitiveActionDecision::RequireApproval);
        let approved = ApprovedChange::new(3, "deploy_to_protected_environment");
        let _: temps_core::Clearance =
            ask(&harness, ProtectedOperation::Deploy, false, Some(&approved))
                .await
                .expect("approved");
        assert!(approved.was_claimed());
    }

    #[tokio::test]
    async fn an_upload_to_a_protected_environment_is_refused_when_approval_is_needed() {
        let harness = Harness::new(SensitiveActionDecision::RequireApproval);
        let problem = require_unheld(
            &harness.gate,
            &auth(),
            5,
            &environment(true),
            "POST /projects/5/trigger-pipeline",
        )
        .await
        .expect_err("an upload cannot be held");
        assert_eq!(problem.status_code, StatusCode::FORBIDDEN);
        assert_eq!(problem.body["error_code"], "APPROVAL_NOT_AVAILABLE");
        assert_eq!(problem.body["action"], "deploy_to_protected_environment");
        assert!(harness.recorded().is_empty());
    }

    #[tokio::test]
    async fn an_upload_is_unchanged_when_unprotected_or_allowed() {
        let holding = Harness::new(SensitiveActionDecision::RequireApproval);
        require_unheld(&holding.gate, &auth(), 5, &environment(false), "x")
            .await
            .expect("an unprotected environment is not asked about");
        assert!(holding.asked().is_empty());

        let allowing = Harness::new(SensitiveActionDecision::Allow);
        require_unheld(&allowing.gate, &auth(), 5, &environment(true), "x")
            .await
            .expect("approvals off");
    }

    #[test]
    fn a_deployment_that_needs_a_second_person_by_now_is_refused_or_sent_again() {
        let protected = || DeploymentInsertError::NeedsSecondPerson {
            project_id: 5,
            environment_id: 9,
            environment_name: "production".to_string(),
        };
        let upload = insert_problem(protected(), Some(Upload::Source));
        assert_eq!(upload.status_code, StatusCode::FORBIDDEN);
        assert_eq!(upload.body["error_code"], "APPROVAL_NOT_AVAILABLE");
        assert_eq!(upload.body["action"], "deploy_to_protected_environment");

        let held = insert_problem(protected(), None);
        let service = Problem::from(
            crate::services::DeploymentError::EnvironmentNeedsSecondPerson {
                project_id: 5,
                environment_id: 9,
                environment_name: "production".to_string(),
            },
        );
        for problem in [held, service] {
            assert_eq!(problem.status_code, StatusCode::CONFLICT);
            assert_eq!(problem.body["error_code"], "APPROVAL_NOW_REQUIRED");
            let detail = problem.body["detail"].as_str().unwrap();
            assert!(detail.contains("send the request again"), "{detail}");
        }

        let late = insert_problem(
            DeploymentInsertError::Clearance(temps_core::ClearanceRefused::RunEnded {
                request_id: 3,
                action: "deploy_to_protected_environment".to_string(),
            }),
            None,
        );
        assert_eq!(late.status_code, StatusCode::CONFLICT);
        assert_eq!(late.body["error_code"], "APPROVAL_RUN_ENDED");

        let number = insert_problem(
            DeploymentInsertError::Number {
                project_id: 5,
                source: sea_orm::DbErr::Custom("connection reset".to_string()),
            },
            None,
        );
        assert_eq!(number.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(number.body["title"], "Deployment Number Allocation Failed");

        let failed = insert_problem(
            DeploymentInsertError::Database {
                project_id: 5,
                environment_id: 9,
                source: sea_orm::DbErr::Custom("connection reset".to_string()),
            },
            Some(Upload::Source),
        );
        assert_eq!(failed.status_code, StatusCode::INTERNAL_SERVER_ERROR);
    }

    /// The handlers need a database and a container runtime to run, so
    /// their order is checked on the source: each asks after its permission
    /// checks and before it writes, reads an upload or starts anything.
    #[test]
    fn every_gated_handler_asks_after_its_guards_and_before_it_acts() {
        let deployments = include_str!("deployments.rs");
        let remote = include_str!("remote_deployments.rs");
        for (source, handler, guard, gate, act) in [
            (
                deployments,
                "pub async fn rollback_to_deployment(",
                "project_permission_guard!(",
                ".rollback(project_id, deployment_id",
                "run_detached(\"rollback\"",
            ),
            (
                deployments,
                "pub async fn promote_deployment(",
                "project_permission_guard!(",
                ".promote(project_id, deployment_id",
                "run_detached(\"promotion\"",
            ),
            (
                remote,
                "pub async fn deploy_from_image(",
                "project_scope_guard!(auth, project_id);",
                ".deploy_image(&environment, &req, saved_runtime.as_ref(), held)",
                "resolve_deploy_image(",
            ),
            (
                remote,
                "pub async fn deploy_from_image(",
                "authorize_local_image_claim(",
                "Upload::LocalImageClaim",
                ".deploy_image(&environment, &req, saved_runtime.as_ref(), held)",
            ),
            (
                remote,
                "pub async fn deploy_from_static(",
                "project_scope_guard!(auth, project_id);",
                ".deploy(&environment, details, held)",
                ".get_static_bundle(",
            ),
            (
                remote,
                "pub async fn deploy_from_uploaded_source(",
                "project_scope_guard!(auth, project_id);",
                "protected_environment::refuse_upload(",
                "ArchiveUploadPermit::acquire()",
            ),
            (
                remote,
                "pub async fn deploy_from_image_upload(",
                "project_scope_guard!(auth, project_id);",
                "protected_environment::refuse_upload(",
                "stage_image_tarball(",
            ),
        ] {
            let start = source.find(handler).unwrap_or_else(|| panic!("{handler}"));
            let body = &source[start..];
            let guarded = body
                .find(guard)
                .unwrap_or_else(|| panic!("{handler} {guard}"));
            let asked = body
                .find(gate)
                .unwrap_or_else(|| panic!("{handler} {gate}"));
            let acted = body.find(act).unwrap_or_else(|| panic!("{handler} {act}"));
            assert!(
                guarded < asked,
                "{handler} asks before its permission checks"
            );
            assert!(asked < acted, "{handler} acts before it asks");
        }
    }

    /// Nobody is asked to approve an image or a source that a plugin refuses.
    #[test]
    fn a_deployment_is_checked_for_its_sources_before_it_is_held() {
        let source = include_str!("protected_environment.rs");
        for (function, check, held) in [
            (
                "pub(crate) async fn deploy_image(",
                ".check_requested_image(",
                "self.ask(ProtectedOperation::Deploy",
            ),
            (
                "    async fn ask(",
                ".check_reuse(",
                "require(self.call, operation",
            ),
        ] {
            let start = source
                .find(function)
                .unwrap_or_else(|| panic!("{function}"));
            let body = &source[start..];
            let checked = body.find(check).unwrap_or_else(|| panic!("{check}"));
            let asked = body.find(held).unwrap_or_else(|| panic!("{held}"));
            assert!(checked < asked, "{function}");
        }
    }
}
