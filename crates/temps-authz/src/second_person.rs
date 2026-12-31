// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Asking the sensitive-action policy from a handler that cannot hold its
//! request for a second person's approval (ADR-136), and the responses every
//! sensitive-action check answers with.
//!
//! A handler that can hold its request uses `temps_auth::ApprovalGate`. One
//! that cannot (an upload, or a change made as one step of a larger one)
//! calls [`require_unheld`]: the same question to the same policy, and a
//! refusal where the gate would have recorded a request.

use axum::http::StatusCode;
use temps_core::problemdetails::Problem;
use temps_core::{
    Clearance, SensitiveAction, SensitiveActionAuthorizationError, SensitiveActionAuthorizer,
    SensitiveActionDecision, SensitiveActionPrincipal,
};

use crate::context::AuthContext;

/// Who the policy is asked about: the caller's principal, or, when nobody is
/// there to be challenged (a plugin's call, a session the server holds no
/// row for), an unattended one that still names the account.
pub fn sensitive_action_principal_or_unattended(auth: &AuthContext) -> SensitiveActionPrincipal {
    auth.sensitive_action_principal()
        .unwrap_or_else(|| SensitiveActionPrincipal::Unattended {
            user_id: auth.user_id_opt(),
            // A plugin's call keeps the key it was made with, so whoever
            // issued that key cannot approve what the plugin asks for.
            key_id: auth.api_key_info().map(|(_, key_id)| key_id),
        })
}

/// Let `action` through when the policy allows it; refuse it when the policy
/// wants a second person, because running it here would skip the approval.
/// `instead` tells the caller which request can be held.
///
/// Nobody was asked then, so the write confirms the [`Clearance`] in its own
/// transaction (`temps_entities::approval_settings::confirm`).
pub async fn require_unheld(
    authorizer: &dyn SensitiveActionAuthorizer,
    auth: &AuthContext,
    action: SensitiveAction,
    instead: &str,
) -> Result<Clearance, Problem> {
    let action_name = action.as_str();
    let attended = auth.sensitive_action_principal().is_some();
    let principal = sensitive_action_principal_or_unattended(auth);
    match authorizer.authorize(&action, &principal).await {
        Ok(SensitiveActionDecision::Allow) => Ok(Clearance::NotAsked {
            action: action_name,
        }),
        Ok(SensitiveActionDecision::RequireVerification { mfa_setup_required }) => {
            Err(if attended {
                verification_required_problem(action_name, mfa_setup_required)
            } else {
                session_required_problem(action_name)
            })
        }
        Ok(SensitiveActionDecision::Deny { reason }) => Err(denied_problem(action_name, &reason)),
        Ok(SensitiveActionDecision::RequireApproval) => {
            Err(approval_unheld_problem(action_name, instead))
        }
        Err(error) => Err(authorization_failed_problem(action_name, &error)),
    }
}

pub fn session_required_problem(action_name: &str) -> Problem {
    temps_core::error_builder::unauthorized()
        .title("Browser Session Required")
        .detail(format!(
            "Sensitive action '{action_name}' requires an authenticated browser session"
        ))
        .value("error_code", "SENSITIVE_ACTION_SESSION_REQUIRED")
        .value("action", action_name)
        .build()
}

pub fn verification_required_problem(action_name: &str, mfa_setup_required: bool) -> Problem {
    temps_core::error_builder::ErrorBuilder::new(StatusCode::PRECONDITION_REQUIRED)
        .type_("https://temps.sh/probs/step-up-required")
        .title("Additional Verification Required")
        .detail(format!(
            "Sensitive action '{action_name}' requires recent MFA verification"
        ))
        .value("error_code", "STEP_UP_REQUIRED")
        .value("action", action_name)
        .value("mfa_setup_required", mfa_setup_required)
        .build()
}

pub fn denied_problem(action_name: &str, reason: &str) -> Problem {
    tracing::warn!(
        action = action_name,
        reason,
        "Sensitive action denied by policy"
    );
    temps_core::error_builder::forbidden()
        .title("Sensitive Action Denied")
        .detail(
            "This authentication method cannot perform the requested sensitive action. Sign in \
             to the console and do it there.",
        )
        .value("error_code", "SENSITIVE_ACTION_DENIED")
        .value("action", action_name)
        .build()
}

pub fn authorization_failed_problem(
    action_name: &str,
    error: &SensitiveActionAuthorizationError,
) -> Problem {
    tracing::error!(action = action_name, %error, "Sensitive action authorization failed");
    temps_core::error_builder::internal_server_error()
        .title("Sensitive Action Authorization Failed")
        .detail("The sensitive-action policy could not be evaluated")
        .value("error_code", "SENSITIVE_ACTION_AUTHORIZATION_FAILED")
        .value("action", action_name)
        .build()
}

/// The policy wants a second person for an action whose handler cannot hold
/// the request for one. Refused: running it would skip the approval.
pub fn approval_not_available_problem(action_name: &str) -> Problem {
    tracing::warn!(
        action = action_name,
        "Policy requires approval for an action that cannot be held for approval; refused"
    );
    temps_core::error_builder::ErrorBuilder::new(StatusCode::FORBIDDEN)
        .type_("https://temps.sh/probs/approval-not-available")
        .title("Approval Not Available")
        .detail(format!(
            "The policy of this installation requires a second person's approval for \
             '{action_name}', and this action cannot be held for approval, so it was refused"
        ))
        .value("error_code", "APPROVAL_NOT_AVAILABLE")
        .value("action", action_name)
        .build()
}

/// [`approval_not_available_problem`] for a change that another request can
/// make while waiting for the approval; `instead` names it.
pub fn approval_unheld_problem(action_name: &str, instead: &str) -> Problem {
    tracing::warn!(
        action = action_name,
        "Policy requires approval for a change made through a path that cannot be held; refused"
    );
    temps_core::error_builder::ErrorBuilder::new(StatusCode::FORBIDDEN)
        .type_("https://temps.sh/probs/approval-not-available")
        .title("Approval Not Available")
        .detail(format!(
            "The policy of this installation requires a second person's approval for \
             '{action_name}', and a change made this way cannot be held for approval, so it \
             was refused. {instead}"
        ))
        .value("error_code", "APPROVAL_NOT_AVAILABLE")
        .value("action", action_name)
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::Role;

    struct Fixed(Result<SensitiveActionDecision, &'static str>);

    #[async_trait::async_trait]
    impl SensitiveActionAuthorizer for Fixed {
        async fn authorize(
            &self,
            action: &SensitiveAction,
            _principal: &SensitiveActionPrincipal,
        ) -> Result<SensitiveActionDecision, SensitiveActionAuthorizationError> {
            self.0
                .clone()
                .map_err(|reason| SensitiveActionAuthorizationError {
                    action: action.as_str(),
                    reason: reason.to_string(),
                })
        }
    }

    fn user() -> temps_entities::users::Model {
        let now = chrono::Utc::now();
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
        }
    }

    fn code(problem: &Problem) -> Option<&str> {
        problem
            .body
            .get("error_code")
            .and_then(|code| code.as_str())
    }

    #[tokio::test]
    async fn an_allowed_action_passes_for_the_write_to_confirm() {
        let auth = AuthContext::new_persisted_session(user(), Role::Admin, 11);
        let clearance = require_unheld(
            &Fixed(Ok(SensitiveActionDecision::Allow)),
            &auth,
            SensitiveAction::CreateProject,
            "Use POST /projects.",
        )
        .await
        .expect("allowed");
        // Approvals may be turned on before the change is written.
        assert_eq!(clearance.not_asked(), Some("create_project"));
    }

    #[tokio::test]
    async fn an_action_that_needs_a_second_person_is_refused_naming_the_way_that_can_wait() {
        let auth = AuthContext::new_persisted_session(user(), Role::Admin, 11);

        let problem = require_unheld(
            &Fixed(Ok(SensitiveActionDecision::RequireApproval)),
            &auth,
            SensitiveAction::CreateProject,
            "Use POST /projects.",
        )
        .await
        .expect_err("refused");

        assert_eq!(problem.status_code, StatusCode::FORBIDDEN);
        assert_eq!(code(&problem), Some("APPROVAL_NOT_AVAILABLE"));
        assert_eq!(problem.body["action"], "create_project");
        assert!(problem.body["detail"]
            .as_str()
            .is_some_and(|detail| detail.ends_with("Use POST /projects.")));
    }

    #[tokio::test]
    async fn the_other_decisions_keep_the_responses_of_every_sensitive_action() {
        let session = AuthContext::new_persisted_session(user(), Role::Admin, 11);
        let unattended = AuthContext::new_session(user(), Role::Admin);
        let step_up = || {
            Fixed(Ok(SensitiveActionDecision::RequireVerification {
                mfa_setup_required: false,
            }))
        };
        let ask = |authorizer: Fixed, auth: AuthContext| async move {
            require_unheld(&authorizer, &auth, SensitiveAction::CreateProject, "")
                .await
                .expect_err("stopped")
        };

        let problem = ask(step_up(), session.clone()).await;
        assert_eq!(problem.status_code, StatusCode::PRECONDITION_REQUIRED);
        assert_eq!(code(&problem), Some("STEP_UP_REQUIRED"));

        let problem = ask(step_up(), unattended).await;
        assert_eq!(problem.status_code, StatusCode::UNAUTHORIZED);
        assert_eq!(code(&problem), Some("SENSITIVE_ACTION_SESSION_REQUIRED"));

        let problem = ask(
            Fixed(Ok(SensitiveActionDecision::Deny {
                reason: "not this credential".to_string(),
            })),
            session.clone(),
        )
        .await;
        assert_eq!(problem.status_code, StatusCode::FORBIDDEN);
        assert_eq!(code(&problem), Some("SENSITIVE_ACTION_DENIED"));

        // A policy that cannot be evaluated fails closed, without its cause.
        let problem = ask(Fixed(Err("database unavailable")), session).await;
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            code(&problem),
            Some("SENSITIVE_ACTION_AUTHORIZATION_FAILED")
        );
        assert!(!format!("{:?}", problem.body).contains("database unavailable"));
    }

    #[test]
    fn a_caller_nobody_can_challenge_is_asked_about_as_unattended() {
        let unattended = AuthContext::new_session(user(), Role::Admin);
        assert_eq!(
            sensitive_action_principal_or_unattended(&unattended),
            SensitiveActionPrincipal::Unattended {
                user_id: Some(7),
                key_id: None
            }
        );
        // A plugin called with an API key names that key.
        let key = AuthContext::new_api_key(user(), Some(Role::Admin), None, "ci".to_string(), 9);
        let (delegated, _) = key.delegated_to_plugin([], []);
        assert_eq!(
            sensitive_action_principal_or_unattended(&delegated),
            SensitiveActionPrincipal::Unattended {
                user_id: Some(7),
                key_id: Some(9)
            }
        );
        let session = AuthContext::new_persisted_session(user(), Role::Admin, 11);
        assert!(matches!(
            sensitive_action_principal_or_unattended(&session),
            SensitiveActionPrincipal::UserSession {
                user_id: 7,
                session_id: 11,
                ..
            }
        ));
    }
}
