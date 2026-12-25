// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use chrono::Duration;
use sea_orm::{DatabaseBackend, MockDatabase};
use temps_entities::users;

fn test_user() -> users::Model {
    let now = Utc::now();
    users::Model {
        id: 7,
        name: "CLI Approver".to_string(),
        email: "approver@example.com".to_string(),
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

#[test]
fn browser_session_required_rejects_machine_credentials() {
    // require_browser_session is the endpoint's own authorization check,
    // independent of step-up policy — it must reject every non-session
    // principal even though require_cli_device_approval (the step-up
    // layer) now allows machine credentials through by policy.
    let api_key_auth = crate::AuthContext::new_api_key(
        test_user(),
        Some(Role::Admin),
        None,
        "automation".to_string(),
        9,
    );
    require_browser_session(&api_key_auth).expect_err("API keys must not approve device logins");

    let cli_token_auth = crate::AuthContext::new_cli_token(test_user(), Role::Admin);
    require_browser_session(&cli_token_auth)
        .expect_err("CLI tokens must not approve device logins");

    let deployment_token_auth = crate::AuthContext::new_deployment_token(
        1,
        None,
        None,
        2,
        "deploy-token".to_string(),
        vec![],
    );
    require_browser_session(&deployment_token_auth)
        .expect_err("deployment tokens must not approve device logins");
}

#[test]
fn browser_session_required_allows_session() {
    let session_auth = crate::AuthContext::new_persisted_session(test_user(), Role::Admin, 11);
    require_browser_session(&session_auth).expect("browser sessions may approve");
}

#[tokio::test]
async fn api_key_bypasses_step_up_for_device_session_approval() {
    // Machine credentials (API keys, CLI tokens, deployment tokens) skip
    // step-up entirely rather than being denied — see the doc comment on
    // DefaultSensitiveActionAuthorizer for the full rationale. This test
    // verifies that an API key is allowed through (not blocked with
    // FORBIDDEN) so that automation workflows are not silently broken when
    // new gated endpoints are added. `require_mfa_for_sensitive_actions` is
    // off, as on an instance that never saved settings.
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<temps_entities::settings::Model>::new()])
            .into_connection(),
    );
    let authorizer = crate::DefaultSensitiveActionAuthorizer::new(db);
    let auth = crate::AuthContext::new_api_key(
        test_user(),
        Some(Role::Admin),
        None,
        "automation".to_string(),
        9,
    );

    require_cli_device_approval(&authorizer, &auth)
        .await
        .expect("machine credentials must bypass step-up, not be denied");
}

#[test]
fn user_code_is_dashed_eight_plus_dash() {
    for _ in 0..200 {
        let c = generate_user_code();
        assert_eq!(c.len(), 9, "got {:?}", c);
        assert_eq!(&c[4..5], "-");
        // No ambiguous characters.
        for ch in c.chars() {
            if ch == '-' {
                continue;
            }
            assert!(
                !matches!(ch, '0' | 'O' | '1' | 'I' | 'L'),
                "ambiguous char {ch} in {c}"
            );
        }
    }
}

#[test]
fn device_code_is_64_hex_chars() {
    let c = generate_device_code();
    assert_eq!(c.len(), 64);
    assert!(c.chars().all(|ch| ch.is_ascii_hexdigit()));
}

#[test]
fn effective_status_folds_in_expiry() {
    let past = Utc::now() - Duration::seconds(1);
    let future = Utc::now() + Duration::hours(1);
    assert_eq!(effective_status(status::PENDING, past), "expired");
    assert_eq!(effective_status(status::PENDING, future), status::PENDING);
    // Already-resolved statuses pass through regardless of expiry.
    assert_eq!(effective_status(status::APPROVED, past), status::APPROVED);
    assert_eq!(effective_status(status::DENIED, past), status::DENIED);
}

#[test]
fn sanitize_client_name_trims_control_chars_and_bounds_length() {
    assert_eq!(
        sanitize_client_name(Some("dviejo-mac.local")).as_deref(),
        Some("dviejo-mac.local")
    );
    assert_eq!(sanitize_client_name(Some("")), None);
    assert_eq!(sanitize_client_name(None), None);
    // Control characters are stripped.
    assert_eq!(
        sanitize_client_name(Some("host\u{0007}name\u{0000}")).as_deref(),
        Some("hostname")
    );
    // Length is clamped.
    let long = "x".repeat(500);
    let cleaned = sanitize_client_name(Some(&long)).unwrap();
    assert!(cleaned.len() <= 128);
}

#[test]
fn cli_device_flow_error_status_codes() {
    let p: Problem = CliDeviceFlowError::NotFound {
        user_code: "ABCD-1234".into(),
    }
    .into();
    assert_eq!(p.status_code, StatusCode::NOT_FOUND);
    assert_eq!(
        p.body.get("error_code"),
        Some(&serde_json::json!("CLI_DEVICE_SESSION_NOT_FOUND"))
    );

    let p: Problem = CliDeviceFlowError::AlreadyResolved {
        user_code: "ABCD-1234".into(),
        status: "approved".into(),
        action: "approve".into(),
    }
    .into();
    assert_eq!(p.status_code, StatusCode::CONFLICT);

    let p: Problem = CliDeviceFlowError::Expired {
        user_code: "ABCD-1234".into(),
    }
    .into();
    assert_eq!(p.status_code, StatusCode::GONE);
    assert_eq!(
        p.body.get("error_code"),
        Some(&serde_json::json!("CLI_DEVICE_SESSION_EXPIRED"))
    );

    let p: Problem = CliDeviceFlowError::NoRoleAssigned { user_id: 7 }.into();
    assert_eq!(p.status_code, StatusCode::FORBIDDEN);

    // Encryption/decryption failures from the 0.1.0 hardening pass —
    // both must be 500. Returning anything more specific would leak
    // crypto state to the CLI/browser.
    let p: Problem = CliDeviceFlowError::EncryptionFailed {
        user_id: 7,
        reason: "ciphertext too large".into(),
    }
    .into();
    assert_eq!(p.status_code, StatusCode::INTERNAL_SERVER_ERROR);

    let p: Problem = CliDeviceFlowError::DecryptionFailed {
        session_id: 42,
        reason: "tag mismatch".into(),
    }
    .into();
    assert_eq!(p.status_code, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn approved_credential_is_claimed_under_an_exclusive_row_lock() {
    let now = Utc::now();
    let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
        "test-master-key-for-cli-device-delivery",
    ));
    let plaintext = "tk_abcdefghijklmnopqrstuvwxyz0123456789abcd";
    let ciphertext = encryption_service
        .encrypt_string(plaintext)
        .expect("encrypt test credential");
    let session = temps_entities::cli_login_sessions::Model {
        id: 42,
        device_code: "device-code".to_string(),
        user_code: "ABCD-1234".to_string(),
        status: status::APPROVED.to_string(),
        user_id: Some(7),
        api_key_id: Some(9),
        api_key_plaintext: Some(ciphertext),
        client_name: Some("test-client".to_string()),
        requested_ip: Some("127.0.0.1".to_string()),
        expires_at: now + Duration::minutes(5),
        last_polled_at: None,
        approved_at: Some(now),
        denied_at: None,
        created_at: now,
        updated_at: now,
    };
    let api_key = temps_entities::api_keys::Model {
        allowed_cidrs: None,
        project_id: None,
        environment_id: None,
        bundle_id: None,
        id: 9,
        name: "CLI login".to_string(),
        key_hash: "hash".to_string(),
        key_prefix: "tk_abcde".to_string(),
        user_id: 7,
        created_by_user_id: None,
        role_type: "admin".to_string(),
        permissions: None,
        is_active: true,
        expires_at: Some(now + Duration::days(90)),
        last_used_at: None,
        rotated_at: None,
        created_at: now,
        updated_at: now,
        service_id: None,
    };
    let mut consumed_session = session.clone();
    consumed_session.api_key_plaintext = None;
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![session.clone()]])
            .append_query_results([vec![consumed_session]])
            .append_query_results([vec![test_user()]])
            .append_query_results([vec![api_key]])
            .into_connection(),
    );

    let Json(response) = deliver_approved(&db, &encryption_service, session)
        .await
        .expect("deliver approved credential");
    assert!(matches!(
        response,
        CliDevicePollResponse::Approved { api_key, .. } if api_key == plaintext
    ));

    let db = Arc::try_unwrap(db).expect("release mock database");
    let log = db.into_transaction_log();
    assert_eq!(log.len(), 1, "credential claim must use one transaction");
    let statements = log[0].statements();
    assert!(
        statements
            .iter()
            .any(|statement| statement.sql.contains("FOR UPDATE")),
        "credential claim must lock the device session row"
    );
    assert!(statements.iter().any(|statement| {
        statement.sql.starts_with("UPDATE \"cli_login_sessions\"")
            && statement.sql.contains("api_key_plaintext")
    }));
}

/// Regression test for the 0.1.0 hardening pass.
///
/// Before the fix, the CLI device flow stored the freshly-minted API
/// key as plaintext in `cli_login_sessions.api_key_plaintext`. A
/// snapshot of the DB (leaked backup, future SQLi, nosy DBA) would
/// yield directly-usable API tokens.
///
/// The fix is: encrypt with `EncryptionService` before persisting,
/// decrypt only when delivering to the polling CLI. This test pins
/// the round-trip invariant AND asserts that the ciphertext does NOT
/// contain the plaintext token — so a future refactor can't
/// accidentally regress to plaintext storage.
#[test]
fn api_key_encryption_round_trips_and_hides_plaintext() {
    let svc = temps_core::EncryptionService::new_from_password(
        "test-master-key-for-cli-device-blocker-tests",
    );
    // Realistic-shaped API key (40-char `tk_` prefix is the production
    // format — see apikey_service.rs).
    let plaintext = "tk_abcdefghijklmnopqrstuvwxyz0123456789abcd";

    let ciphertext = svc.encrypt_string(plaintext).expect("encrypt");
    assert_ne!(
        ciphertext, plaintext,
        "ciphertext must differ from plaintext"
    );
    assert!(
        !ciphertext.contains(plaintext),
        "ciphertext must not contain the plaintext substring; got {ciphertext:?}"
    );
    // Crude entropy check: AES-256-GCM + base64 produces a
    // non-trivially longer output. If somebody silently swaps
    // EncryptionService for a no-op shim, the length collapses.
    assert!(
        ciphertext.len() >= plaintext.len() + 16,
        "ciphertext suspiciously short: {} vs {}",
        ciphertext.len(),
        plaintext.len()
    );

    let decrypted = svc.decrypt_string(&ciphertext).expect("decrypt");
    assert_eq!(decrypted, plaintext, "round-trip must be lossless");
}

/// Pins the AES-GCM authentication property: a tampered ciphertext
/// must NOT decrypt to anything. Important because the CLI flow
/// trusts whatever it reads back from the DB — if a DBA flipped a
/// byte, we must fail closed rather than hand the CLI a corrupted
/// "token".
#[test]
fn api_key_ciphertext_is_aead_authenticated() {
    let svc = temps_core::EncryptionService::new_from_password(
        "test-master-key-for-cli-device-blocker-tests",
    );
    let plaintext = "tk_abcdefghijklmnopqrstuvwxyz0123456789abcd";
    let mut ciphertext = svc.encrypt_string(plaintext).expect("encrypt");
    // Flip a character somewhere past the IV/nonce prefix.
    let mid = ciphertext.len() / 2;
    let orig = ciphertext.chars().nth(mid).unwrap();
    let replacement = if orig == 'A' { 'B' } else { 'A' };
    ciphertext.replace_range(mid..mid + 1, &replacement.to_string());

    let result = svc.decrypt_string(&ciphertext);
    assert!(
        result.is_err(),
        "tampered ciphertext must NOT decrypt, got Ok({:?})",
        result.ok()
    );
}

/// End-to-end over the production auth middleware and routes: an admin's
/// `temps login` (device flow) key and a hand-minted admin key must both
/// stop working as admin once the owner is demoted, while a key that
/// never exceeded the owner keeps working and CLI logout still revokes.
mod owner_demotion_http {
    use super::*;
    use crate::http_test_support::{auth_state, insert_user, router, send, session_cookie};
    use temps_entities::types::RoleType;
    use temps_test_utils::TestDatabase;

    #[tokio::test]
    async fn admin_and_cli_device_keys_lose_admin_access_after_demotion() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping test: {error}");
                return;
            }
            Err(error) => panic!("test database setup failed: {error}"),
        };
        let db = test_db.db.clone();
        let state = auth_state(db.clone());
        let app = router(state.clone(), db.clone());

        state.user_service.initialize_roles().await.unwrap();
        let actor = insert_user(&db, &format!("actor-{}@example.com", uuid::Uuid::new_v4())).await;
        let owner = insert_user(&db, &format!("owner-{}@example.com", uuid::Uuid::new_v4())).await;
        for (user_id, role) in [
            (actor.id, RoleType::Admin),
            (owner.id, RoleType::Admin),
            (owner.id, RoleType::User),
        ] {
            state
                .user_service
                .assign_role_by_type(user_id, role)
                .await
                .unwrap();
        }
        let actor_cookie = session_cookie(&state, actor.id).await;
        let owner_cookie = session_cookie(&state, owner.id).await;

        // `temps login`: start, approve in the browser session, poll.
        let (status, started) = send(
            &app,
            "POST",
            "/auth/cli/device/start",
            None,
            Some(serde_json::json!({ "client_name": "test-host" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "device start: {started}");
        let (status, approved) = send(
            &app,
            "POST",
            "/auth/cli/device/approve",
            Some(("cookie", &owner_cookie)),
            Some(serde_json::json!({ "user_code": started["user_code"] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "device approve: {approved}");
        let (status, polled) = send(
            &app,
            "POST",
            "/auth/cli/device/poll",
            None,
            Some(serde_json::json!({ "device_code": started["device_code"] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "device poll: {polled}");
        assert_eq!(polled["status"], "approved");
        assert_eq!(polled["role"], "admin");
        let cli_key = format!("Bearer {}", polled["api_key"].as_str().unwrap());

        let mint = |name: &str, role: &str| CreateApiKeyRequest {
            allowed_cidrs: None,
            project_id: None,
            environment_id: None,
            name: name.to_string(),
            role_type: role.to_string(),
            permissions: None,
            expires_at: None,
        };
        let admin_key = format!(
            "Bearer {}",
            state
                .api_key_service
                .create_api_key(owner.id, mint("admin-key", "admin"))
                .await
                .unwrap()
                .api_key
        );
        let user_key = format!(
            "Bearer {}",
            state
                .api_key_service
                .create_api_key(owner.id, mint("user-key", "user"))
                .await
                .unwrap()
                .api_key
        );

        // Admin-only listing works for both admin-role keys before demotion.
        for key in [&cli_key, &admin_key] {
            let (status, body) =
                send(&app, "GET", "/users", Some(("authorization", key)), None).await;
            assert_eq!(status, StatusCode::OK, "before demotion: {body}");
        }

        let (status, body) = send(
            &app,
            "DELETE",
            &format!("/users/{}/roles/admin", owner.id),
            Some(("cookie", &actor_cookie)),
            None,
        )
        .await;
        assert!(status.is_success(), "demotion failed: {status} {body}");

        for key in [&cli_key, &admin_key] {
            let (status, body) =
                send(&app, "GET", "/users", Some(("authorization", key)), None).await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "a demoted owner's admin key must lose admin access: {body}"
            );
        }

        // The key that never exceeded the owner is unaffected, and every
        // key still authenticates as the owner.
        for key in [&user_key, &cli_key, &admin_key] {
            let (status, body) =
                send(&app, "GET", "/user/me", Some(("authorization", key)), None).await;
            assert_eq!(
                status,
                StatusCode::OK,
                "key must still authenticate: {body}"
            );
        }

        // `temps logout` still revokes the (now capped) CLI key.
        let (status, body) = send(
            &app,
            "POST",
            "/auth/cli/logout",
            Some(("authorization", &cli_key)),
            None,
        )
        .await;
        assert!(status.is_success(), "cli logout: {status} {body}");
        let (status, _) = send(
            &app,
            "GET",
            "/user/me",
            Some(("authorization", &cli_key)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    /// Approving a device login mints an API key with the approver's
    /// role. It is audited as a key creation, not only as a login, so an
    /// administrator key reaches the audit trail (and the security
    /// notifications) as what it is, without the key itself.
    #[tokio::test]
    async fn approving_a_device_login_audits_the_minted_key_without_its_secret() {
        let mut test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping test: {error}");
                return;
            }
            Err(error) => panic!("test database setup failed: {error}"),
        };
        let db = test_db.db.clone();
        let audit = Arc::new(crate::http_test_support::RecordingAudit::default());
        let state = crate::http_test_support::auth_state_with_audit(db.clone(), audit.clone());
        let app = router(state.clone(), db.clone());
        state.user_service.initialize_roles().await.unwrap();
        let admin = insert_user(&db, &format!("admin-{}@example.com", uuid::Uuid::new_v4())).await;
        state
            .user_service
            .assign_role_by_type(admin.id, RoleType::Admin)
            .await
            .unwrap();
        let cookie = session_cookie(&state, admin.id).await;

        let (status, started) = send(
            &app,
            "POST",
            "/auth/cli/device/start",
            None,
            Some(serde_json::json!({ "client_name": "test-host" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "device start: {started}");
        let (status, approved) = send(
            &app,
            "POST",
            "/auth/cli/device/approve",
            Some(("cookie", &cookie)),
            Some(serde_json::json!({ "user_code": started["user_code"] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "device approve: {approved}");
        let (status, polled) = send(
            &app,
            "POST",
            "/auth/cli/device/poll",
            None,
            Some(serde_json::json!({ "device_code": started["device_code"] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "device poll: {polled}");
        let minted = polled["api_key"].as_str().unwrap().to_string();

        let events = audit.payloads();
        let (_, key_audit) = events
            .iter()
            .find(|(operation, _)| operation == "API_KEY_CREATED")
            .unwrap_or_else(|| panic!("no API_KEY_CREATED in {events:?}"));
        assert_eq!(key_audit["owner_user_id"], admin.id);
        assert_eq!(key_audit["context"]["user_id"], admin.id);
        assert_eq!(key_audit["role_type"], "admin");
        assert!(key_audit["api_key_id"].as_i64().is_some());
        assert!(
            !key_audit.to_string().contains(&minted),
            "the audit row must not carry the minted key: {key_audit}"
        );
        // The approval is recorded under the login operation, but the
        // approver was signed in already: of the two records only the key
        // is a security event.
        let security_event = |wanted: &str| {
            let (operation, payload) = events
                .iter()
                .find(|(operation, _)| operation == wanted)
                .unwrap_or_else(|| panic!("no {wanted} in {events:?}"));
            temps_core::security_events::classify_security_event(
                operation,
                Some(admin.id),
                &payload.to_string(),
            )
            .unwrap()
            .map(|matched| matched.rule.key)
        };
        assert_eq!(security_event("LOGIN_SUCCESS"), None);
        assert_eq!(
            security_event("API_KEY_CREATED"),
            Some("administrator_api_key_created")
        );
        test_db.cleanup().await;
    }

    /// The key exists from the moment it is minted, so its record is
    /// written then: a step after it that fails (here the device-session
    /// update) leaves the key behind, never unrecorded.
    #[tokio::test]
    async fn a_device_approval_that_fails_after_minting_still_audits_the_key() {
        use sea_orm::ConnectionTrait;

        let mut test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping test: {error}");
                return;
            }
            Err(error) => panic!("test database setup failed: {error}"),
        };
        let db = test_db.db.clone();
        let audit = Arc::new(crate::http_test_support::RecordingAudit::default());
        let state = crate::http_test_support::auth_state_with_audit(db.clone(), audit.clone());
        let app = router(state.clone(), db.clone());
        state.user_service.initialize_roles().await.unwrap();
        let admin = insert_user(&db, &format!("admin-{}@example.com", uuid::Uuid::new_v4())).await;
        state
            .user_service
            .assign_role_by_type(admin.id, RoleType::Admin)
            .await
            .unwrap();
        let cookie = session_cookie(&state, admin.id).await;

        let (status, started) = send(
            &app,
            "POST",
            "/auth/cli/device/start",
            None,
            Some(serde_json::json!({ "client_name": "test-host" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "device start: {started}");

        // From here on, approving the session cannot be stored.
        db.execute_unprepared(
            "CREATE FUNCTION refuse_cli_session_update() RETURNS trigger \
                 LANGUAGE plpgsql AS $$ BEGIN \
                 RAISE EXCEPTION 'session update refused by the test'; END $$; \
                 CREATE TRIGGER refuse_cli_session_update BEFORE UPDATE ON cli_login_sessions \
                 FOR EACH ROW EXECUTE FUNCTION refuse_cli_session_update();",
        )
        .await
        .unwrap();

        let (status, approved) = send(
            &app,
            "POST",
            "/auth/cli/device/approve",
            Some(("cookie", &cookie)),
            Some(serde_json::json!({ "user_code": started["user_code"] })),
        )
        .await;
        assert_ne!(status, StatusCode::OK, "the approval must fail: {approved}");

        let events = audit.payloads();
        let (_, key_audit) = events
            .iter()
            .find(|(operation, _)| operation == "API_KEY_CREATED")
            .unwrap_or_else(|| panic!("the minted key went unrecorded: {events:?}"));
        assert_eq!(key_audit["owner_user_id"], admin.id);
        assert_eq!(key_audit["role_type"], "admin");
        assert!(
            !events
                .iter()
                .any(|(operation, _)| operation == "LOGIN_SUCCESS"),
            "a failed approval is not a sign-in: {events:?}"
        );
        test_db.cleanup().await;
    }
}

mod deny_audit_http {
    use super::*;
    use crate::http_test_support::{insert_user, router, send, session_cookie};
    use std::sync::Mutex;
    use temps_test_utils::TestDatabase;

    /// Keeps what was audited, then fails when `broken`.
    #[derive(Default)]
    struct RecordingAudit {
        records: Mutex<Vec<(String, Option<i32>, String)>>,
        broken: bool,
    }

    #[async_trait::async_trait]
    impl temps_core::AuditLogger for RecordingAudit {
        async fn create_audit_log(
            &self,
            operation: &dyn temps_core::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            self.records.lock().unwrap().push((
                operation.operation_type(),
                operation.user_id(),
                operation.serialize()?,
            ));
            if self.broken {
                return Err(temps_core::AuditError::write(
                    operation.operation_type(),
                    "the audit store is down",
                ));
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn denying_a_device_login_is_recorded_without_its_codes() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping test: {error}");
                return;
            }
            Err(error) => panic!("test database setup failed: {error}"),
        };
        let db = test_db.db.clone();
        let user = insert_user(&db, "device-deny@example.test").await;

        for broken in [false, true] {
            let audit = Arc::new(RecordingAudit {
                broken,
                ..Default::default()
            });
            let mut state = (*crate::http_test_support::auth_state(db.clone())).clone();
            state.audit_service = audit.clone();
            let state = Arc::new(state);
            let app = router(state.clone(), db.clone());
            let cookie = session_cookie(&state, user.id).await;

            let (status, started) = send(
                &app,
                "POST",
                "/auth/cli/device/start",
                None,
                Some(serde_json::json!({ "client_name": "test-host" })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{started}");
            audit.records.lock().unwrap().clear();
            let deny = serde_json::json!({ "user_code": started["user_code"] });
            let (status, denied) = send(
                &app,
                "POST",
                "/auth/cli/device/deny",
                Some(("cookie", &cookie)),
                Some(deny.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{denied}");

            // A login already refused is not refused, or recorded, again.
            let (status, _) = send(
                &app,
                "POST",
                "/auth/cli/device/deny",
                Some(("cookie", &cookie)),
                Some(deny),
            )
            .await;
            assert!(status.is_client_error(), "{status}");

            let records = audit.records.lock().unwrap();
            let [(operation, actor, body)] = records.as_slice() else {
                panic!("expected one record, got {records:?}");
            };
            assert_eq!(operation, "CLI_DEVICE_LOGIN_DENIED");
            assert_eq!(*actor, Some(user.id));
            for code in ["user_code", "device_code"] {
                let code = started[code].as_str().unwrap();
                assert!(!body.contains(code), "a code leaked: {body}");
            }
            let recorded: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(recorded["client_name"], "test-host");
            assert!(recorded["login_session_id"].is_number(), "{recorded}");
        }
    }

    /// A refusal that lands while an approval is minting its key wins: the
    /// login stays refused and the key is withdrawn.
    #[tokio::test]
    async fn a_login_denied_during_its_approval_stays_denied_and_gets_no_key() {
        approval_that_loses("status = 'denied'", StatusCode::CONFLICT, status::DENIED).await;
    }

    /// The CLI can no longer collect the key of a login that expired while
    /// the key was being minted.
    #[tokio::test]
    async fn a_login_that_expires_during_its_approval_gets_no_key() {
        approval_that_loses(
            "expires_at = now() - interval '1 minute'",
            StatusCode::GONE,
            status::PENDING,
        )
        .await;
    }

    /// Approve a login that `change` (SQL) alters between the approval's read
    /// and its write. The first attempt to delete the minted key fails, which
    /// must not leave it behind.
    async fn approval_that_loses(change: &str, expected: StatusCode, left_as: &str) {
        use sea_orm::{ConnectionTrait, PaginatorTrait};
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping test: {error}");
                return;
            }
            Err(error) => panic!("test database setup failed: {error}"),
        };
        let db = test_db.db.clone();
        let user = insert_user(&db, "device-race@example.test").await;
        let audit = Arc::new(RecordingAudit::default());
        let mut state = (*crate::http_test_support::auth_state(db.clone())).clone();
        state.audit_service = audit.clone();
        state.user_service.initialize_roles().await.unwrap();
        state
            .user_service
            .assign_role_by_type(user.id, temps_entities::types::RoleType::User)
            .await
            .unwrap();
        let state = Arc::new(state);
        let app = router(state.clone(), db.clone());
        let cookie = session_cookie(&state, user.id).await;
        let (status, started) = send(
            &app,
            "POST",
            "/auth/cli/device/start",
            None,
            Some(serde_json::json!({ "client_name": "test-host" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{started}");
        db.execute_unprepared(&format!(
            "CREATE FUNCTION change_login() RETURNS trigger LANGUAGE plpgsql AS
                $$ BEGIN UPDATE cli_login_sessions SET {change}; RETURN NEW; END $$;
             CREATE TRIGGER change_login AFTER INSERT ON api_keys
                FOR EACH ROW EXECUTE FUNCTION change_login();
             CREATE SEQUENCE key_deletions;
             CREATE FUNCTION fail_first_deletion() RETURNS trigger LANGUAGE plpgsql AS
                $$ BEGIN IF nextval('key_deletions') = 1 THEN
                RAISE EXCEPTION 'first deletion failed by the test'; END IF;
                RETURN OLD; END $$;
             CREATE TRIGGER fail_first_deletion BEFORE DELETE ON api_keys
                FOR EACH ROW EXECUTE FUNCTION fail_first_deletion();"
        ))
        .await
        .unwrap();
        audit.records.lock().unwrap().clear();

        let (status, body) = send(
            &app,
            "POST",
            "/auth/cli/device/approve",
            Some(("cookie", &cookie)),
            Some(serde_json::json!({ "user_code": started["user_code"] })),
        )
        .await;
        assert_eq!(status, expected, "{body}");

        let login = temps_entities::cli_login_sessions::Entity::find()
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(login.status, left_as);
        assert!(login.api_key_plaintext.is_none());
        let keys = temps_entities::api_keys::Entity::find()
            .count(db.as_ref())
            .await
            .unwrap();
        assert_eq!(keys, 0, "the minted key must not survive");
        // The key was minted and withdrawn, and nobody signed in.
        let records = audit.records.lock().unwrap();
        let operations: Vec<_> = records.iter().map(|(operation, ..)| operation).collect();
        assert_eq!(operations, ["API_KEY_CREATED", "API_KEY_DELETED"]);
    }
}
