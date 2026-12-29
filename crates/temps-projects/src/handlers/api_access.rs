// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a new project's deployments may do in the Temps API: who may choose
//! it, and how an approver reads it.

use axum::http::StatusCode;
use temps_auth::{permission_guard, require_sensitive_action, AuthContext};
use temps_core::error_builder::ErrorBuilder;
use temps_core::problemdetails::Problem;
use temps_core::{SensitiveAction, SensitiveActionAuthorizer};
use temps_entities::deployment_tokens::DeploymentTokenPermission;
use temps_entities::project_deployment_api_access::{
    permissions_for, DeploymentApiAccess, SetDeploymentApiAccessRequest,
    DEPLOYMENT_API_ACCESS_SETTING,
};

/// A creation that chooses access is held to what changing it afterwards is
/// (`PUT /projects/{project_id}/deployment-access`): the caller may write
/// deployment tokens and holds everything given, and the installation's rule
/// for sensitive actions is met. Choosing none asks for nothing, and neither
/// does leaving the choice to the instance's default. The assistant may not
/// give access, as it may not change it.
///
/// A choice that means nothing is refused here, before the creation makes
/// anything: a template's repository is created before its project.
pub(super) async fn authorize(
    authorizer: &dyn SensitiveActionAuthorizer,
    auth: &AuthContext,
    access: Option<&SetDeploymentApiAccessRequest>,
    assistant_call: bool,
) -> Result<(), Problem> {
    let Some(access) = access else {
        return Ok(());
    };
    access.checked_features().map_err(|invalid| {
        temps_core::error_builder::bad_request()
            .title("Invalid Access To The Temps API")
            .detail(format!("{invalid}. Nothing was created."))
            .build()
    })?;
    if access.mode == DeploymentApiAccess::NoToken {
        return Ok(());
    }
    if assistant_call {
        return Err(temps_core::error_builder::bad_request()
            .title("Access Is Given In The Console")
            .detail(
                "Leave out deployment_api_access: the assistant cannot give apps access to the \
                 Temps API. The user can allow what they use once the project exists, under \
                 "
                .to_string()
                    + DEPLOYMENT_API_ACCESS_SETTING,
            )
            .build());
    }
    permission_guard!(auth, DeploymentTokensWrite);
    let missing = permissions_for(access.mode, &access.features)
        .iter()
        .filter_map(|name| DeploymentTokenPermission::from_str(name))
        .find_map(|given| auth.missing_permission_to_grant(&given));
    if let Some(missing) = missing {
        return Err(ErrorBuilder::new(StatusCode::FORBIDDEN)
            .type_("https://temps.sh/probs/permission-ceiling-exceeded")
            .title("Forbidden")
            .detail(format!(
                "Cannot create a project whose apps have '{}' access to the Temps API: it needs \
                 '{missing}', which exceeds your own permissions. Nothing was created.",
                access.mode.as_str()
            ))
            .value("error_code", "PERMISSION_CEILING_EXCEEDED")
            .build());
    }
    require_sensitive_action(
        authorizer,
        auth,
        SensitiveAction::AllowDeploymentApiAccess { project_id: None },
    )
    .await?;
    Ok(())
}

/// What the request for a second person's approval says about it.
pub(super) fn described(access: Option<&SetDeploymentApiAccessRequest>) -> String {
    match access.map(|access| (access.mode, &access.features)) {
        None => "The instance's default for new projects".to_string(),
        Some((DeploymentApiAccess::NoToken, _)) => "None".to_string(),
        Some((DeploymentApiAccess::Full, _)) => "Full access".to_string(),
        Some((DeploymentApiAccess::Features, features)) => features
            .iter()
            .map(|feature| feature.as_str())
            .collect::<Vec<_>>()
            .join(", "),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use temps_auth::{Permission, Role};
    use temps_core::{
        SensitiveActionAuthorizationError, SensitiveActionDecision, SensitiveActionPrincipal,
    };
    use temps_entities::project_deployment_api_access::DeploymentApiFeature;

    /// Asks for the second factor before the one action there is here.
    struct Ask;

    #[async_trait::async_trait]
    impl SensitiveActionAuthorizer for Ask {
        async fn authorize(
            &self,
            action: &SensitiveAction,
            _: &SensitiveActionPrincipal,
        ) -> Result<SensitiveActionDecision, SensitiveActionAuthorizationError> {
            assert_eq!(
                *action,
                SensitiveAction::AllowDeploymentApiAccess { project_id: None }
            );
            Ok(SensitiveActionDecision::RequireVerification {
                mfa_setup_required: false,
            })
        }
    }

    fn user() -> temps_entities::users::Model {
        let now = chrono::Utc::now();
        temps_entities::users::Model {
            id: 42,
            name: "Test User".to_string(),
            email: "user42@example.com".to_string(),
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

    fn access(
        mode: DeploymentApiAccess,
        features: &[DeploymentApiFeature],
    ) -> SetDeploymentApiAccessRequest {
        SetDeploymentApiAccessRequest {
            mode,
            features: features.to_vec(),
        }
    }

    #[tokio::test]
    async fn giving_a_new_project_access_is_held_to_what_giving_it_later_is() {
        let admin = AuthContext::new_persisted_session(user(), Role::Admin, 7);
        let creator = AuthContext::new_api_key(
            user(),
            None,
            Some(vec![Permission::ProjectsCreate]),
            "creates projects".to_string(),
            1,
        );
        let flags_only = AuthContext::new_api_key(
            user(),
            None,
            Some(vec![
                Permission::ProjectsCreate,
                Permission::DeploymentTokensWrite,
                Permission::FlagsRead,
                Permission::OtelWrite,
            ]),
            "gives flags".to_string(),
            2,
        );
        let flags = access(
            DeploymentApiAccess::Features,
            &[DeploymentApiFeature::Flags],
        );
        let full = access(DeploymentApiAccess::Full, &[]);

        // No access, or the instance's default, takes no more than creating.
        for nothing in [None, Some(&access(DeploymentApiAccess::NoToken, &[]))] {
            authorize(&Ask, &creator, nothing, true)
                .await
                .expect("allowed");
        }
        for (who, given, status) in [
            (&creator, &flags, StatusCode::FORBIDDEN),
            (&creator, &full, StatusCode::FORBIDDEN),
            (&flags_only, &full, StatusCode::FORBIDDEN),
            (&admin, &flags, StatusCode::PRECONDITION_REQUIRED),
            (&admin, &full, StatusCode::PRECONDITION_REQUIRED),
        ] {
            let problem = authorize(&Ask, who, Some(given), false)
                .await
                .expect_err("held");
            assert_eq!(problem.status_code, status, "{given:?}");
        }
        // The assistant gives none, whoever it works for.
        let problem = authorize(&Ask, &admin, Some(&flags), true)
            .await
            .expect_err("not the assistant");
        assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);
        // A choice that means nothing is refused before anything is made.
        for unclear in [
            access(DeploymentApiAccess::NoToken, &[DeploymentApiFeature::Kv]),
            access(DeploymentApiAccess::Full, &[DeploymentApiFeature::Kv]),
            access(DeploymentApiAccess::Features, &[]),
        ] {
            let problem = authorize(&Ask, &admin, Some(&unclear), false)
                .await
                .expect_err("unclear");
            assert_eq!(problem.status_code, StatusCode::BAD_REQUEST, "{unclear:?}");
        }
        // What it may give reaches the second factor.
        let problem = authorize(&Ask, &flags_only, Some(&flags), false)
            .await
            .expect_err("asked");
        assert_ne!(
            problem.body.get("error_code"),
            Some(&serde_json::json!("PERMISSION_CEILING_EXCEEDED"))
        );
    }

    /// Both ways to create a project ask before anything is created.
    #[test]
    fn both_creation_handlers_authorize_the_access_first() {
        let source = include_str!("handlers.rs");
        for (handler, creates) in [
            (
                "pub async fn create_project(",
                ".create_project_with_services_as(",
            ),
            (
                "pub async fn create_project_from_template(",
                "approval_gates::create_project_from_template(",
            ),
        ] {
            let body = &source[source.find(handler).expect("the handler")..];
            assert!(
                body.find("api_access::authorize(").expect("asked")
                    < body.find(creates).expect("created"),
                "{handler}"
            );
        }
    }

    #[test]
    fn an_approver_reads_what_the_apps_are_given() {
        assert_eq!(described(None), "The instance's default for new projects");
        assert_eq!(
            described(Some(&access(DeploymentApiAccess::Full, &[]))),
            "Full access"
        );
        assert_eq!(
            described(Some(&access(
                DeploymentApiAccess::Features,
                &[DeploymentApiFeature::Kv, DeploymentApiFeature::Email]
            ))),
            "kv, email"
        );
    }
}
