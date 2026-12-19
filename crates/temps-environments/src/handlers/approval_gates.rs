// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The approval gate in front of changing the branch an environment deploys
//! (ADR-136).
//!
//! The branch an environment deploys is part of where the project's code
//! comes from, like the project's own branch: changing it is a change of the
//! project's source, and waits for a second person when the policy wants
//! one. Every other environment setting is untouched by this gate.

use temps_auth::{ApprovalGate, ApprovalSubmission, AuthContext, Permission};
use temps_core::problemdetails::Problem;
use temps_core::{ApprovalDetail, ApprovedChange, ReplayableRequest, RequestMetadata, SensitiveAction};

/// Who is asking, and on which request.
pub(super) struct BranchChange<'a> {
    pub gate: &'a ApprovalGate,
    pub auth: &'a AuthContext,
    pub metadata: &'a RequestMetadata,
    pub approved: Option<&'a ApprovedChange>,
    pub held: ReplayableRequest,
}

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
/// nothing and is not asked about.
pub(super) async fn environment_branch(
    change: BranchChange<'_>,
    target: BranchTarget<'_>,
    wanted: Option<&Option<String>>,
) -> Result<(), Problem> {
    let Some(wanted) = wanted else {
        return Ok(());
    };
    if change.approved.is_none() && wanted == target.current {
        return Ok(());
    }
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
            },
        )
        .await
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
    ) -> (Result<(), Problem>, Vec<NewChangeRequest>) {
        let (gate, recorded) = gate(decision);
        let result = environment_branch(
            BranchChange {
                gate: &gate,
                auth: &auth(),
                metadata: &metadata(),
                approved: None,
                held: held(),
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

        environment_branch(
            BranchChange {
                gate: &gate,
                auth: &auth(),
                metadata: &metadata(),
                approved: Some(&approved),
                held: held(),
            },
            target(&Some("main".to_string())),
            Some(&Some("release".to_string())),
        )
        .await
        .expect("the approval opens the gate");

        assert!(approved.was_claimed());
        assert!(recorded.0.lock().unwrap().is_empty());
    }
}
