// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::http_test_support::{
    auth_state, insert_user, mfa_challenge_cookie, router, send, session_cookie,
};
use argon2::PasswordHasher;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter,
};
use serde_json::{json, Value};
use temps_entities::{settings, user_mfa_guards, user_passkeys, users};
use temps_test_utils::TestDatabase;
use webauthn_authenticator_rs::softpasskey::SoftPasskey;
use webauthn_authenticator_rs::WebauthnAuthenticator;
use webauthn_rs::prelude::Url;

const ORIGIN: &str = "https://console.example.test";

type Device = WebauthnAuthenticator<SoftPasskey>;

/// An in-process authenticator that performs user verification.
fn device() -> Device {
    WebauthnAuthenticator::new(SoftPasskey::new(true))
}

fn origin() -> Url {
    Url::parse(ORIGIN).expect("test origin")
}

struct Env {
    _test_db: TestDatabase,
    db: Arc<DatabaseConnection>,
    state: Arc<AuthState>,
    app: axum::Router,
}

/// The auth routes over a migrated database whose instance settings carry
/// `external_url`. `None` when no container runtime is available.
async fn env(external_url: Option<&str>) -> Option<Env> {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker not available, skipping test: {error}");
            return None;
        }
        Err(error) => panic!("test database setup failed: {error}"),
    };
    let db = test_db.db.clone();
    if let Some(external_url) = external_url {
        settings::ActiveModel {
            id: Set(1),
            data: Set(json!({ "external_url": external_url })),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert settings");
    }
    let state = auth_state(db.clone());
    let app = router(state.clone(), db.clone());
    Some(Env {
        _test_db: test_db,
        db,
        state,
        app,
    })
}

/// A password-less user and the cookie of a signed-in session.
async fn signed_in_user(env: &Env) -> (users::Model, String) {
    let user = insert_user(
        env.db.as_ref(),
        &format!("passkey-{}@example.com", uuid::Uuid::new_v4()),
    )
    .await;
    let cookie = session_cookie(&env.state, user.id).await;
    (user, cookie)
}

/// Runs both halves of a registration from the session behind `cookie`.
/// Returns the first non-success response, or the registration response.
async fn register(
    env: &Env,
    cookie: &str,
    device: &mut Device,
    name: &str,
    current_password: Option<&str>,
) -> (StatusCode, Value) {
    let (status, body) = send(
        &env.app,
        "POST",
        "/users/me/mfa/passkeys/options",
        Some(("cookie", cookie)),
        Some(json!({ "current_password": current_password })),
    )
    .await;
    if status != StatusCode::OK {
        return (status, body);
    }
    let options: CreationChallengeResponse =
        serde_json::from_value(body["options"].clone()).expect("creation options");
    let credential = device
        .do_registration(origin(), options)
        .expect("the authenticator creates a credential");
    send(
        &env.app,
        "POST",
        "/users/me/mfa/passkeys",
        Some(("cookie", cookie)),
        Some(json!({ "name": name, "credential": credential })),
    )
    .await
}

/// Asks `options_uri` for a challenge and has `device` answer it.
async fn assertion(env: &Env, options_uri: &str, cookie: &str, device: &mut Device) -> Value {
    let (status, body) = send(
        &env.app,
        "POST",
        options_uri,
        Some(("cookie", cookie)),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let options: RequestChallengeResponse =
        serde_json::from_value(body["options"].clone()).expect("request options");
    let credential = device
        .do_authentication(origin(), options)
        .expect("the authenticator signs the challenge");
    json!({ "credential": credential })
}

/// Verifies the session behind `cookie` with a passkey.
async fn step_up(env: &Env, cookie: &str, device: &mut Device) -> (StatusCode, Value) {
    let answer = assertion(env, "/auth/step-up/passkey/options", cookie, device).await;
    send(
        &env.app,
        "POST",
        "/auth/step-up/passkey",
        Some(("cookie", cookie)),
        Some(answer),
    )
    .await
}

/// The cookie of another browser of an account that has a second factor:
/// signed in with it, and not verified since.
async fn another_session(env: &Env, user_id: i32) -> String {
    let account = users::Entity::find_by_id(user_id)
        .one(env.db.as_ref())
        .await
        .unwrap()
        .expect("the user");
    let token = env
        .state
        .auth_service
        .create_session_after_mfa(&account, None)
        .await
        .expect("a second session");
    format!(
        "session={}",
        env.state.cookie_crypto.encrypt(&token).expect("encrypt")
    )
}

async fn second_factors(env: &Env, cookie: &str) -> Value {
    let (status, body) = send(
        &env.app,
        "GET",
        "/users/me/mfa",
        Some(("cookie", cookie)),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

#[test]
fn unavailable_passkeys_name_the_reason_and_the_page_that_fixes_it() {
    let problem = Problem::from(PasskeyError::Unavailable(
        PasskeyUnavailable::ExternalUrlNotSet,
    ));
    assert_eq!(problem.status_code, StatusCode::CONFLICT);
    let body = serde_json::to_value(&problem.body).expect("problem body");
    assert_eq!(body["error_code"], "PASSKEYS_UNAVAILABLE", "{body}");
    assert_eq!(body["setup_path"], PASSKEY_SETUP_PATH, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("external URL")),
        "{body}"
    );
}

#[test]
fn a_missing_step_up_is_answered_with_the_challenge_the_console_understands() {
    let problem = Problem::from(PasskeyError::StepUpRequired {
        user_id: 7,
        session_id: 9,
    });
    assert_eq!(problem.status_code, StatusCode::PRECONDITION_REQUIRED);
    let body = serde_json::to_value(&problem.body).expect("problem body");
    assert_eq!(body["error_code"], "STEP_UP_REQUIRED", "{body}");
    assert_eq!(body["action"], "manage_second_factors", "{body}");
}

#[test]
fn internal_failures_do_not_leak_their_cause() {
    let problem = Problem::from(PasskeyError::InvalidStoredState {
        user_id: 7,
        reason: "passkey 3 cannot be decoded: trailing characters".to_string(),
    });
    assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
    let body = serde_json::to_value(&problem.body).expect("problem body");
    assert!(!body.to_string().contains("trailing characters"), "{body}");
}

#[tokio::test]
async fn the_first_passkey_turns_two_factor_on() {
    let Some(env) = env(Some(ORIGIN)).await else {
        return;
    };
    let (user, cookie) = signed_in_user(&env).await;
    let other_session = session_cookie(&env.state, user.id).await;
    let mut laptop = device();

    let (status, body) = register(&env, &cookie, &mut laptop, "  Laptop  ", None).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["passkey"]["name"], "Laptop");
    assert!(
        body["passkey"]["created_at"]
            .as_str()
            .is_some_and(|at| at.ends_with('Z')),
        "{body}"
    );
    assert_eq!(
        body["recovery_codes"].as_array().map(Vec::len),
        Some(8),
        "the first factor comes with recovery codes: {body}"
    );

    let summary = second_factors(&env, &cookie).await;
    assert_eq!(summary["mfa_enabled"], true, "{summary}");
    assert_eq!(summary["totp_enabled"], false, "{summary}");
    assert_eq!(summary["passkey_count"], 1, "{summary}");
    assert_eq!(summary["recovery_codes_remaining"], 8, "{summary}");
    assert_eq!(summary["passkeys"]["configured"], true, "{summary}");
    assert_eq!(summary["passkeys"]["rp_id"], "console.example.test");

    let (status, list) = send(
        &env.app,
        "GET",
        "/users/me/mfa/passkeys",
        Some(("cookie", &cookie)),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["passkeys"].as_array().map(Vec::len), Some(1));
    assert!(
        list["passkeys"][0].get("credential").is_none(),
        "the stored credential record is never returned: {list}"
    );

    // A session opened before the account had a second factor must not
    // keep working as if it had passed one.
    let (status, _) = send(
        &env.app,
        "GET",
        "/users/me/mfa",
        Some(("cookie", &other_session)),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// A new installation's rule for sensitive actions waits for an
/// administrator with a second factor. A passkey is one: an administrator's
/// first passkey turns the rule on and says so in the audit log, and the
/// passkey of somebody who is no administrator does not.
#[tokio::test]
async fn an_administrators_first_passkey_turns_the_awaited_rule_on() {
    use sea_orm::TransactionTrait;
    let Some(env) = env(Some(ORIGIN)).await else {
        return;
    };
    let audit = Arc::new(crate::http_test_support::RecordingAudit::default());
    let state = crate::http_test_support::recording_auth_state(env.db.clone(), audit.clone());
    let env = Env {
        app: router(state.clone(), env.db.clone()),
        state,
        ..env
    };
    let db = env.db.as_ref();

    let admin = insert_user(db, "passkey-admin@example.com").await;
    let transaction = db.begin().await.expect("begin");
    assert!(
        temps_config::store_new_installation_rules(&transaction, admin.id)
            .await
            .expect("store the rules of a new installation")
    );
    transaction.commit().await.expect("commit");
    env.state
        .user_service
        .initialize_roles()
        .await
        .expect("seed roles");
    let admin_role = temps_entities::roles::Entity::find()
        .filter(
            temps_entities::roles::Column::Name.eq(temps_entities::types::RoleType::Admin.as_str()),
        )
        .one(db)
        .await
        .expect("query roles")
        .expect("admin role seeded");
    env.state
        .user_service
        .assign_role_to_user(admin.id, admin_role.id)
        .await
        .expect("assign the admin role");
    let member = insert_user(db, "passkey-member@example.com").await;

    for (person, on) in [(member, false), (admin, true)] {
        let cookie = session_cookie(&env.state, person.id).await;
        let (status, body) = register(&env, &cookie, &mut device(), "Laptop", None).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");

        let settings = crate::auth_service::get_settings_on(db)
            .await
            .expect("read settings");
        assert_eq!(settings.require_mfa_for_sensitive_actions, on);
        assert_eq!(settings.second_factor_awaits_administrator, !on);
        let recorded: Vec<_> = audit
            .events()
            .into_iter()
            .filter(|event| event.operation_type == "SECOND_FACTOR_RULE_TURNED_ON")
            .map(|event| event.user_id)
            .collect();
        assert_eq!(recorded, if on { vec![Some(person.id)] } else { vec![] });
    }
}

#[tokio::test]
async fn a_passkey_completes_the_sign_in_challenge() {
    let Some(env) = env(Some(ORIGIN)).await else {
        return;
    };
    let (user, cookie) = signed_in_user(&env).await;
    let mut laptop = device();
    let (status, body) = register(&env, &cookie, &mut laptop, "Laptop", None).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let challenge = mfa_challenge_cookie(&env.state, user.id).await;
    let (status, methods) = send(
        &env.app,
        "GET",
        "/auth/verify-mfa/methods",
        Some(("cookie", &challenge)),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{methods}");
    assert_eq!(methods["passkey"], true, "{methods}");
    assert_eq!(methods["totp"], false, "{methods}");
    assert_eq!(methods["recovery_code"], true, "{methods}");

    let answer = assertion(
        &env,
        "/auth/verify-mfa/passkey/options",
        &challenge,
        &mut laptop,
    )
    .await;
    let (status, body) = send(
        &env.app,
        "POST",
        "/auth/verify-mfa/passkey",
        Some(("cookie", &challenge)),
        Some(answer.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let stored = user_passkeys::Entity::find()
        .filter(user_passkeys::Column::UserId.eq(user.id))
        .one(env.db.as_ref())
        .await
        .unwrap()
        .expect("the passkey row");
    assert!(stored.last_used_at.is_some(), "the use is recorded");

    // The pending sign-in is gone, so the same answer opens nothing more.
    let (status, body) = send(
        &env.app,
        "POST",
        "/auth/verify-mfa/passkey",
        Some(("cookie", &challenge)),
        Some(answer),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error_code"], "MFA_CHALLENGE_ENDED", "{body}");
}

#[tokio::test]
async fn a_recovery_code_signs_in_an_account_whose_only_factor_is_a_passkey() {
    let Some(env) = env(Some(ORIGIN)).await else {
        return;
    };
    let (user, cookie) = signed_in_user(&env).await;
    let mut laptop = device();
    let (status, body) = register(&env, &cookie, &mut laptop, "Laptop", None).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let recovery_code = body["recovery_codes"][0]
        .as_str()
        .expect("a recovery code")
        .to_string();

    let challenge = mfa_challenge_cookie(&env.state, user.id).await;
    let (status, body) = send(
        &env.app,
        "POST",
        "/auth/verify-mfa",
        Some(("cookie", &challenge)),
        Some(json!({ "code": recovery_code })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    // The code is spent: the session that enrolled sees one fewer left.
    let summary = second_factors(&env, &cookie).await;
    assert_eq!(summary["recovery_codes_remaining"], 7, "{summary}");
}

#[tokio::test]
async fn changing_the_factors_of_an_enrolled_account_needs_a_verified_session() {
    let Some(env) = env(Some(ORIGIN)).await else {
        return;
    };
    let (_user, cookie) = signed_in_user(&env).await;
    let mut laptop = device();
    let mut phone = device();
    let (status, body) = register(&env, &cookie, &mut laptop, "Laptop", None).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let laptop_id = body["passkey"]["id"].as_i64().expect("passkey id");

    // Holding the session is not enough to add or remove a factor.
    let (status, body) = register(&env, &cookie, &mut phone, "Phone", None).await;
    assert_eq!(status, StatusCode::PRECONDITION_REQUIRED, "{body}");
    assert_eq!(body["error_code"], "STEP_UP_REQUIRED", "{body}");
    let (status, body) = send(
        &env.app,
        "DELETE",
        &format!("/users/me/mfa/passkeys/{laptop_id}"),
        Some(("cookie", &cookie)),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_REQUIRED, "{body}");
    let (status, body) = send(
        &env.app,
        "DELETE",
        "/users/me/mfa",
        Some(("cookie", &cookie)),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_REQUIRED, "{body}");

    let (status, body) = step_up(&env, &cookie, &mut laptop).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["expires_at"].is_string(), "{body}");

    let (status, body) = register(&env, &cookie, &mut phone, "Phone", None).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert!(
        body["recovery_codes"].is_null(),
        "a further factor keeps the codes issued with the first: {body}"
    );
    let phone_id = body["passkey"]["id"].as_i64().expect("passkey id");

    let (status, body) = send(
        &env.app,
        "PATCH",
        &format!("/users/me/mfa/passkeys/{phone_id}"),
        Some(("cookie", &cookie)),
        Some(json!({ "name": "Work phone" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "Work phone");

    let (status, body) = send(
        &env.app,
        "DELETE",
        &format!("/users/me/mfa/passkeys/{laptop_id}"),
        Some(("cookie", &cookie)),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    // The last factor is not removed piecemeal: that would silently turn
    // two-factor authentication off and strand the recovery codes.
    let (status, body) = send(
        &env.app,
        "DELETE",
        &format!("/users/me/mfa/passkeys/{phone_id}"),
        Some(("cookie", &cookie)),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error_code"], "LAST_SECOND_FACTOR", "{body}");

    let (status, body) = send(
        &env.app,
        "DELETE",
        "/users/me/mfa",
        Some(("cookie", &cookie)),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let summary = second_factors(&env, &cookie).await;
    assert_eq!(summary["mfa_enabled"], false, "{summary}");
    assert_eq!(summary["passkey_count"], 0, "{summary}");
    assert_eq!(summary["recovery_codes_remaining"], 0, "{summary}");
}

#[tokio::test]
async fn a_passkey_answer_is_single_use_and_a_bad_one_counts_as_a_failure() {
    let Some(env) = env(Some(ORIGIN)).await else {
        return;
    };
    let (user, cookie) = signed_in_user(&env).await;
    let mut laptop = device();
    let (status, body) = register(&env, &cookie, &mut laptop, "Laptop", None).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // A signature that does not verify is a failed attempt like a wrong
    // code, and the challenge it answered is spent.
    let mut forged = assertion(&env, "/auth/step-up/passkey/options", &cookie, &mut laptop).await;
    forged["credential"]["response"]["signature"] = json!("AAAAAAAAAAAAAAAAAAAAAA");
    let (status, body) = send(
        &env.app,
        "POST",
        "/auth/step-up/passkey",
        Some(("cookie", &cookie)),
        Some(forged),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error_code"], "STEP_UP_PASSKEY_INVALID", "{body}");
    let guard = user_mfa_guards::Entity::find_by_id(user.id)
        .one(env.db.as_ref())
        .await
        .unwrap()
        .expect("the failure is recorded");
    assert_eq!(guard.failed_attempts, 1);

    let answer = assertion(&env, "/auth/step-up/passkey/options", &cookie, &mut laptop).await;
    let (status, body) = send(
        &env.app,
        "POST",
        "/auth/step-up/passkey",
        Some(("cookie", &cookie)),
        Some(answer.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let guard = user_mfa_guards::Entity::find_by_id(user.id)
        .one(env.db.as_ref())
        .await
        .unwrap()
        .expect("the guard row");
    assert_eq!(guard.failed_attempts, 0, "a success clears the counter");

    let (status, body) = send(
        &env.app,
        "POST",
        "/auth/step-up/passkey",
        Some(("cookie", &cookie)),
        Some(answer),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error_code"], "PASSKEY_CHALLENGE_EXPIRED", "{body}");
}

#[tokio::test]
async fn an_authenticator_app_can_be_added_to_and_removed_from_a_passkey_account() {
    let Some(env) = env(Some(ORIGIN)).await else {
        return;
    };
    let (user, cookie) = signed_in_user(&env).await;
    let mut laptop = device();
    let (status, body) = register(&env, &cookie, &mut laptop, "Laptop", None).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (status, body) = send(
        &env.app,
        "POST",
        "/users/me/mfa/setup",
        Some(("cookie", &cookie)),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_REQUIRED, "{body}");

    let (status, body) = step_up(&env, &cookie, &mut laptop).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, setup) = send(
        &env.app,
        "POST",
        "/users/me/mfa/setup",
        Some(("cookie", &cookie)),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{setup}");
    assert_eq!(
        setup["recovery_codes"].as_array().map(Vec::len),
        Some(0),
        "the account keeps the recovery codes it already has: {setup}"
    );
    // Not confirmed yet: the account still has exactly one factor.
    let summary = second_factors(&env, &cookie).await;
    assert_eq!(summary["totp_enabled"], false, "{summary}");

    let secret = setup["secret_key"].as_str().expect("secret");
    let code = crate::mfa_guard::test_support::code_at(secret, Utc::now());

    // The pending seed is the account's. A browser that did not verify a
    // factor the account already has cannot confirm it, even with a right
    // code, and the code is not spent on the attempt.
    let other = another_session(&env, user.id).await;
    let (status, body) = send(
        &env.app,
        "POST",
        "/users/me/mfa/verify",
        Some(("cookie", &other)),
        Some(json!({ "code": code })),
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_REQUIRED, "{body}");
    assert_eq!(body["error_code"], "STEP_UP_REQUIRED", "{body}");
    let summary = second_factors(&env, &cookie).await;
    assert_eq!(summary["totp_enabled"], false, "{summary}");

    let (status, body) = send(
        &env.app,
        "POST",
        "/users/me/mfa/verify",
        Some(("cookie", &cookie)),
        Some(json!({ "code": code })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let summary = second_factors(&env, &cookie).await;
    assert_eq!(summary["totp_enabled"], true, "{summary}");
    assert_eq!(summary["passkey_count"], 1, "{summary}");
    assert_eq!(summary["recovery_codes_remaining"], 8, "{summary}");

    let challenge = mfa_challenge_cookie(&env.state, user.id).await;
    let (_, methods) = send(
        &env.app,
        "GET",
        "/auth/verify-mfa/methods",
        Some(("cookie", &challenge)),
        None,
    )
    .await;
    assert_eq!(methods["totp"], true, "{methods}");
    assert_eq!(methods["passkey"], true, "{methods}");

    let (status, body) = send(
        &env.app,
        "DELETE",
        "/users/me/mfa/totp",
        Some(("cookie", &cookie)),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let summary = second_factors(&env, &cookie).await;
    assert_eq!(summary["mfa_enabled"], true, "{summary}");
    assert_eq!(summary["totp_enabled"], false, "{summary}");

    let (status, body) = send(
        &env.app,
        "DELETE",
        "/users/me/mfa/totp",
        Some(("cookie", &cookie)),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn the_first_passkey_asks_for_the_account_password() {
    let Some(env) = env(Some(ORIGIN)).await else {
        return;
    };
    let (user, cookie) = signed_in_user(&env).await;
    let mut update: users::ActiveModel = user.into();
    update.password_hash = Set(Some(
        argon2::Argon2::default()
            .hash_password(b"correct horse battery staple")
            .unwrap()
            .to_string(),
    ));
    update.update(env.db.as_ref()).await.unwrap();
    let mut laptop = device();

    let (status, body) = register(&env, &cookie, &mut laptop, "Laptop", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = register(&env, &cookie, &mut laptop, "Laptop", Some("guess")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    let (status, body) = register(
        &env,
        &cookie,
        &mut laptop,
        "Laptop",
        Some("correct horse battery staple"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

/// A passkey has no code to type, so a password change without one is
/// answered with the step-up challenge, and goes through from the session
/// that verified its passkey. Another session of the account is still asked.
#[tokio::test]
async fn a_password_change_on_a_passkey_account_needs_a_verified_session() {
    const OLD: &str = "correct horse battery staple";
    let Some(env) = env(Some(ORIGIN)).await else {
        return;
    };
    let (user, cookie) = signed_in_user(&env).await;
    let user_id = user.id;
    let mut update: users::ActiveModel = user.into();
    update.password_hash = Set(Some(
        argon2::Argon2::default()
            .hash_password(OLD.as_bytes())
            .unwrap()
            .to_string(),
    ));
    let old_hash = update.update(env.db.as_ref()).await.unwrap().password_hash;
    let mut laptop = device();
    let (status, body) = register(&env, &cookie, &mut laptop, "Laptop", Some(OLD)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let change = |cookie: String| {
        let app = env.app.clone();
        async move {
            send(
                &app,
                "POST",
                "/users/me/password",
                Some(("cookie", &cookie)),
                Some(json!({
                    "current_password": OLD,
                    "new_password": "Another-passw0rd-for-tests",
                })),
            )
            .await
        }
    };
    let stored_hash = || async {
        users::Entity::find_by_id(user_id)
            .one(env.db.as_ref())
            .await
            .unwrap()
            .expect("the user")
            .password_hash
    };

    // The right password alone does not change it.
    let (status, body) = change(cookie.clone()).await;
    assert_eq!(status, StatusCode::PRECONDITION_REQUIRED, "{body}");
    assert_eq!(body["error_code"], "STEP_UP_REQUIRED", "{body}");
    assert_eq!(stored_hash().await, old_hash);

    // Another browser of the account, signed in with the second factor
    // before this one verifies.
    let other = another_session(&env, user_id).await;

    let (status, body) = step_up(&env, &cookie, &mut laptop).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The verification belongs to the session that made it.
    let (status, body) = change(other).await;
    assert_eq!(status, StatusCode::PRECONDITION_REQUIRED, "{body}");
    assert_eq!(stored_hash().await, old_hash);

    let (status, body) = change(cookie.clone()).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_ne!(stored_hash().await, old_hash);
}

/// Once an account has a second factor, that factor is what confirms a
/// change to its factors. The console never asks such an account for its
/// password again, so setup must not demand one.
#[tokio::test]
async fn adding_an_authenticator_app_to_a_passkey_account_needs_no_password() {
    let Some(env) = env(Some(ORIGIN)).await else {
        return;
    };
    let (user, cookie) = signed_in_user(&env).await;
    let mut update: users::ActiveModel = user.into();
    update.password_hash = Set(Some(
        argon2::Argon2::default()
            .hash_password(b"correct horse battery staple")
            .unwrap()
            .to_string(),
    ));
    update.update(env.db.as_ref()).await.unwrap();
    let mut laptop = device();
    let (status, body) = register(
        &env,
        &cookie,
        &mut laptop,
        "Laptop",
        Some("correct horse battery staple"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // The password alone does not stand in for the second factor.
    let (status, body) = send(
        &env.app,
        "POST",
        "/users/me/mfa/setup",
        Some(("cookie", &cookie)),
        Some(json!({ "current_password": "correct horse battery staple" })),
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_REQUIRED, "{body}");

    let (status, body) = step_up(&env, &cookie, &mut laptop).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, setup) = send(
        &env.app,
        "POST",
        "/users/me/mfa/setup",
        Some(("cookie", &cookie)),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{setup}");
    assert!(setup["secret_key"].as_str().is_some(), "{setup}");
}

#[tokio::test]
async fn an_instance_without_a_usable_address_explains_what_is_missing() {
    let Some(env) = env(None).await else {
        return;
    };
    let (_user, cookie) = signed_in_user(&env).await;

    let summary = second_factors(&env, &cookie).await;
    assert_eq!(summary["passkeys"]["configured"], false, "{summary}");
    assert_eq!(summary["passkeys"]["setup_path"], "/settings", "{summary}");
    assert!(
        summary["passkeys"]["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("external URL")),
        "{summary}"
    );

    let (status, body) = send(
        &env.app,
        "POST",
        "/users/me/mfa/passkeys/options",
        Some(("cookie", &cookie)),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error_code"], "PASSKEYS_UNAVAILABLE", "{body}");
    assert_eq!(body["setup_path"], "/settings", "{body}");
}

#[tokio::test]
async fn passkey_management_requires_authentication() {
    let Some(env) = env(Some(ORIGIN)).await else {
        return;
    };
    // No session at all: the routes sit behind authentication.
    let (status, _) = send(&env.app, "GET", "/users/me/mfa/passkeys", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = send(
        &env.app,
        "POST",
        "/users/me/mfa/passkeys/options",
        None,
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}
