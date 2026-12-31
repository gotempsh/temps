// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One administrator cannot make, or take over, the account that approves.

use axum::http::StatusCode;
use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
use serde_json::json;
use temps_core::{ApprovedChange, IssuedCredential, SensitiveActionDecision};
use temps_entities::{oidc_providers, sso_role_elevations, users};

use crate::approvals::test_support::{read_json, session_of, user, GatedRoutes};
use crate::context::AuthContext;
use crate::permissions::Role;

const ADMIN: i32 = 7;
const TARGET: i32 = 8;

fn mock() -> MockDatabase {
    MockDatabase::new(DatabaseBackend::Postgres)
}

/// A database that knows the account under change and nothing else: a write
/// would fail instead of passing unseen.
fn knows_target() -> MockDatabase {
    mock().append_query_results([vec![user(TARGET, true)]])
}

fn gated(db: MockDatabase, decision: SensitiveActionDecision) -> GatedRoutes {
    GatedRoutes::new(crate::handlers::configure_routes(), db, decision)
}

fn administrator() -> AuthContext {
    session_of(ADMIN, Role::Admin)
}

/// An API key skips step-up; it must not skip a second person.
fn administrators_key() -> AuthContext {
    AuthContext::new_api_key(
        user(ADMIN, true),
        Some(Role::Admin),
        None,
        "automation".to_string(),
        5,
    )
}

#[tokio::test]
async fn every_way_to_gain_an_account_waits_for_a_second_person() {
    let cases = [
        (
            "POST",
            "/users",
            Some(json!({ "username": "Sam Doe", "email": "sam@example.com", "roles": ["admin"] })),
            "create_user",
            None,
        ),
        (
            "POST",
            "/users/8/roles",
            Some(json!({ "role_type": "admin" })),
            "assign_role",
            Some(TARGET),
        ),
        (
            "PATCH",
            "/users/8",
            Some(json!({ "email": "elsewhere@example.com" })),
            "change_user_email",
            Some(TARGET),
        ),
        (
            "POST",
            "/users/8/restore",
            None,
            "restore_user",
            Some(TARGET),
        ),
        (
            "POST",
            "/users/8/password",
            None,
            "reset_user_password",
            Some(TARGET),
        ),
        (
            "DELETE",
            "/users/8/mfa",
            None,
            "reset_user_mfa",
            Some(TARGET),
        ),
    ];
    for (method, uri, body, action, target) in cases {
        for auth in [administrator(), administrators_key()] {
            let db = if target.is_some() {
                knows_target()
            } else {
                mock()
            };
            let app = gated(db, SensitiveActionDecision::RequireApproval);

            let (status, problem) =
                read_json(app.send(method, uri, auth, None, body.clone()).await).await;

            assert_eq!(status, StatusCode::FORBIDDEN, "{action}: {problem}");
            assert_eq!(problem["error_code"], "APPROVAL_REQUIRED", "{action}");
            let held = app.held.recorded();
            assert_eq!(held.len(), 1, "{action}");
            assert_eq!(held[0].action, action);
            // Nobody approves a change to their own account.
            assert_eq!(held[0].target_user_id, target, "{action}");
            assert_eq!(held[0].required_permission, "users:manage", "{action}");
            assert_eq!(held[0].request.method.as_str(), method);
            assert_eq!(held[0].request.uri, uri);
            assert!(app
                .audit
                .events()
                .iter()
                .all(|event| event.operation_type.starts_with("APPROVAL_")));
            let statements = app.statements();
            assert!(
                !statements.contains("INSERT") && !statements.contains("UPDATE"),
                "{action} wrote: {statements}"
            );
        }
    }
}

#[tokio::test]
async fn a_user_with_a_chosen_password_is_refused_and_the_password_is_kept_nowhere() {
    // Held, the password would be stored with the request, and whoever chose
    // it could sign in as the account somebody else approved.
    let app = gated(mock(), SensitiveActionDecision::RequireApproval);

    let (status, problem) = read_json(
        app.send(
            "POST",
            "/users",
            administrator(),
            None,
            Some(json!({
                "username": "Sam Doe",
                "email": "sam@example.com",
                "roles": ["admin"],
                "password": "chosen-by-the-requester",
            })),
        )
        .await,
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
    assert_eq!(problem["error_code"], "APPROVAL_NOT_AVAILABLE");
    let detail = problem["detail"].as_str().unwrap_or_default();
    assert!(detail.contains("Leave the password out"), "{problem}");
    assert!(!problem.to_string().contains("chosen-by-the-requester"));
    assert!(app.held.recorded().is_empty());
    assert_eq!(app.statements(), "");
}

#[tokio::test]
async fn renaming_an_account_asks_nobody() {
    let app = gated(mock(), SensitiveActionDecision::RequireApproval);
    // The rename itself fails: this database holds no account.
    let _ = app
        .send(
            "PATCH",
            "/users/8",
            administrator(),
            None,
            Some(json!({ "username": "New Name" })),
        )
        .await;
    assert!(app.authorizer.asked().is_empty());
    assert!(app.held.recorded().is_empty());
}

#[tokio::test]
async fn a_rename_that_repeats_the_address_asks_nobody_and_writes_no_address() {
    // The console sends the whole form back. Writing the address it read
    // could undo a change of it a second person has approved since.
    let stored = user(TARGET, true);
    for repeated in [stored.email.clone(), stored.email.to_uppercase()] {
        let app = gated(knows_target(), SensitiveActionDecision::RequireApproval);
        // The write itself fails: this database answers one read.
        let _ = app
            .send(
                "PATCH",
                "/users/8",
                administrator(),
                None,
                Some(json!({ "username": "New Name", "email": repeated })),
            )
            .await;
        assert!(app.held.recorded().is_empty(), "{repeated}");
        let statements = app.statements();
        assert!(statements.contains("FOR UPDATE"), "{statements}");
        assert!(!statements.contains("lower("), "{statements}");
    }
}

#[tokio::test]
async fn a_replaced_role_waits_whole_and_the_approver_reads_what_is_taken() {
    // The console used to remove the old role first; held, that left the
    // account with none.
    let app = gated(knows_target(), SensitiveActionDecision::RequireApproval);
    let (status, body) = read_json(
        app.send(
            "POST",
            "/users/8/roles",
            administrator(),
            None,
            Some(json!({ "role_type": "admin", "replace_other_roles": true })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error_code"], "APPROVAL_REQUIRED");
    let held = app.held.recorded();
    let shown = &held.first().expect("one request").details;
    assert!(
        shown.iter().any(|detail| detail.label == "Other roles"),
        "{shown:?}"
    );
    let statements = app.statements();
    assert!(!statements.contains("DELETE"), "{statements}");
    assert!(!statements.contains("INSERT"), "{statements}");
}

fn wrote() -> MockExecResult {
    MockExecResult {
        last_insert_id: 0,
        rows_affected: 1,
    }
}

#[tokio::test]
async fn an_approved_password_reset_hands_the_password_to_the_approver_only() {
    let target = user(TARGET, true);
    let db = mock()
        // The handler's read, the locked one, and the row as updated.
        .append_query_results([vec![target.clone()]])
        .append_query_results([vec![target.clone()]])
        .append_query_results([vec![target.clone()]])
        // Who was shown it, sessions, ingress grants, and what the account
        // had asked for.
        .append_exec_results([wrote(), wrote(), wrote(), wrote()]);
    let app = gated(db, SensitiveActionDecision::RequireApproval);
    let approved = ApprovedChange::new(41, "reset_user_password")
        .with_precondition(Some(super::owner_fingerprint(&target)));

    let mut response = app
        .send(
            "POST",
            "/users/8/password",
            administrator(),
            Some(approved.clone()),
            None,
        )
        .await;

    assert!(approved.was_claimed());
    let issued = response
        .extensions_mut()
        .remove::<IssuedCredential>()
        .expect("the approvals service is handed the password");
    let (status, body) = read_json(response).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let password = issued.secret.into_exposed();
    assert_eq!(body["temporary_password"], password);
    for event in app.audit.events() {
        assert!(!event.data.to_string().contains(&password));
    }
    let statements = app.statements();
    assert!(!statements.contains(&password), "stored in plain text");
    // Written with the password: nobody can hold one unrecorded.
    let recorded = statements
        .find(r#"INSERT INTO "user_password_recipients""#)
        .unwrap_or_else(|| panic!("the approver is not recorded: {statements}"));
    let password_set = statements
        .find(r#"UPDATE "users""#)
        .expect("a new password");
    let sessions_ended = statements
        .find(r#"DELETE FROM "sessions""#)
        .expect("sessions end");
    assert!(
        password_set < recorded && recorded < sessions_ended,
        "{statements}"
    );
    // Next to whoever was shown an earlier password, not in their place.
    assert!(
        statements.contains(r#"ON CONFLICT ("user_id", "recipient_id")"#),
        "{statements}"
    );
    // A reset assumes the account's credentials are in other hands, so what
    // it asked for is withdrawn with its sessions.
    assert!(
        statements.contains(r#"UPDATE "approval_requests""#),
        "{statements}"
    );
}

#[tokio::test]
async fn an_approval_is_for_the_person_it_named_not_for_whoever_has_the_account_now() {
    let approved_for = user(TARGET, true);
    let mut now = approved_for.clone();
    now.email = "someone-else@example.com".to_string();
    let app = gated(
        mock().append_query_results([vec![now]]),
        SensitiveActionDecision::RequireApproval,
    );
    let approved = ApprovedChange::new(41, "assign_role")
        .with_precondition(Some(super::owner_fingerprint(&approved_for)));

    let (status, problem) = read_json(
        app.send(
            "POST",
            "/users/8/roles",
            administrator(),
            Some(approved.clone()),
            Some(json!({ "role_type": "admin" })),
        )
        .await,
    )
    .await;

    assert_eq!(status, StatusCode::CONFLICT, "{problem}");
    assert_eq!(problem["error_code"], "APPROVED_CHANGE_STALE");
    assert!(!approved.was_claimed());
    assert!(!app.statements().contains("INSERT"));
}

/// The gate reads the account without a lock. When it changes hands between
/// that and the write, the write itself refuses.
#[tokio::test]
async fn an_approved_change_is_refused_when_the_account_changes_before_it_is_written() {
    let role = temps_entities::roles::Model {
        id: 1,
        name: "admin".to_string(),
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };
    for (method, uri, body, action, reads_role) in [
        (
            "POST",
            "/users/8/roles",
            Some(json!({ "role_type": "admin" })),
            "assign_role",
            true,
        ),
        (
            "POST",
            "/users/8/roles",
            Some(json!({ "role_type": "admin", "replace_other_roles": true })),
            "assign_role",
            true,
        ),
        (
            "PATCH",
            "/users/8",
            Some(json!({ "email": "elsewhere@example.com" })),
            "change_user_email",
            false,
        ),
        ("POST", "/users/8/restore", None, "restore_user", false),
        (
            "POST",
            "/users/8/password",
            None,
            "reset_user_password",
            false,
        ),
        ("DELETE", "/users/8/mfa", None, "reset_user_mfa", false),
    ] {
        let mut approved_for = user(TARGET, true);
        if action == "restore_user" {
            approved_for.deleted_at = Some(chrono::Utc::now());
        }
        let mut locked = approved_for.clone();
        locked.email = "someone-else@example.com".to_string();
        // The gate's read, then the row under the lock of the write.
        let mut db = mock().append_query_results([vec![approved_for.clone()]]);
        if reads_role {
            db = db.append_query_results([vec![role.clone()]]);
        }
        let app = gated(
            db.append_query_results([vec![locked]]),
            SensitiveActionDecision::RequireApproval,
        );
        let approved = ApprovedChange::new(41, action)
            .with_precondition(Some(super::owner_fingerprint(&approved_for)));

        let (status, problem) = read_json(
            app.send(method, uri, administrator(), Some(approved.clone()), body)
                .await,
        )
        .await;

        assert!(approved.was_claimed(), "{action}: the gate let it through");
        assert_eq!(status, StatusCode::CONFLICT, "{action}: {problem}");
        assert_eq!(problem["error_code"], "APPROVED_CHANGE_STALE", "{action}");
        let statements = app.statements();
        assert!(statements.contains("FOR UPDATE"), "{action}: {statements}");
        assert!(
            ["INSERT", r#"UPDATE "users""#, "DELETE", "COMMIT"]
                .iter()
                .all(|write| !statements.contains(write)),
            "{action} wrote: {statements}"
        );
    }
}

const SSO_REQUEST: uuid::Uuid = uuid::Uuid::from_u128(41);

fn sso_provider() -> oidc_providers::Model {
    let at = chrono::DateTime::from_timestamp(1_700_000_000, 0).expect("a valid time");
    oidc_providers::Model {
        id: 2,
        name: "Company directory".to_string(),
        issuer_url: "https://idp.example.test".to_string(),
        client_id: "console".to_string(),
        client_secret_encrypted: "sealed".to_string(),
        scopes: "openid email profile".to_string(),
        jit_provisioning: true,
        enabled: true,
        template: "generic".to_string(),
        group_claim: "groups".to_string(),
        role_claim: "roles".to_string(),
        default_role: "user".to_string(),
        trust_idp_email: false,
        managed_by_cloud: false,
        admin_only_role_required: false,
        confirm_privileged_roles: true,
        cloud_sessions_confirmed_at: None,
        created_at: at,
        updated_at: at,
    }
}

fn role_request() -> sso_role_elevations::Model {
    sso_role_elevations::Model {
        user_id: TARGET,
        request_id: SSO_REQUEST,
        provider_id: 2,
        requested_role: "admin".to_string(),
        granted_role: "user".to_string(),
        requested_at: chrono::Utc::now(),
    }
}

/// The two ways single sign-on hands an account over, with what the gate
/// reads about each: the role a sign-in asked for, and a link that is reset
/// so the next sign-in takes the account.
fn sso_changes() -> [(&'static str, String, &'static str, MockDatabase); 2] {
    [
        (
            "POST",
            format!("/users/8/sso-role-elevation/{SSO_REQUEST}/confirm"),
            "assign_role",
            knows_target()
                .append_query_results([vec![role_request()]])
                .append_query_results([vec![sso_provider()]]),
        ),
        (
            "DELETE",
            "/users/8/sso-link/2".to_string(),
            "reset_user_sso_link",
            mock()
                .append_query_results([vec![sso_provider()]])
                .append_query_results([vec![user(TARGET, true)]]),
        ),
    ]
}

/// What the write reads under its locks, ending with the account.
fn sso_write(action: &str, db: MockDatabase, locked: users::Model) -> MockDatabase {
    if action == "assign_role" {
        db.append_query_results([vec![role_request()]])
            .append_query_results([vec![sso_provider()]])
            .append_query_results([vec![locked]])
            .append_query_results([vec![role_request()]])
    } else {
        db.append_query_results([vec![sso_provider()]])
            .append_query_results([vec![locked]])
    }
}

#[tokio::test]
async fn single_sign_on_hands_no_account_over_on_one_persons_word() {
    for auth in [administrator(), administrators_key()] {
        for (method, uri, action, db) in sso_changes() {
            let app = gated(db, SensitiveActionDecision::RequireApproval);

            let (status, problem) =
                read_json(app.send(method, &uri, auth.clone(), None, None).await).await;

            assert_eq!(status, StatusCode::FORBIDDEN, "{action}: {problem}");
            assert_eq!(problem["error_code"], "APPROVAL_REQUIRED", "{action}");
            let held = app.held.recorded();
            assert_eq!(held.len(), 1, "{action}");
            assert_eq!(held[0].action, action);
            assert_eq!(held[0].target_user_id, Some(TARGET), "{action}");
            assert_eq!(held[0].required_permission, "users:manage", "{action}");
            assert_eq!(held[0].request.uri, uri);
            // The approver reads which account and which directory.
            let shown = format!("{:?}", held[0].details);
            assert!(shown.contains("Person 8"), "{action}: {shown}");
            assert!(shown.contains("Company directory"), "{action}: {shown}");
            let statements = app.statements();
            assert!(
                ["INSERT", "UPDATE", "DELETE"]
                    .iter()
                    .all(|write| !statements.contains(write)),
                "{action} wrote: {statements}"
            );
        }
    }
}

/// The account passes to somebody else between the approval's check and the
/// write: they get neither the role nor the open link.
#[tokio::test]
async fn an_approved_single_sign_on_change_is_for_the_account_the_approver_read_about() {
    for (method, uri, action, db) in sso_changes() {
        let approved_for = user(TARGET, true);
        // The replay reads the account itself: the mock's rows carry times.
        let mut locked = approved_for.clone();
        locked.email = "someone-else@example.com".to_string();
        let app = gated(
            sso_write(action, db, locked),
            SensitiveActionDecision::RequireApproval,
        );
        let precondition = if action == "assign_role" {
            super::owner_fingerprint(&approved_for)
        } else {
            super::link_reset_fingerprint(&approved_for, &sso_provider())
        };
        let approved = ApprovedChange::new(41, action).with_precondition(Some(precondition));

        let (status, problem) = read_json(
            app.send(method, &uri, administrator(), Some(approved.clone()), None)
                .await,
        )
        .await;

        assert!(approved.was_claimed(), "{action}: the gate let it through");
        assert_eq!(status, StatusCode::CONFLICT, "{action}: {problem}");
        assert_eq!(problem["error_code"], "APPROVED_CHANGE_STALE", "{action}");
        assert_wrote_nothing(action, app);
    }
}

/// The session checker stamps the provider Temps Cloud manages every minute,
/// and Cloud saves it again, its secret sealed anew, each time it reconnects.
/// None of that is a change to it, so an approval given after it still runs.
#[tokio::test]
async fn an_approved_link_reset_outlives_the_providers_own_bookkeeping() {
    let held_against = sso_provider();
    let account = user(TARGET, true);
    let mut now = held_against.clone();
    now.cloud_sessions_confirmed_at = Some(chrono::Utc::now());
    now.updated_at = chrono::Utc::now();
    now.client_secret_encrypted = "the same secret, sealed again".to_string();
    let reset = |provider: oidc_providers::Model| {
        let app = gated(
            mock()
                .append_query_results([vec![provider.clone()]])
                .append_query_results([vec![account.clone()]])
                .append_query_results([vec![provider]])
                .append_query_results([vec![account.clone()]]),
            SensitiveActionDecision::RequireApproval,
        );
        let approved = ApprovedChange::new(41, "reset_user_sso_link")
            .with_precondition(Some(super::link_reset_fingerprint(&account, &held_against)));
        async move {
            let answer = app
                .send(
                    "DELETE",
                    "/users/8/sso-link/2",
                    administrator(),
                    Some(approved.clone()),
                    None,
                )
                .await;
            let (status, problem) = read_json(answer).await;
            (status, problem, app.statements())
        }
    };

    let (status, problem, statements) = reset(now.clone()).await;
    assert_ne!(status, StatusCode::CONFLICT, "{problem}");
    // Both checks let it through: the write went on to remove the link.
    assert!(
        statements.contains(r#"DELETE FROM "user_oidc_identities""#),
        "{statements}"
    );

    // Pointed at another issuer, it signs in other people.
    now.issuer_url = "https://somewhere-else.example.net".to_string();
    let (status, problem, statements) = reset(now).await;
    assert_eq!(status, StatusCode::CONFLICT, "{problem}");
    assert_eq!(problem["error_code"], "APPROVED_CHANGE_STALE");
    assert!(!statements.contains("DELETE"), "{statements}");
}

/// Approvals are turned on after the gate asked nobody: the write sees it.
#[tokio::test]
async fn a_single_sign_on_change_nobody_was_asked_about_is_not_written_once_approvals_are_on() {
    for (method, uri, action, db) in sso_changes() {
        // Confirming reads nothing for a gate that lets it through.
        let db = if action == "assign_role" { mock() } else { db };
        let app = gated(
            sso_write(action, db, user(TARGET, true)).append_query_results([vec![approvals_on()]]),
            SensitiveActionDecision::Allow,
        );

        let (status, problem) =
            read_json(app.send(method, &uri, administrator(), None, None).await).await;

        assert_eq!(status, StatusCode::CONFLICT, "{action}: {problem}");
        assert_eq!(problem["error_code"], "APPROVAL_NOW_REQUIRED", "{action}");
        assert_wrote_nothing(action, app);
    }
}

fn approvals_on() -> temps_entities::approval_settings::Model {
    temps_entities::approval_settings::Model {
        id: temps_entities::approval_settings::SETTINGS_ROW_ID,
        enabled: true,
        approver_mfa_min_age_hours: 24,
        request_ttl_hours: 24,
        updated_by: None,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

fn assert_wrote_nothing(action: &str, app: GatedRoutes) {
    let statements = app.statements();
    assert!(statements.contains("FOR UPDATE"), "{action}: {statements}");
    assert!(
        ["INSERT", r#"UPDATE ""#, "DELETE", "COMMIT"]
            .iter()
            .all(|write| !statements.contains(write)),
        "{action} wrote: {statements}"
    );
}
