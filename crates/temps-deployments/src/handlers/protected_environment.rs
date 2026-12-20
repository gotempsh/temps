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

use temps_auth::{ApprovalGate, ApprovalSubmission, AuthContext, Permission};
use temps_core::problemdetails::Problem;
use temps_core::{
    ApprovalDetail, ApprovedChange, ReplayableRequest, RequestMetadata, SensitiveAction,
};
use temps_entities::environments;
use temps_entities::preset::ImageRuntimeConfig;

use super::remote_deployments::{
    deployment_target_problem, load_deployment_project, DeployFromImageRequest,
};
use super::types::AppState;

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
/// policy wants one. An unprotected environment passes without asking.
///
/// A request that comes back approved is let through even if the
/// environment stopped being protected in between: the approval names this
/// action and is used once either way.
pub(crate) async fn require(
    call: ProtectedCall<'_>,
    operation: ProtectedOperation,
    target: ProtectedTarget<'_>,
    held: ReplayableRequest,
) -> Result<(), Problem> {
    if !target.environment.protected && call.approved.is_none() {
        return Ok(());
    }
    let environment_id = target.environment.id;
    call.gate
        .require(
            call.auth,
            call.metadata,
            call.approved,
            operation.action(target.project_id, environment_id),
            || ApprovalSubmission {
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
                // A deployment adds to the environment; it overwrites no
                // settings, so a later change does not make it stale. What
                // it takes from outside the request (an image deploy's saved
                // runtime) is the precondition, when it takes anything.
                precondition: target.precondition,
            },
        )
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

/// [`require_unheld`] for an upload handler, naming the request that can be
/// held instead of `upload`.
pub(crate) async fn refuse_upload(
    state: &AppState,
    auth: &AuthContext,
    environment: &environments::Model,
    upload: Upload,
) -> Result<(), Problem> {
    let (project_id, environment_id) = (environment.project_id, environment.id);
    let instead = match upload {
        Upload::Source => format!(
            "Deploy the project's repository with POST /projects/{project_id}/trigger-pipeline, \
             or a pushed image with POST /projects/{project_id}/environments/{environment_id}/deploy/image"
        ),
        Upload::ImageTarball | Upload::LocalImageClaim => format!(
            "Push the image to a registry and deploy it with \
             POST /projects/{project_id}/environments/{environment_id}/deploy/image"
        ),
    };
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
    ) -> Result<(), Problem> {
        let environment = self
            .state
            .deployment_service
            .environment_of_deployment(project_id, deployment_id)
            .await?;
        let details = vec![ApprovalDetail::new(
            "Roll back to deployment",
            deployment_id.to_string(),
        )];
        self.ask(
            ProtectedOperation::Rollback,
            project_id,
            &environment,
            details,
            None,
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
    ) -> Result<(), Problem> {
        let environment = self
            .state
            .remote_deployment_service
            .deployment_environment(project_id, target_environment_id)
            .await
            .map_err(deployment_target_problem)?;
        let details = vec![ApprovalDetail::new(
            "Promote deployment",
            deployment_id.to_string(),
        )];
        self.ask(
            ProtectedOperation::Promote,
            project_id,
            &environment,
            details,
            None,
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
    ) -> Result<(), Problem> {
        let project_id = environment.project_id;
        self.ask(
            ProtectedOperation::Deploy,
            project_id,
            environment,
            details,
            None,
            held,
        )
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
    ) -> Result<(), Problem> {
        let project_id = environment.project_id;
        self.ask(
            ProtectedOperation::Deploy,
            project_id,
            environment,
            image_details(request, saved),
            image_precondition(request, saved),
            held,
        )
        .await
    }

    async fn ask(
        self,
        operation: ProtectedOperation,
        project_id: i32,
        environment: &environments::Model,
        details: Vec<ApprovalDetail>,
        precondition: Option<String>,
        held: ReplayableRequest,
    ) -> Result<(), Problem> {
        // An unprotected environment is not asked about, so its project is
        // not even read.
        if !environment.protected && self.call.approved.is_none() {
            return Ok(());
        }
        let project = load_deployment_project(self.state, project_id).await?;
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

/// What the approver is shown for a deploy from an image: the image and the
/// command it runs, resolved from the project's saved runtime where the
/// request leaves them out.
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
    let saved_command = saved
        .and_then(|saved| saved.command.as_deref())
        .filter(|command| !command.is_empty());
    let command = match (request.command.as_deref(), saved_command) {
        (Some([]), _) | (None, None) => "(the image's default command)".to_string(),
        (Some(command), _) => shown_command(command),
        (None, Some(saved)) => format!("{} (the project's saved command)", shown_command(saved)),
    };
    vec![
        ApprovalDetail::new("Image", image),
        ApprovalDetail::new("Command", command),
    ]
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

/// A command as the approval details show it. Details are stored and listed
/// apart from the encrypted request, so they never carry a value a command
/// line may hold. Nothing tells a flag name from a value without knowing the
/// program's syntax (`--secret-value`, `-pS3cret=x`, anything after `--`),
/// so no argument is shown, only how many there are. The program is named
/// when the first element is an absolute path; otherwise it may itself be an
/// argument to the image's own entrypoint (`["--password=..."]`).
fn shown_command(command: &[String]) -> String {
    let Some(first) = command.first() else {
        return "(the image's default command)".to_string();
    };
    let (program, arguments) = if first.starts_with('/') {
        (Some(first.as_str()), command.len() - 1)
    } else {
        (None, command.len())
    };
    let counted = match arguments {
        0 => String::new(),
        1 => "1 argument (not shown)".to_string(),
        n => format!("{n} arguments (not shown)"),
    };
    match (program, counted.is_empty()) {
        (Some(program), true) => program.to_string(),
        (Some(program), false) => format!("{program} with {counted}"),
        (None, _) => counted,
    }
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
    ) -> Result<(), Problem> {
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
                    "3 arguments (not shown) (the project's saved command)"
                ),
            ]
        );
        // What the request names wins over the saved runtime.
        let named = image_details(
            &image_request(serde_json::json!({
                "image_ref": "registry.example.test/app:8",
                "command": [],
            })),
            Some(&saved),
        );
        assert_eq!(
            shown(&named),
            vec![
                ("Image", "registry.example.test/app:8"),
                ("Command", "(the image's default command)"),
            ]
        );
    }

    #[test]
    fn a_command_is_shown_without_any_argument() {
        // None of these can be told apart from a flag name without knowing
        // the program: each is a value here.
        let secrets = [
            "example-password",
            "--secret-value",
            "--token=tok-example",
            "-pS3cretValue=Suffix",
            "--",
            "--private-value",
        ];
        let mut command = vec!["cache-server".to_string(), "--requirepass".to_string()];
        command.extend(secrets.iter().map(|part| part.to_string()));
        let details = image_details(
            &image_request(serde_json::json!({
                "image_ref": "registry.example.test/cache:7",
                "command": command,
            })),
            None,
        );
        let shown = details[1].value.as_str();
        assert_eq!(shown, "8 arguments (not shown)");
        for secret in [
            "example-password",
            "secret-value",
            "tok-example",
            "S3cret",
            "private-value",
        ] {
            assert!(!shown.contains(secret), "{secret} in {shown}");
        }
    }

    #[test]
    fn a_command_names_its_program_only_from_an_absolute_path() {
        // No program: the image's entrypoint receives these as arguments.
        let saved = saved_runtime(
            "registry.example.test/db:7",
            Some(&["--password=example-secret", "example-token"]),
        );
        let details = image_details(&image_request(serde_json::json!({})), Some(&saved));
        assert_eq!(
            details[1].value,
            "2 arguments (not shown) (the project's saved command)"
        );
        let pathed = image_details(
            &image_request(serde_json::json!({
                "image_ref": "registry.example.test/db:7",
                "command": ["/usr/local/bin/db-server", "--port", "5432"],
            })),
            None,
        );
        assert_eq!(
            pathed[1].value,
            "/usr/local/bin/db-server with 2 arguments (not shown)"
        );
        let alone = image_details(
            &image_request(serde_json::json!({
                "image_ref": "registry.example.test/db:7",
                "command": ["/usr/local/bin/db-server"],
            })),
            None,
        );
        assert_eq!(alone[1].value, "/usr/local/bin/db-server");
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
            ask(&harness, operation, false, None)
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
            ask(&harness, operation, true, None)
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
}
