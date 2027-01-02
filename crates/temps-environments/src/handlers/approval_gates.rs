// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The approval gate in front of changing the branch an environment deploys
//! (ADR-136).
//!
//! The branch an environment deploys is part of where the project's code
//! comes from, like the project's own branch: changing it is a change of the
//! project's source, and waits for a second person when the policy wants
//! one. Every other environment setting is untouched by this gate.

use axum::http::StatusCode;
use temps_auth::{ApprovalGate, ApprovalSubmission, AuthContext, Permission};
use temps_core::error_builder::ErrorBuilder;
use temps_core::problemdetails::Problem;
use temps_core::{
    ApprovalDetail, ApprovedChange, Clearance, ReplayableRequest, RequestMetadata, SensitiveAction,
};

/// Who is asking, and on which request.
pub(super) struct BranchChange<'a> {
    pub gate: &'a ApprovalGate,
    pub auth: &'a AuthContext,
    pub metadata: &'a RequestMetadata,
    pub approved: Option<&'a ApprovedChange>,
    pub held: ReplayableRequest,
    /// [`settings_fingerprint`] of the environment as it is now. The console
    /// saves every setting at once, so an approved save is refused when any
    /// of them changed while it waited, instead of writing the old values
    /// back.
    pub precondition: String,
}

pub(super) use crate::services::environment_service::settings_fingerprint;
use crate::services::environment_service::{EnvironmentService, RestoreOnBranch};

fn describe(branch: &Option<String>) -> String {
    branch
        .clone()
        .filter(|branch| !branch.is_empty())
        .unwrap_or_else(|| "(the project's branch)".to_string())
}

/// The environment whose branch a request would change.
pub(super) struct BranchTarget<'a> {
    pub project_id: i32,
    pub project_name: &'a str,
    pub environment_id: i32,
    pub environment_name: &'a str,
    /// The branch the environment deploys now; `None` follows the project's.
    pub current: &'a Option<String>,
}

/// `wanted` is the request's `branch`: absent when the request leaves the
/// branch alone, `Some(None)` when it clears the environment's own branch.
/// A request that names the branch the environment already has changes
/// nothing and is not asked about. A replayed approval always is, so it is
/// used here or refused, never passed over.
async fn environment_branch(
    change: BranchChange<'_>,
    target: BranchTarget<'_>,
    wanted: Option<&Option<String>>,
) -> Result<Clearance, Problem> {
    let changes = wanted.is_some_and(|wanted| wanted != target.current);
    if !changes && change.approved.is_none() {
        return Ok(Clearance::Settled);
    }
    let wanted = wanted.unwrap_or(target.current);
    change
        .gate
        .require(
            change.auth,
            change.metadata,
            change.approved,
            SensitiveAction::ChangeProjectSource {
                project_id: target.project_id,
            },
            || ApprovalSubmission {
                project_id: Some(target.project_id),
                environment_id: Some(target.environment_id),
                required_permission: Permission::EnvironmentsWrite,
                summary: format!(
                    "Changing the branch environment '{}' of project '{}' deploys",
                    target.environment_name, target.project_name
                ),
                details: vec![ApprovalDetail::new(
                    "Branch",
                    format!("{} (now {})", describe(wanted), describe(target.current)),
                )],
                request: change.held,
                precondition: Some(change.precondition),
            },
        )
        .await
}

/// A save of an environment's settings, through the one gate it needs. The
/// save confirms the [`Clearance`] under the environment's lock.
pub(super) async fn environment_settings(
    change: BranchChange<'_>,
    project: &temps_entities::projects::Model,
    environment: &temps_entities::environments::Model,
    settings: &super::types::UpdateEnvironmentSettingsRequest,
) -> Result<Clearance, Problem> {
    if removes_protection_gate(environment.protected, settings.protected) {
        environment_protection(
            change,
            ProtectionTarget {
                project_id: project.id,
                project_name: &project.name,
                environment_id: environment.id,
                environment_name: &environment.name,
                currently_protected: environment.protected,
                current_branch: &environment.branch,
            },
            settings.protected,
            settings.branch.as_ref(),
        )
        .await
    } else {
        environment_branch(
            change,
            BranchTarget {
                project_id: project.id,
                project_name: &project.name,
                environment_id: environment.id,
                environment_name: &environment.name,
                current: &environment.branch,
            },
            settings.branch.as_ref(),
        )
        .await
    }
}

/// An approved save runs as its approver, who was asked about the branch or the
/// protection, not about the "Container exec" setting saved along with it. So
/// whoever asked must still be allowed to change that one: by their instance
/// role or API key, and by their role on the project, which can have been
/// lowered while the save waited and which the approvals service only asks for
/// the permission of the approved action.
///
/// The guard of a direct request has the same rules; it cannot ask about
/// somebody who is not the caller.
pub(super) async fn require_requester_container_exec(
    approved: &ApprovedChange,
    project_id: i32,
    checker: Option<&dyn temps_core::ProjectAccessChecker>,
) -> Result<(), Problem> {
    let required = Permission::ContainersExec.to_string();
    let rights = approved.requester_rights();
    let refused = || {
        ErrorBuilder::new(StatusCode::FORBIDDEN)
            .type_("https://temps.sh/probs/project-permission-denied")
            .title("Project Permission Denied")
            .detail(format!(
                "Whoever asked for change request {} no longer has the {required} permission on \
                 project {project_id}, which its container exec setting requires. Nothing was \
                 saved; ask for the change again without that setting",
                approved.request_id()
            ))
            .value("required_permission", required.clone())
            .build()
    };
    if !rights.permissions.contains(&required) {
        return Err(refused());
    }
    // Team membership does not restrict an instance administrator.
    if rights.administers {
        return Ok(());
    }
    let Some(checker) = checker else {
        return Ok(());
    };
    let Some(user_id) = approved.requested_by() else {
        return Err(refused());
    };
    let unavailable = |error: Box<dyn std::error::Error + Send + Sync>| {
        tracing::error!(
            request_id = approved.request_id(),
            user_id,
            project_id,
            %error,
            "Could not check the project role of an approved change's requester; refusing it"
        );
        ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
            .type_("https://temps.sh/probs/project-access-check-failed")
            .title("Project Access Check Failed")
            .detail(format!(
                "Could not verify that whoever asked for change request {} still has the \
                 {required} permission on project {project_id}. Nothing was saved",
                approved.request_id()
            ))
            .build()
    };
    // Not a remembered answer: asking for the change put their role then in the
    // cache, and a demotion made on another server does not clear it here.
    let allowed = match checker
        .current_project_permissions(user_id, project_id)
        .await
        .map_err(unavailable)?
    {
        Some(permissions) => permissions.contains(&required),
        // No roles on this project: who may enter it may do this.
        None => checker
            .user_can_access_project(user_id, project_id)
            .await
            .map_err(unavailable)?,
    };
    if allowed {
        Ok(())
    } else {
        Err(refused())
    }
}

/// Who asks to create an environment, and on which request.
pub(super) struct RestoreCall<'a> {
    pub gate: &'a ApprovalGate,
    pub auth: &'a AuthContext,
    pub metadata: &'a RequestMetadata,
    pub approved: Option<&'a ApprovedChange>,
    pub held: ReplayableRequest,
}

/// Creating an environment under the name of a deleted one, which restores
/// it: its variables and secrets come back with it. When the request names
/// another branch than it had, that is a change of the code that receives
/// them, and waits like [`environment_branch`].
///
/// Returns what the creation may restore; it checks that again under the
/// project's lock, so an environment deleted after this read is refused, not
/// restored unasked. With approvals off nothing is read here.
pub(super) async fn environment_restore(
    environments: &EnvironmentService,
    call: RestoreCall<'_>,
    project_id: i32,
    name: &str,
    branch: &str,
) -> Result<RestoreOnBranch, Problem> {
    let action = SensitiveAction::ChangeProjectSource { project_id };
    if call.approved.is_none() {
        if let Some(clearance) = call.gate.allows(call.auth, &action).await {
            return Ok(RestoreOnBranch::Cleared(clearance));
        }
    }
    let restored = environments
        .restored_on_another_branch(project_id, name, branch)
        .await?;
    let state = restored.as_ref().map(settings_fingerprint);
    if restored.is_none() && call.approved.is_none() {
        return Ok(RestoreOnBranch::Unasked);
    }
    let project = environments.get_project(project_id).await?;
    let clearance = call
        .gate
        .require(call.auth, call.metadata, call.approved, action, || {
            ApprovalSubmission {
                project_id: Some(project_id),
                environment_id: restored.as_ref().map(|restored| restored.id),
                required_permission: Permission::EnvironmentsCreate,
                summary: format!(
                    "Restoring the deleted environment '{name}' of project '{}' on another branch",
                    project.name
                ),
                details: restored.as_ref().map_or_else(Vec::new, |restored| {
                    vec![
                        ApprovalDetail::new(
                            "Restored",
                            format!(
                                "Environment {} comes back with the variables, secrets and \
                                 settings it was deleted with",
                                restored.id
                            ),
                        ),
                        ApprovalDetail::new(
                            "Branch",
                            format!("{branch} (was {})", describe(&restored.branch)),
                        ),
                        ApprovalDetail::new(
                            "Protected",
                            if restored.protected { "Yes" } else { "No" },
                        ),
                    ]
                }),
                request: call.held,
                precondition: state,
            }
        })
        .await?;
    Ok(match clearance {
        // Approved without an environment to restore, so none may appear.
        Clearance::Approved {
            held_state: None, ..
        } => RestoreOnBranch::Unasked,
        // Approved, or approvals were turned off between the two questions.
        clearance => RestoreOnBranch::Cleared(clearance),
    })
}

/// Turning an environment's protection off (ADR-136 D8). While approvals
/// are on, deploying to, promoting into and rolling back a protected
/// environment wait for a second person; taking the protection away would
/// be the way round that, so it waits too. Turning protection on, and a
/// save that leaves it as it is, are never asked about.
///
/// A request that removes the protection and also changes the branch is one
/// approval under this action, with the branch change among its details:
/// `branch` is the request's `branch`, as for [`environment_branch`].
async fn environment_protection(
    change: BranchChange<'_>,
    target: ProtectionTarget<'_>,
    wanted: Option<bool>,
    branch: Option<&Option<String>>,
) -> Result<Clearance, Problem> {
    let removes_protection = target.currently_protected && wanted == Some(false);
    if !removes_protection && change.approved.is_none() {
        return Ok(Clearance::Settled);
    }
    change
        .gate
        .require(
            change.auth,
            change.metadata,
            change.approved,
            SensitiveAction::UnprotectEnvironment {
                project_id: target.project_id,
                environment_id: target.environment_id,
            },
            || ApprovalSubmission {
                project_id: Some(target.project_id),
                environment_id: Some(target.environment_id),
                required_permission: Permission::EnvironmentsWrite,
                summary: format!(
                    "Removing the protection of environment '{}' of project '{}'",
                    target.environment_name, target.project_name
                ),
                details: protection_details(target.current_branch, branch),
                request: change.held,
                precondition: Some(change.precondition),
            },
        )
        .await
}

fn protection_details(
    current_branch: &Option<String>,
    branch: Option<&Option<String>>,
) -> Vec<ApprovalDetail> {
    let mut details = vec![ApprovalDetail::new(
        "Protected",
        "No (now yes): pushes may deploy to it and manual deploys no longer wait for approval",
    )];
    if let Some(wanted) = branch.filter(|wanted| *wanted != current_branch) {
        details.push(ApprovalDetail::new(
            "Branch",
            format!("{} (now {})", describe(wanted), describe(current_branch)),
        ));
    }
    details
}

/// The environment whose protection a request would change.
pub(super) struct ProtectionTarget<'a> {
    pub project_id: i32,
    pub project_name: &'a str,
    pub environment_id: i32,
    pub environment_name: &'a str,
    pub currently_protected: bool,
    /// The branch the environment deploys now; `None` follows the project's.
    pub current_branch: &'a Option<String>,
}

/// Which gate a settings save goes through. One request is one approval: a
/// save that removes the protection is held as that, whatever else it
/// changes. Decided by the environment as it is now, for a replayed request
/// too: a save approved as a branch change that would now remove protection
/// reaches the protection gate, where that approval does not open it.
fn removes_protection_gate(currently_protected: bool, wanted: Option<bool>) -> bool {
    currently_protected && wanted == Some(false)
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

    struct Fixed(SensitiveActionDecision);

    #[temps_core::async_trait::async_trait]
    impl SensitiveActionAuthorizer for Fixed {
        async fn authorize(
            &self,
            _action: &SensitiveAction,
            _principal: &SensitiveActionPrincipal,
        ) -> Result<SensitiveActionDecision, SensitiveActionAuthorizationError> {
            Ok(self.0.clone())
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

    fn gate(decision: SensitiveActionDecision) -> (ApprovalGate, Arc<Recorded>) {
        let recorded = Arc::new(Recorded::default());
        (
            ApprovalGate::new(
                Arc::new(Fixed(decision)),
                recorded.clone(),
                Arc::new(temps_core::NoopAuditLogger),
            ),
            recorded,
        )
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
            user_agent: "branch-gate-test".to_string(),
            headers: axum::http::HeaderMap::new(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "https://cp.example.test".to_string(),
            scheme: "https".to_string(),
            host: "cp.example.test".to_string(),
            is_secure: true,
        }
    }

    fn held() -> ReplayableRequest {
        ReplayableRequest {
            method: Method::PUT,
            uri: "/api/projects/5/environments/9/settings".to_string(),
            body: Bytes::from_static(br#"{"branch":"release"}"#),
        }
    }

    fn target(current: &Option<String>) -> BranchTarget<'_> {
        BranchTarget {
            project_id: 5,
            project_name: "shop",
            environment_id: 9,
            environment_name: "production",
            current,
        }
    }

    async fn ask(
        decision: SensitiveActionDecision,
        current: Option<&str>,
        wanted: Option<&Option<String>>,
    ) -> (Result<Clearance, Problem>, Vec<NewChangeRequest>) {
        let (gate, recorded) = gate(decision);
        let result = environment_branch(
            BranchChange {
                gate: &gate,
                auth: &auth(),
                metadata: &metadata(),
                approved: None,
                held: held(),
                precondition: "v1".to_string(),
            },
            target(&current.map(str::to_string)),
            wanted,
        )
        .await;
        let recorded = recorded.0.lock().unwrap().clone();
        (result, recorded)
    }

    #[tokio::test]
    async fn with_approvals_off_a_branch_change_goes_through_and_records_nothing() {
        let (result, recorded) = ask(
            SensitiveActionDecision::Allow,
            Some("main"),
            Some(&Some("release".to_string())),
        )
        .await;
        assert!(result.is_ok());
        assert!(recorded.is_empty());
    }

    #[tokio::test]
    async fn a_branch_change_waits_for_a_second_person_when_the_policy_wants_one() {
        let (result, recorded) = ask(
            SensitiveActionDecision::RequireApproval,
            Some("main"),
            Some(&Some("release".to_string())),
        )
        .await;

        let problem = result.expect_err("held");
        assert_eq!(problem.status_code, StatusCode::FORBIDDEN);
        assert_eq!(problem.body["error_code"], "APPROVAL_REQUIRED");
        assert_eq!(problem.body["action"], "change_project_source");
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].project_id, Some(5));
        assert_eq!(recorded[0].environment_id, Some(9));
        assert_eq!(recorded[0].required_permission, "environments:write");
        assert_eq!(
            recorded[0].summary,
            "Changing the branch environment 'production' of project 'shop' deploys"
        );
        assert_eq!(recorded[0].details[0].value, "release (now main)");
        assert_eq!(recorded[0].request, held());
    }

    #[tokio::test]
    async fn clearing_the_environments_own_branch_is_a_change_too() {
        let (result, recorded) = ask(
            SensitiveActionDecision::RequireApproval,
            Some("main"),
            Some(&None),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(
            recorded[0].details[0].value,
            "(the project's branch) (now main)"
        );
    }

    #[tokio::test]
    async fn a_settings_save_that_leaves_the_branch_alone_is_never_asked_about() {
        // Not sent at all.
        let (result, recorded) =
            ask(SensitiveActionDecision::RequireApproval, Some("main"), None).await;
        assert!(result.is_ok());
        assert!(recorded.is_empty());

        // Sent, naming the branch the environment already deploys.
        let (result, recorded) = ask(
            SensitiveActionDecision::RequireApproval,
            Some("main"),
            Some(&Some("main".to_string())),
        )
        .await;
        assert!(result.is_ok());
        assert!(recorded.is_empty());
    }

    #[tokio::test]
    async fn an_approved_branch_change_passes_once() {
        let (gate, recorded) = gate(SensitiveActionDecision::RequireApproval);
        let approved = ApprovedChange::new(1, "change_project_source".to_string());

        let clearance = environment_branch(
            BranchChange {
                gate: &gate,
                auth: &auth(),
                metadata: &metadata(),
                approved: Some(&approved),
                held: held(),
                precondition: "v1".to_string(),
            },
            target(&Some("main".to_string())),
            Some(&Some("release".to_string())),
        )
        .await
        .expect("the approval opens the gate");

        assert_eq!(clearance, temps_core::Clearance::approved(&approved));
        assert!(approved.was_claimed());
        assert!(recorded.0.lock().unwrap().is_empty());
    }

    async fn ask_protection(
        decision: SensitiveActionDecision,
        currently_protected: bool,
        wanted: Option<bool>,
        branch: Option<&Option<String>>,
    ) -> (Result<Clearance, Problem>, Vec<NewChangeRequest>) {
        let (gate, recorded) = gate(decision);
        let current_branch = Some("main".to_string());
        let result = environment_protection(
            BranchChange {
                gate: &gate,
                auth: &auth(),
                metadata: &metadata(),
                approved: None,
                held: held(),
                precondition: "v1".to_string(),
            },
            ProtectionTarget {
                project_id: 5,
                project_name: "shop",
                environment_id: 9,
                environment_name: "production",
                currently_protected,
                current_branch: &current_branch,
            },
            wanted,
            branch,
        )
        .await;
        let recorded = recorded.0.lock().unwrap().clone();
        (result, recorded)
    }

    #[tokio::test]
    async fn removing_an_environments_protection_waits_for_a_second_person() {
        let (result, recorded) = ask_protection(
            SensitiveActionDecision::RequireApproval,
            true,
            Some(false),
            None,
        )
        .await;
        let problem = result.expect_err("held");
        assert_eq!(problem.status_code, StatusCode::FORBIDDEN);
        assert_eq!(problem.body["error_code"], "APPROVAL_REQUIRED");
        assert_eq!(problem.body["action"], "unprotect_environment");
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].environment_id, Some(9));
        assert_eq!(recorded[0].required_permission, "environments:write");
        assert_eq!(
            recorded[0].summary,
            "Removing the protection of environment 'production' of project 'shop'"
        );
        assert_eq!(
            recorded[0].details.len(),
            1,
            "no branch change, no branch line"
        );
    }

    #[tokio::test]
    async fn removing_protection_is_unchanged_while_approvals_are_off() {
        let (result, recorded) =
            ask_protection(SensitiveActionDecision::Allow, true, Some(false), None).await;
        assert!(result.is_ok());
        assert!(recorded.is_empty());
    }

    #[tokio::test]
    async fn protecting_an_environment_or_leaving_it_alone_is_never_asked_about() {
        for (currently, wanted) in [
            (false, Some(true)),
            (true, Some(true)),
            (true, None),
            (false, Some(false)),
            (false, None),
        ] {
            let (result, recorded) = ask_protection(
                SensitiveActionDecision::RequireApproval,
                currently,
                wanted,
                None,
            )
            .await;
            assert!(result.is_ok(), "{currently} -> {wanted:?}");
            assert!(recorded.is_empty(), "{currently} -> {wanted:?}");
        }
    }

    #[tokio::test]
    async fn removing_protection_and_changing_the_branch_is_one_approval() {
        let release = Some("release".to_string());
        let (result, recorded) = ask_protection(
            SensitiveActionDecision::RequireApproval,
            true,
            Some(false),
            Some(&release),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].action, "unprotect_environment");
        assert_eq!(recorded[0].details[1].label, "Branch");
        assert_eq!(recorded[0].details[1].value, "release (now main)");
    }

    #[test]
    fn only_a_save_that_turns_protection_off_now_goes_through_the_protection_gate() {
        assert!(removes_protection_gate(true, Some(false)));
        assert!(!removes_protection_gate(false, Some(false)));
        assert!(!removes_protection_gate(true, Some(true)));
        assert!(!removes_protection_gate(true, None));
    }

    #[tokio::test]
    async fn a_held_save_records_the_state_it_was_made_against() {
        let (_, recorded) = ask(
            SensitiveActionDecision::RequireApproval,
            Some("main"),
            Some(&Some("release".to_string())),
        )
        .await;
        assert_eq!(recorded[0].precondition.as_deref(), Some("v1"));
    }

    async fn replay_branch(
        approved: &ApprovedChange,
        precondition: &str,
        wanted: Option<&Option<String>>,
    ) -> Result<Clearance, Problem> {
        let (gate, _) = gate(SensitiveActionDecision::RequireApproval);
        environment_branch(
            BranchChange {
                gate: &gate,
                auth: &auth(),
                metadata: &metadata(),
                approved: Some(approved),
                held: held(),
                precondition: precondition.to_string(),
            },
            target(&Some("main".to_string())),
            wanted,
        )
        .await
    }

    #[tokio::test]
    async fn an_approved_save_is_refused_when_the_environment_changed_while_it_waited() {
        // Held against "v1"; someone turned protection on (or changed any
        // other setting) since, so the environment reads "v2" now.
        let approved = ApprovedChange::new(1, "change_project_source")
            .with_precondition(Some("v1".to_string()));
        let problem = replay_branch(&approved, "v2", Some(&Some("release".to_string())))
            .await
            .expect_err("stale");
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        assert_eq!(problem.body["error_code"], "APPROVED_CHANGE_STALE");
        assert!(!approved.was_claimed());

        // Unchanged since: it runs.
        let approved = ApprovedChange::new(2, "change_project_source")
            .with_precondition(Some("v1".to_string()));
        let clearance = replay_branch(&approved, "v1", Some(&Some("release".to_string())))
            .await
            .expect("current");
        assert_eq!(clearance, temps_core::Clearance::approved(&approved));
        assert!(approved.was_claimed());
    }

    fn environment() -> temps_entities::environments::Model {
        temps_entities::environments::Model {
            id: 9,
            project_id: 5,
            name: "production".to_string(),
            slug: "production".to_string(),
            subdomain: "shop-production".to_string(),
            branch: Some("main".to_string()),
            host: String::new(),
            upstreams: temps_entities::upstream_config::UpstreamList::new(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            last_deployment: None,
            current_deployment_id: None,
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

    #[test]
    fn the_settings_fingerprint_follows_every_column_a_save_writes_and_nothing_else() {
        let held = settings_fingerprint(&environment());
        type Change = fn(&mut temps_entities::environments::Model);
        let changed: [(&str, Change); 6] = [
            ("branch", |env| env.branch = Some("release".to_string())),
            ("protected", |env| env.protected = true),
            ("attack mode", |env| env.attack_mode = Some(true)),
            ("shield mode", |env| {
                env.shield_mode = Some("block".to_string())
            }),
            ("shield exempt paths", |env| {
                env.shield_exempt_paths.0 = vec!["/health".to_string()]
            }),
            ("force https", |env| env.force_https = Some(true)),
        ];
        for (what, change) in changed {
            let mut env = environment();
            change(&mut env);
            assert_ne!(settings_fingerprint(&env), held, "{what}");
        }
        // Deploys and traffic move these on their own; they are not settings.
        let mut busy = environment();
        busy.updated_at = chrono::Utc::now() + chrono::Duration::hours(1);
        busy.current_deployment_id = Some(42);
        busy.last_activity_at = Some(chrono::Utc::now());
        assert_eq!(settings_fingerprint(&busy), held);
    }

    #[tokio::test]
    async fn a_branch_change_approved_before_protection_was_turned_on_cannot_remove_it() {
        // Held on an unprotected environment as a branch change; its stored
        // body says `protected: false`. Protection was turned on since, so
        // the replay reaches the protection gate, which that approval does
        // not open: nothing is written.
        assert!(removes_protection_gate(true, Some(false)));
        let (gate, recorded) = gate(SensitiveActionDecision::RequireApproval);
        let approved = ApprovedChange::new(1, "change_project_source")
            .with_precondition(Some("unprotected".to_string()));
        let current_branch = Some("main".to_string());
        let problem = environment_protection(
            BranchChange {
                gate: &gate,
                auth: &auth(),
                metadata: &metadata(),
                approved: Some(&approved),
                held: held(),
                precondition: "protected".to_string(),
            },
            ProtectionTarget {
                project_id: 5,
                project_name: "shop",
                environment_id: 9,
                environment_name: "production",
                currently_protected: true,
                current_branch: &current_branch,
            },
            Some(false),
            Some(&Some("release".to_string())),
        )
        .await
        .expect_err("refused");
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        assert_eq!(problem.body["error_code"], "APPROVED_CHANGE_MISMATCH");
        assert!(!approved.was_claimed());
        assert!(recorded.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_approval_for_another_gate_is_refused_not_passed_over() {
        // Approved as removing protection, but the environment is no longer
        // protected, so the save reaches the branch gate without a branch.
        let approved = ApprovedChange::new(1, "unprotect_environment");
        let problem = replay_branch(&approved, "v1", None)
            .await
            .expect_err("mismatch");
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        assert_eq!(problem.body["error_code"], "APPROVED_CHANGE_MISMATCH");
    }
    // -- creating under the name of a deleted environment ---------------------

    use crate::services::environment_service::tests::{
        hosting_project, make_env_model, make_service,
    };
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_entities::environments;

    fn deleted_environment(branch: &str) -> environments::Model {
        environments::Model {
            branch: Some(branch.to_string()),
            deleted_at: Some(chrono::Utc::now()),
            ..make_env_model(false, false)
        }
    }

    /// Ask to create `staging` on `release` while the deleted environments of
    /// that name are `deleted`.
    async fn ask_restore(
        decision: SensitiveActionDecision,
        deleted: Vec<environments::Model>,
        approved: Option<&ApprovedChange>,
    ) -> (Result<RestoreOnBranch, Problem>, Vec<NewChangeRequest>) {
        let (gate, recorded) = gate(decision);
        let service = make_service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([deleted])
                .append_query_results([vec![hosting_project(
                    temps_entities::source_type::SourceType::Git,
                )]])
                .into_connection(),
        );
        let result = environment_restore(
            &service,
            RestoreCall {
                gate: &gate,
                auth: &auth(),
                metadata: &metadata(),
                approved,
                held: held(),
            },
            10,
            "staging",
            "release",
        )
        .await;
        let recorded = recorded.0.lock().unwrap().clone();
        (result, recorded)
    }

    #[tokio::test]
    async fn restoring_a_deleted_environment_on_another_branch_waits_for_a_second_person() {
        let deleted = deleted_environment("main");
        let (result, recorded) = ask_restore(
            SensitiveActionDecision::RequireApproval,
            vec![deleted.clone()],
            None,
        )
        .await;
        let problem = result.expect_err("its secrets would reach other code");
        assert_eq!(problem.body["error_code"], "APPROVAL_REQUIRED");
        assert_eq!(problem.body["action"], "change_project_source");
        assert_eq!(recorded[0].environment_id, Some(1));
        assert_eq!(recorded[0].required_permission, "environments:create");
        assert!(recorded[0]
            .details
            .iter()
            .any(|detail| detail.label == "Branch" && detail.value == "release (was main)"));

        // Approved, it restores that environment as it was asked about.
        let precondition = recorded[0].precondition.clone();
        assert_eq!(precondition, Some(settings_fingerprint(&deleted)));
        let approved =
            ApprovedChange::new(1, "change_project_source").with_precondition(precondition.clone());
        let (result, _) = ask_restore(
            SensitiveActionDecision::RequireApproval,
            vec![deleted],
            Some(&approved),
        )
        .await;
        assert_eq!(
            result.expect("approved"),
            RestoreOnBranch::Cleared(temps_core::Clearance::approved(&approved))
        );

        // Not one that was deleted on yet another branch meanwhile.
        let approved =
            ApprovedChange::new(1, "change_project_source").with_precondition(precondition);
        let (result, _) = ask_restore(
            SensitiveActionDecision::RequireApproval,
            vec![deleted_environment("develop")],
            Some(&approved),
        )
        .await;
        assert_eq!(
            result.expect_err("stale").body["error_code"],
            "APPROVED_CHANGE_STALE"
        );

        // An approval that names no environment lets none be restored.
        let approved = ApprovedChange::new(1, "change_project_source");
        let (result, _) = ask_restore(
            SensitiveActionDecision::RequireApproval,
            vec![deleted_environment("main")],
            Some(&approved),
        )
        .await;
        assert_eq!(result.expect("none named"), RestoreOnBranch::Unasked);
    }

    #[tokio::test]
    async fn restoring_on_the_same_branch_is_not_held_and_approvals_off_changes_nothing() {
        let (result, recorded) = ask_restore(
            SensitiveActionDecision::RequireApproval,
            vec![deleted_environment("release")],
            None,
        )
        .await;
        assert_eq!(
            result.expect("what was there before"),
            RestoreOnBranch::Unasked
        );
        assert!(recorded.is_empty());

        let (result, recorded) = ask_restore(
            SensitiveActionDecision::Allow,
            vec![deleted_environment("main")],
            None,
        )
        .await;
        assert_eq!(
            result.expect("approvals are off"),
            RestoreOnBranch::Cleared(Clearance::NotAsked {
                action: "change_project_source"
            })
        );
        assert!(recorded.is_empty());
    }
}
