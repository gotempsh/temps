// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Agent keys, agent sessions and the agent proxy settings over HTTP.

use super::*;
use crate::agent::AgentAccessError;
use sea_orm::ConnectionTrait;

const AGENT_ROUTES: &[(&str, &str, &str)] = &[
    (
        "POST",
        "/access-vaults/vault_test/agent-keys",
        r#"{"name":"Agent","bundle_id":"bundle_test","expires_at":"2030-01-01T00:00:00Z"}"#,
    ),
    ("GET", "/access-vaults/vault_test/agent-keys", ""),
    ("DELETE", "/access-vaults/vault_test/agent-keys/5", ""),
    ("POST", "/vault-agent/sessions", ""),
    ("POST", "/vault-agent/sessions/session_test/renew", ""),
    ("DELETE", "/vault-agent/sessions/session_test", ""),
    ("GET", "/vault-agent/proxy", ""),
    ("PATCH", "/vault-agent/proxy", r#"{"enabled":true}"#),
];

fn mock_state() -> Arc<AccessAppState> {
    state(
        MockDatabase::new(DatabaseBackend::Postgres),
        Arc::new(Audit::default()),
    )
}

fn agent_key(key_id: i32, bundle_id: &str) -> AuthContext {
    AuthContext::new_api_key(
        test_user(),
        Some(Role::VaultLauncher),
        None,
        "agent".into(),
        key_id,
    )
    .with_api_key_bundle(Some(bundle_id.to_owned()))
    .with_agent_key_credential(Some(temps_authz::AgentKeyCredential::new("stored-hash")))
}

async fn problem(response: axum::response::Response) -> serde_json::Value {
    serde_json::from_slice(&to_bytes(response.into_body(), 16 * 1024).await.unwrap()).unwrap()
}

#[tokio::test]
async fn agent_routes_require_authentication_and_refuse_deployment_tokens() {
    for (method, path, body) in AGENT_ROUTES {
        let response = send(method, path, body, None, mock_state()).await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {path}"
        );
        let deployment = AuthContext::new_deployment_token(8, None, None, 1, "app".into(), vec![]);
        let response = send(method, path, body, Some(deployment), mock_state()).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{method} {path}");
    }
}

#[tokio::test]
async fn only_administrators_manage_agent_keys_and_the_proxy() {
    for (method, path, body) in AGENT_ROUTES
        .iter()
        .filter(|(_, path, _)| !path.starts_with("/vault-agent/sessions"))
    {
        let response = send(
            method,
            path,
            body,
            Some(AuthContext::new_session(test_user(), Role::User)),
            mock_state(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{method} {path}");
        // An agent key never manages keys or the proxy either.
        let response = send(
            method,
            path,
            body,
            Some(agent_key(5, "bundle_test")),
            mock_state(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{method} {path}");
    }
}

#[tokio::test]
async fn issuing_an_agent_key_needs_the_same_step_up_as_any_api_key() {
    let mut state = Arc::try_unwrap(mock_state()).ok().unwrap();
    state.sensitive_action_authorizer = Arc::new(StepUp(
        temps_core::SensitiveActionDecision::RequireVerification {
            mfa_setup_required: false,
        },
    ));
    let mut admin = test_user();
    admin.id = ADMIN;
    let (method, path, body) = AGENT_ROUTES[0];
    let response = send(
        method,
        path,
        body,
        Some(AuthContext::new_persisted_session(admin, Role::Admin, 1)),
        Arc::new(state),
    )
    .await;
    assert_eq!(response.status(), StatusCode::PRECONDITION_REQUIRED);
    assert_eq!(
        problem(response).await["type"],
        "https://temps.sh/probs/step-up-required"
    );
}

#[tokio::test]
async fn only_an_agent_key_starts_renews_and_ends_agent_sessions() {
    for (method, path, body) in AGENT_ROUTES
        .iter()
        .filter(|(_, path, _)| path.starts_with("/vault-agent/sessions"))
    {
        // An administrator does not hold the session permission at all.
        let admin = AuthContext::new_session(test_user(), Role::Admin);
        let response = send(method, path, body, Some(admin), mock_state()).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{method} {path}");
        // A launcher-role key without a bundle is not an agent key.
        let unscoped = AuthContext::new_api_key(
            test_user(),
            Some(Role::VaultLauncher),
            None,
            "unscoped".into(),
            6,
        );
        let response = send(method, path, body, Some(unscoped), mock_state()).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{method} {path}");
        let problem = problem(response).await;
        assert!(
            problem["detail"].as_str().unwrap().contains("agent key"),
            "{problem}"
        );
    }
}

/// The handlers refuse an agent key on every other access route, whatever
/// the middleware's path rule does.
#[tokio::test]
async fn an_agent_key_is_refused_on_every_other_access_route() {
    for (method, path, body) in routes() {
        let response = send(
            method,
            path,
            body,
            Some(agent_key(5, "bundle_test")),
            mock_state(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{method} {path}");
    }
}

/// A session start must know which secret authenticated, to refuse one a
/// rotation replaced; a context without it is refused, not trusted.
#[tokio::test]
async fn an_agent_key_without_its_credential_cannot_start_or_renew() {
    for path in [
        "/vault-agent/sessions",
        "/vault-agent/sessions/session_x/renew",
    ] {
        let bare = AuthContext::new_api_key(
            test_user(),
            Some(Role::VaultLauncher),
            None,
            "agent".into(),
            5,
        )
        .with_api_key_bundle(Some("bundle_x".to_owned()));
        let response = send("POST", path, "", Some(bare), mock_state()).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
        assert!(problem(response).await["detail"]
            .as_str()
            .unwrap()
            .contains("Agent key 5"));
    }
}

#[tokio::test]
async fn agent_errors_map_to_problem_details_without_storage_internals() {
    let cases = [
        (
            AgentAccessError::SessionNotFound {
                session_id: "session_x".into(),
                api_key_id: 5,
            },
            StatusCode::NOT_FOUND,
        ),
        (
            AgentAccessError::KeyInactive { api_key_id: 5 },
            StatusCode::FORBIDDEN,
        ),
        (
            AgentAccessError::KeyRotated { api_key_id: 5 },
            StatusCode::UNAUTHORIZED,
        ),
        (
            AgentAccessError::SessionNotServed {
                session_id: "session_x".into(),
                bundle_version: 1,
                reason: crate::agent::error::NotServed::NoRoom,
                cleanup: crate::agent::error::UnservedCleanup::Ended,
            },
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            AgentAccessError::SessionNotServed {
                session_id: "session_x".into(),
                bundle_version: 1,
                reason: crate::agent::error::NotServed::NoRoom,
                cleanup: crate::agent::error::UnservedCleanup::Pending {
                    expires_at: chrono::Utc::now(),
                },
            },
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            AgentAccessError::KeyNotCut {
                vault_id: "vault_x".into(),
                api_key_id: 5,
                source: crate::agent::gateway::GatewayError::Timeout { seconds: 10 },
            },
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            AgentAccessError::SessionNotCut {
                session_id: "session_x".into(),
                source: crate::agent::gateway::GatewayError::Timeout { seconds: 10 },
            },
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            AgentAccessError::SessionEnded {
                session_id: "session_x".into(),
            },
            StatusCode::CONFLICT,
        ),
        (
            AgentAccessError::TooManyKeySessions {
                api_key_id: 5,
                live: 4,
            },
            StatusCode::CONFLICT,
        ),
        (
            AgentAccessError::ProxyFull { live: 128 },
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            AgentAccessError::ProxyDisabled,
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            AgentAccessError::ProxySettingsTask {
                source: tokio::spawn(async { panic!("secret-driver-payload") })
                    .await
                    .unwrap_err(),
            },
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        (
            AgentAccessError::Database {
                operation: "lock agent key",
                id: "5".into(),
                source: sea_orm::DbErr::Custom("secret-driver-payload".into()),
            },
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    ];
    for (error, status) in cases {
        let disabled = matches!(error, AgentAccessError::ProxyDisabled);
        let problem: Problem = error.into();
        assert_eq!(problem.status_code, status);
        let response = problem.into_response();
        assert!(response.headers()["content-type"]
            .to_str()
            .unwrap()
            .contains("application/problem+json"));
        let body = self::problem(response).await;
        assert!(
            !body.to_string().contains("secret-driver-payload"),
            "{body}"
        );
        if disabled {
            assert_eq!(body["setup_path"], crate::agent::PROXY_SETUP_PATH);
        }
    }
}

const ADMIN: i32 = 9911;

/// A proxy settings save is audited once, by the work that outlives the
/// request: also when the client goes away after the save, and never twice
/// when the request completes.
#[tokio::test]
async fn a_proxy_settings_save_is_audited_once_even_if_the_request_is_dropped() {
    if !temps_test_utils::external_database_configured()
        && !temps_test_utils::docker_available().await
    {
        eprintln!("Skipping agent proxy audit test: database unavailable");
        return;
    }
    let test = temps_test_utils::TestDatabase::with_migrations()
        .await
        .unwrap();
    let audit = Arc::new(Audit::default());
    let state = state_with_db(test.connection_arc(), audit.clone());
    let mut admin = test_user();
    admin.id = ADMIN;
    let admin = AuthContext::new_persisted_session(admin, Role::Admin, 1);
    let audited = || {
        audit
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.contains(r#""operation":"UPDATE_VAULT_AGENT_PROXY_SETTINGS""#))
            .count()
    };

    // The apply is held, so the request is still waiting on it when the
    // client goes away.
    let held = state.agent.hold_proxy_apply().await;
    let mut request = Box::pin(send(
        "PATCH",
        "/vault-agent/proxy",
        r#"{"enabled":false,"port":7443}"#,
        Some(admin.clone()),
        state.clone(),
    ));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while audited() == 0 && std::time::Instant::now() < deadline {
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut request)
                .await
                .is_err(),
            "the request finished while the apply was held"
        );
    }
    drop(request);
    drop(held);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(audited(), 1, "a save whose request was dropped is audited");

    // A request that completes is audited once, not again by the handler.
    let response = send(
        "PATCH",
        "/vault-agent/proxy",
        r#"{"enabled":false,"port":7444}"#,
        Some(admin.clone()),
        state.clone(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(audited(), 2);
    assert!(audit
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|line| line.contains("vault_agent_proxy:off:0.0.0.0:7444")));

    // A bind address that is not an IP address is refused, and not audited.
    let response = send(
        "PATCH",
        "/vault-agent/proxy",
        r#"{"bind_address":"agents.example.test"}"#,
        Some(admin.clone()),
        state.clone(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(problem(response).await["detail"]
        .as_str()
        .unwrap()
        .contains("bind_address"));
    assert_eq!(audited(), 2);
    // A chosen one is saved, applied and audited with it.
    let response = send(
        "PATCH",
        "/vault-agent/proxy",
        r#"{"bind_address":"127.0.0.1"}"#,
        Some(admin),
        state.clone(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(problem(response).await["bind_address"], "127.0.0.1");
    assert!(audit
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|line| line.contains("vault_agent_proxy:off:127.0.0.1:7444")));
}

/// Issue a key, turn the proxy on, then start and end a session with the
/// key, all through the routes: secrets come back once with `no-store` and
/// never reach the audit log.
#[tokio::test]
async fn an_administrator_issues_a_key_that_starts_and_ends_sessions() {
    if !temps_test_utils::external_database_configured()
        && !temps_test_utils::docker_available().await
    {
        eprintln!("Skipping agent HTTP test: database unavailable");
        return;
    }
    let test = temps_test_utils::TestDatabase::with_migrations()
        .await
        .unwrap();
    let db = test.connection_arc();
    db.execute_unprepared(&format!(
        "INSERT INTO users (id,name,email) VALUES ({ADMIN},'Admin','agent-http@example.com'); \
         INSERT INTO roles (name,created_at,updated_at) SELECT 'admin',now(),now() WHERE NOT EXISTS (SELECT 1 FROM roles WHERE name='admin'); \
         INSERT INTO user_roles (user_id,role_id,created_at,updated_at) SELECT {ADMIN},id,now(),now() FROM roles WHERE name='admin'"
    ))
    .await
    .unwrap();
    let audit = Arc::new(Audit::default());
    let state = state_with_db(db.clone(), audit.clone());
    let vault = state
        .service
        .save_vault(
            None,
            None,
            SaveAccessVault {
                name: "Agents".into(),
                service_ids: vec![],
                expected_version: None,
            },
        )
        .await
        .unwrap();
    let service = state
        .service
        .save_service(
            None,
            None,
            SaveAccessService {
                vault_id: Some(vault.id.clone()),
                name: "Model API".into(),
                policy: SandboxAccessPolicy {
                    provider: Some(crate::types::AccessServiceProvider::Anthropic),
                    origin: "https://api.example.com".into(),
                    path_prefixes: vec!["/v1".into()],
                    methods: vec![AccessMethod::Post],
                    github_repository: None,
                    delivery: None,
                    log_path: false,
                },
                max_ttl_seconds: 900,
                enabled: true,
                credential: Some(temps_core::secret_string::SecretString::new(
                    "fixture-provider-key",
                )),
                clear_credential: false,
                expected_version: None,
            },
        )
        .await
        .unwrap();
    let bundle = state
        .service
        .save_bundle(
            None,
            &vault.id,
            None,
            SaveAccessBundle {
                name: "Coding".into(),
                service_ids: vec![service.id.clone()],
                ttl_seconds: 600,
                expected_version: None,
            },
        )
        .await
        .unwrap();
    let mut admin = test_user();
    admin.id = ADMIN;
    let admin = AuthContext::new_persisted_session(admin, Role::Admin, 1);

    // More than 90 days is refused.
    let too_long = (chrono::Utc::now() + chrono::Duration::days(91)).to_rfc3339();
    let response = send(
        "POST",
        &format!("/access-vaults/{}/agent-keys", vault.id),
        &format!(
            r#"{{"name":"Agent","bundle_id":"{}","expires_at":"{too_long}"}}"#,
            bundle.id
        ),
        Some(admin.clone()),
        state.clone(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let expires = (chrono::Utc::now() + chrono::Duration::days(30)).to_rfc3339();
    let response = send(
        "POST",
        &format!("/access-vaults/{}/agent-keys", vault.id),
        &format!(
            r#"{{"name":"Agent","bundle_id":"{}","expires_at":"{expires}"}}"#,
            bundle.id
        ),
        Some(admin.clone()),
        state.clone(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let issued = problem(response).await;
    let secret = issued["api_key"].as_str().unwrap().to_owned();
    assert!(secret.starts_with("tkv_"));
    assert!(!issued["command"].as_str().unwrap().contains(&secret));
    let key_id = issued["key"]["id"].as_i64().unwrap() as i32;
    // The context authentication builds for this key: its current secret.
    let stored_hash =
        <temps_entities::api_keys::Entity as sea_orm::EntityTrait>::find_by_id(key_id)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap()
            .key_hash;
    let caller = || {
        agent_key(key_id, &bundle.id).with_agent_key_credential(Some(
            temps_authz::AgentKeyCredential::new(stored_hash.clone()),
        ))
    };

    // Proxy off: the key gets a 503 that says where to fix it.
    let response = send(
        "POST",
        "/vault-agent/sessions",
        "",
        Some(caller()),
        state.clone(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        problem(response).await["setup_path"],
        crate::agent::PROXY_SETUP_PATH
    );

    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let response = send(
        "PATCH",
        "/vault-agent/proxy",
        &format!(
            r#"{{"enabled":true,"port":{port},"public_host":"127.0.0.1","bind_address":"127.0.0.1"}}"#
        ),
        Some(admin.clone()),
        state.clone(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let status = problem(response).await;
    assert_eq!(status["listening"], true, "{status}");

    let response = send(
        "POST",
        "/vault-agent/sessions",
        r#"{"env":["EXTRA_TOKEN"]}"#,
        Some(caller()),
        state.clone(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let session = problem(response).await;
    let token = session["token"].as_str().unwrap().to_owned();
    assert!(token.starts_with("tvs_"));
    assert_eq!(session["bundle_version"], bundle.version);
    assert_eq!(session["proxy"]["port"], port);
    let session_id = session["session_id"].as_str().unwrap().to_owned();

    let response = send(
        "DELETE",
        &format!("/vault-agent/sessions/{session_id}"),
        "",
        Some(caller()),
        state.clone(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    // A 503 that follows a committed write still audits that write.
    let audited = |operation: &str, session: Option<&str>| {
        audit.0.lock().unwrap().iter().any(|line| {
            line.contains(&format!(r#""operation":"{operation}""#))
                && session.is_none_or(|id| line.contains(id))
        })
    };
    let gateway = Arc::clone(state.agent.gateway());
    gateway.set_apply_deadline(std::time::Duration::from_millis(300));
    gateway.stall_reconciliation(true);
    let response = send(
        "POST",
        "/vault-agent/sessions",
        "",
        Some(caller()),
        state.clone(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        audited("START_VAULT_AGENT_SESSION_UNSERVED", None),
        "an unserved start is audited"
    );
    gateway.stall_reconciliation(false);
    let response = send(
        "POST",
        "/vault-agent/sessions",
        "",
        Some(caller()),
        state.clone(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let live = problem(response).await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    gateway.stall_reconciliation(true);
    let response = send(
        "POST",
        &format!("/vault-agent/sessions/{live}/renew"),
        "",
        Some(caller()),
        state.clone(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        audited("RENEW_VAULT_AGENT_SESSION_UNSERVED", None),
        "an unserved renewal is audited"
    );
    // A reconciliation under way holds the proxy past the end's deadline.
    let busy = tokio::spawn({
        let gateway = Arc::clone(&gateway);
        async move { gateway.reconcile().await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let response = send(
        "DELETE",
        &format!("/vault-agent/sessions/{live}"),
        "",
        Some(caller()),
        state.clone(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        audited("END_VAULT_AGENT_SESSION", Some(&live)),
        "an end whose cut is unconfirmed is audited"
    );
    busy.abort();
    let _ = busy.await;
    // A revocation whose cut is unconfirmed answers 503 and is audited.
    let busy = tokio::spawn({
        let gateway = Arc::clone(&gateway);
        async move { gateway.reconcile().await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let response = send(
        "DELETE",
        &format!("/access-vaults/{}/agent-keys/{key_id}", vault.id),
        "",
        Some(admin.clone()),
        state.clone(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let unconfirmed = problem(response).await;
    assert!(
        unconfirmed["detail"]
            .as_str()
            .unwrap()
            .contains("revoking it again confirms"),
        "{unconfirmed}"
    );
    assert!(
        audited("REVOKE_VAULT_AGENT_KEY", None),
        "a revocation whose cut is unconfirmed is audited"
    );
    busy.abort();
    let _ = busy.await;
    gateway.stall_reconciliation(false);
    gateway.set_apply_deadline(std::time::Duration::from_secs(10));

    // Revoking again confirms the cut.
    let response = send(
        "DELETE",
        &format!("/access-vaults/{}/agent-keys/{key_id}", vault.id),
        "",
        Some(admin.clone()),
        state.clone(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(problem(response).await["active"], false);

    let logged = audit.0.lock().unwrap().join("\n");
    for operation in [
        "CREATE_VAULT_AGENT_KEY",
        "UPDATE_VAULT_AGENT_PROXY_SETTINGS",
        "START_VAULT_AGENT_SESSION",
        "END_VAULT_AGENT_SESSION",
        "REVOKE_VAULT_AGENT_KEY",
    ] {
        assert!(logged.contains(operation), "{operation} missing: {logged}");
    }
    // Both key events show on the vault's audit trail.
    for operation in ["CREATE_VAULT_AGENT_KEY", "REVOKE_VAULT_AGENT_KEY"] {
        let event = audit
            .0
            .lock()
            .unwrap()
            .iter()
            .find(|line| line.contains(operation))
            .cloned()
            .unwrap();
        assert!(
            event.contains(&format!(r#""vault_id":"{}""#, vault.id)),
            "{operation} is not attributed to the vault: {event}"
        );
    }
    assert!(!logged.contains(&secret), "the key is never audited");
    assert!(
        !logged.contains(&token),
        "the session token is never audited"
    );
    drop(test);
}
