// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `require_mfa_for_sensitive_actions`: who is asked for a second factor
//! while it is on, who is refused, and how it combines with second-person
//! approvals.

use super::tests::{
    authorizer_with_both, authorizer_with_rule, authorizer_with_sessions, browser_principal,
    every_principal, second_person_actions,
};
use super::*;
use sea_orm::{DatabaseBackend, MockDatabase};

/// The policy's answer with these settings stored, whichever of them it reads.
async fn ask(
    action: &SensitiveAction,
    principal: &SensitiveActionPrincipal,
    approvals: bool,
    rule: Option<bool>,
) -> SensitiveActionDecision {
    let authorizer = if may_need_second_person(action, principal) {
        authorizer_with_both(Some(approvals), rule)
    } else {
        authorizer_with_rule(rule, 1)
    };
    authorizer.authorize(action, principal).await.unwrap()
}

/// Neither sealing with data keys nor giving up stored secrets can be undone.
/// Without any rule turned on, both are for a person who shows a second factor, and
/// never for a key or a token.
#[tokio::test]
async fn stored_secrets_are_changed_by_a_person_with_a_second_factor_only() {
    for action in [
        SensitiveAction::UseDataKeys,
        SensitiveAction::GiveUpUnreadableSecrets,
    ] {
        a_person_with_a_second_factor_only(action).await;
    }
}

async fn a_person_with_a_second_factor_only(action: SensitiveAction) {
    for principal in every_principal() {
        let decision = authorizer_with_sessions(vec![])
            .authorize(&action, &principal)
            .await
            .unwrap();
        match &principal {
            SensitiveActionPrincipal::UserSession { mfa_enabled, .. } => {
                assert!(
                    !matches!(decision, SensitiveActionDecision::Allow),
                    "{principal:?}"
                );
                if !mfa_enabled {
                    assert_eq!(
                        decision,
                        SensitiveActionDecision::RequireVerification {
                            mfa_setup_required: true
                        }
                    );
                }
            }
            SensitiveActionPrincipal::ApiKey { .. }
            | SensitiveActionPrincipal::CliToken { .. }
            | SensitiveActionPrincipal::DeploymentToken { .. }
            | SensitiveActionPrincipal::Unattended { .. } => assert!(
                matches!(decision, SensitiveActionDecision::Deny { .. }),
                "{principal:?}: {decision:?}"
            ),
        }
    }
    let unenrolled = authorizer_with_sessions(vec![])
        .authorize(&action, &browser_principal(false))
        .await
        .unwrap();
    assert_eq!(
        unenrolled,
        SensitiveActionDecision::RequireVerification {
            mfa_setup_required: true
        }
    );
}

/// With the rule on, a user without a second factor sets one up first.
#[tokio::test]
async fn the_rule_sends_an_unenrolled_session_to_set_up_a_second_factor() {
    let authorizer = authorizer_with_rule(Some(true), 2);
    for action in [
        SensitiveAction::CreateApiKey,
        SensitiveAction::DeleteEnvironment {
            project_id: 3,
            environment_id: 7,
        },
    ] {
        assert_eq!(
            authorizer
                .authorize(&action, &browser_principal(false))
                .await
                .unwrap(),
            SensitiveActionDecision::RequireVerification {
                mfa_setup_required: true
            },
            "{}",
            action.as_str()
        );
    }
}

/// With the rule on, a credential nobody can ask for a code cannot hand
/// out access, and keeps everything else.
#[tokio::test]
async fn the_rule_stops_a_key_from_handing_out_access_only() {
    let key = SensitiveActionPrincipal::ApiKey {
        user_id: 7,
        key_id: 9,
    };
    let refused = [
        (SensitiveAction::CreateApiKey, key.clone()),
        (
            SensitiveAction::RotateApiKey { api_key_id: 10 },
            key.clone(),
        ),
        (
            SensitiveAction::WidenApiKeyNetworks { api_key_id: 9 },
            key.clone(),
        ),
        (SensitiveAction::CreateUser, key.clone()),
        (SensitiveAction::RestoreUser { user_id: 8 }, key.clone()),
        (SensitiveAction::ChangeUserEmail { user_id: 8 }, key.clone()),
        (SensitiveAction::EnableCloudConsoleAccess, key.clone()),
        (SensitiveAction::ChangeAccountMailServer, key.clone()),
        (SensitiveAction::ChangeExternalUrl, key.clone()),
        (
            SensitiveAction::UpdateComposeSecurityPolicy { project_id: 3 },
            key.clone(),
        ),
        (
            SensitiveAction::CreateUser,
            SensitiveActionPrincipal::Unattended {
                user_id: Some(7),
                key_id: None,
            },
        ),
        (SensitiveAction::RelaxSignInRules, key.clone()),
        (SensitiveAction::ChangeConsoleAccess, key.clone()),
        (SensitiveAction::CreateNodePairing, key.clone()),
        (SensitiveAction::AddNodeOverSsh, key.clone()),
        (SensitiveAction::CreateNodeToken, key.clone()),
        (
            SensitiveAction::PublishEnvironmentHosts { connector_id: None },
            key.clone(),
        ),
        (
            SensitiveAction::ChangeTailnetPrincipals {
                hostname: "app.example.test".into(),
            },
            key.clone(),
        ),
        (
            SensitiveAction::ChangeAddressAudience {
                hostname: "app.example.test".into(),
                from: "private".into(),
                to: "public".into(),
            },
            key.clone(),
        ),
        (
            SensitiveAction::ClaimDockerSocketSlug { project_id: 3 },
            key.clone(),
        ),
        (
            SensitiveAction::ChangeDockerSocketHealth { project_id: 3 },
            key.clone(),
        ),
        (
            SensitiveAction::AllowContainerCapabilities { project_id: 3 },
            key.clone(),
        ),
        (
            SensitiveAction::WidenDeploymentToken {
                project_id: 3,
                token_id: 5,
            },
            key.clone(),
        ),
        (
            SensitiveAction::CreateDeploymentToken { project_id: 3 },
            key.clone(),
        ),
        (
            SensitiveAction::RotateDeploymentToken {
                project_id: 3,
                token_id: 5,
            },
            key.clone(),
        ),
        (
            SensitiveAction::CreateApiKey,
            SensitiveActionPrincipal::CliToken { user_id: 7 },
        ),
        (
            SensitiveAction::AssignRole { user_id: 8 },
            SensitiveActionPrincipal::DeploymentToken { token_id: 4 },
        ),
    ];
    for (action, principal) in refused {
        let decision = ask(&action, &principal, false, Some(true)).await;
        assert!(
            matches!(decision, SensitiveActionDecision::Deny { .. }),
            "{} by {principal:?}: {decision:?}",
            action.as_str()
        );
    }
    // Neither reads the settings: rotating itself, and an action that
    // hands out nothing.
    let authorizer = authorizer_with_rule(Some(true), 0);
    for action in [
        SensitiveAction::RotateApiKey { api_key_id: 9 },
        SensitiveAction::DeleteEnvironment {
            project_id: 3,
            environment_id: 4,
        },
    ] {
        assert_eq!(
            authorizer.authorize(&action, &key).await.unwrap(),
            SensitiveActionDecision::Allow,
            "{}",
            action.as_str()
        );
    }
}

/// Off, which is the default, keys keep creating keys.
#[tokio::test]
async fn without_the_rule_a_key_still_creates_keys() {
    let authorizer = authorizer_with_rule(None, 1);
    assert_eq!(
        authorizer
            .authorize(
                &SensitiveAction::CreateApiKey,
                &SensitiveActionPrincipal::ApiKey {
                    user_id: 7,
                    key_id: 9,
                },
            )
            .await
            .unwrap(),
        SensitiveActionDecision::Allow
    );
}

/// The actions this rule added ask nobody anything while it is off.
#[tokio::test]
async fn actions_added_with_the_rule_ask_only_while_it_is_on() {
    for action in [
        SensitiveAction::CreateUser,
        SensitiveAction::RestoreUser { user_id: 8 },
        SensitiveAction::ChangeUserEmail { user_id: 8 },
        SensitiveAction::RelaxSignInRules,
        SensitiveAction::ChangeConsoleAccess,
        SensitiveAction::CreateDeploymentToken { project_id: 3 },
        SensitiveAction::WidenDeploymentToken {
            project_id: 3,
            token_id: 5,
        },
        SensitiveAction::CreateNodeToken,
    ] {
        for rule in [None, Some(false)] {
            for enrolled in [true, false] {
                assert_eq!(
                    ask(&action, &browser_principal(enrolled), false, rule).await,
                    SensitiveActionDecision::Allow,
                    "{} enrolled={enrolled}",
                    action.as_str()
                );
            }
        }
        assert_eq!(
            ask(&action, &browser_principal(false), false, Some(true)).await,
            SensitiveActionDecision::RequireVerification {
                mfa_setup_required: true,
            },
            "{}",
            action.as_str()
        );
    }
}

/// What a project runs is not access: with the rule on it still asks nobody,
/// person or key.
#[tokio::test]
async fn the_rule_leaves_projects_and_deployments_alone() {
    for action in second_person_actions() {
        if action.grants_access() {
            continue;
        }
        for principal in every_principal() {
            assert_eq!(
                ask(&action, &principal, false, Some(true)).await,
                SensitiveActionDecision::Allow,
                "{} by {principal:?}",
                action.as_str()
            );
        }
    }
}

/// With both on, a second person decides: a key asks for the approval as it
/// does without the rule.
#[tokio::test]
async fn approvals_come_before_the_rule() {
    for action in second_person_actions() {
        for principal in every_principal() {
            assert_eq!(
                ask(&action, &principal, true, Some(true)).await,
                SensitiveActionDecision::RequireApproval,
                "{} by {principal:?}",
                action.as_str()
            );
        }
    }
}

/// The rule fails closed: no answer about it is not "off".
#[tokio::test]
async fn an_unreadable_rule_fails_the_action() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_errors([sea_orm::DbErr::Custom("connection lost".to_string())])
        .into_connection();
    let error = DefaultSensitiveActionAuthorizer::new(Arc::new(db))
        .authorize(&SensitiveAction::CreateApiKey, &browser_principal(false))
        .await
        .expect_err("an unreadable rule must not read as off");
    assert_eq!(error.action, "create_api_key");
}

/// Nobody can undo it, so no setting lets a key or a person without a second
/// factor do it. None is read either: the database here has the session only.
#[tokio::test]
async fn keeping_an_encryption_key_needs_a_person_with_a_second_factor() {
    let ask = |principal: SensitiveActionPrincipal, confirmed| async move {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![super::tests::session(confirmed)]])
            .into_connection();
        DefaultSensitiveActionAuthorizer::new(Arc::new(db))
            .authorize(&SensitiveAction::KeepEncryptionKey, &principal)
            .await
            .unwrap()
    };
    let minute = chrono::Duration::minutes(1);
    for principal in every_principal() {
        let answer = ask(principal.clone(), None).await;
        match &principal {
            SensitiveActionPrincipal::UserSession { mfa_enabled, .. } => assert_eq!(
                answer,
                SensitiveActionDecision::RequireVerification {
                    mfa_setup_required: !mfa_enabled,
                }
            ),
            SensitiveActionPrincipal::ApiKey { .. }
            | SensitiveActionPrincipal::CliToken { .. }
            | SensitiveActionPrincipal::DeploymentToken { .. }
            | SensitiveActionPrincipal::Unattended { .. } => assert!(
                matches!(answer, SensitiveActionDecision::Deny { .. }),
                "{principal:?}: {answer:?}"
            ),
        }
    }
    let person = || browser_principal(true);
    assert_eq!(
        ask(person(), Some(Utc::now() + minute)).await,
        SensitiveActionDecision::Allow
    );
    assert!(matches!(
        ask(person(), Some(Utc::now() - minute)).await,
        SensitiveActionDecision::RequireVerification { .. }
    ));
}
