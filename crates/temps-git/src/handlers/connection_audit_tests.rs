// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Every write to a git provider or connection leaves an audit record naming
//! who did what to which one, and never a credential. Sent through the routes,
//! over a migrated database.

use super::public_route_tests::state_with_db;
use super::types::GitAppState;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::{Extension, Json, Router};
use sea_orm::{ConnectionTrait, EntityTrait};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use temps_core::RequestMetadata;
use temps_test_utils::TestDatabase;
use tokio::sync::Notify;
use tower::ServiceExt;

const CLIENT_IP: &str = "198.51.100.4";
const PROVIDER: i32 = 7101;
const CONNECTION: i32 = 7201;
const OTHER_PROVIDER: i32 = 7102;
const OTHER_CONNECTION: i32 = 7202;
const STORED_ACCESS: &str = "fixture-stored-access";
const NEW_ACCESS: &str = "fixture-new-access";
/// The provider says nothing about this token until the test lets it.
const SLOW_ACCESS: &str = "fixture-slow-access";
const NEW_REFRESH: &str = "fixture-new-refresh";
const CLIENT_SECRET: &str = "fixture-client-secret";
const WEBHOOK_SECRET: &str = "fixture-webhook-secret";
const CODE: &str = "fixture-oauth-code";

/// Operation, actor, client address and payload of one record.
type Recorded = (String, Option<i32>, Option<String>, String);

/// Keeps what was audited, or fails every write when `broken`.
#[derive(Default)]
struct RecordingAudit {
    records: Mutex<Vec<Recorded>>,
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
            operation.ip_address(),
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

/// Lets a test hold the provider's answer about [`SLOW_ACCESS`].
#[derive(Default)]
struct SlowCheck {
    asked: Notify,
    answer: Notify,
}

/// The git routes over one provider with one connection. The provider's API is
/// a local listener that accepts any token.
struct Harness {
    // Held so the schema outlives the test.
    _database: TestDatabase,
    state: Arc<GitAppState>,
    audit: Arc<RecordingAudit>,
    slow_check: Arc<SlowCheck>,
    user_id: i32,
}

impl Harness {
    /// `None` when no test database can be started.
    async fn start() -> Option<Self> {
        Self::with_audit(RecordingAudit::default()).await
    }

    async fn with_audit(audit: RecordingAudit) -> Option<Self> {
        let database = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping test: {error}");
                return None;
            }
            Err(error) => panic!("test database setup failed: {error}"),
        };
        let db = database.connection_arc();

        let slow_check = Arc::new(SlowCheck::default());
        let held_check = slow_check.clone();
        let api = Router::new()
            .route(
                "/oauth/token",
                axum::routing::post(|| async {
                    Json(serde_json::json!({
                        "access_token": NEW_ACCESS,
                        "refresh_token": NEW_REFRESH,
                        "expires_in": 7200,
                    }))
                }),
            )
            .fallback(move |headers: HeaderMap| async move {
                let slow = format!("Bearer {SLOW_ACCESS}");
                if headers
                    .get("authorization")
                    .is_some_and(|sent| sent == slow.as_str())
                {
                    held_check.asked.notify_one();
                    held_check.answer.notified().await;
                }
                Json(serde_json::json!({
                    "id": 1, "username": "example-account", "name": "Example",
                }))
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, api).await;
        });

        let user_id = operator().id;
        db.execute_unprepared(&format!(
            "INSERT INTO users (id, name, email, created_at, updated_at)
                VALUES ({user_id}, 'Example user', 'git-audit@example.test', now(), now());
             INSERT INTO git_providers (id, name, provider_type, base_url, api_url, auth_method, auth_config, is_active, is_default, created_at, updated_at)
                VALUES ({PROVIDER}, 'Example GitLab', 'gitlab', '{api_url}', '{api_url}', 'oauth',
                        '{{\"client_id\":\"example-client\",\"client_secret\":\"{CLIENT_SECRET}\",\"redirect_uri\":\"https://console.example.test/callback\"}}',
                        true, false, now(), now());
             INSERT INTO git_provider_connections (id, provider_id, user_id, account_name, account_type, access_token, is_active, is_expired, created_at, updated_at)
                VALUES ({CONNECTION}, {PROVIDER}, {user_id}, 'example-account', 'User', '{STORED_ACCESS}', true, false, now(), now());
             INSERT INTO settings (id, data, created_at, updated_at)
                VALUES (1, '{{\"external_url\":\"https://console.example.test\"}}', now(), now())
                ON CONFLICT (id) DO UPDATE SET data = EXCLUDED.data"
        ))
        .await
        .unwrap();

        let audit = Arc::new(audit);
        let mut state = (*state_with_db(db)).clone();
        state.audit_service = audit.clone();
        Some(Self {
            _database: database,
            state: Arc::new(state),
            audit,
            slow_check,
            user_id,
        })
    }

    /// Send one request, signed in as an admin unless it is an OAuth callback:
    /// the provider redirects the browser there without a session.
    async fn send(
        &self,
        method: &str,
        uri: &str,
        body: Option<serde_json::Value>,
        signed_in: bool,
    ) -> (StatusCode, String) {
        let router = Router::new()
            .merge(super::base::configure_routes())
            .merge(super::gitlab::configure_routes())
            .with_state(self.state.clone())
            .layer(Extension(metadata()));
        let mut request = Request::builder().method(method).uri(uri);
        if body.is_some() {
            request = request.header("content-type", "application/json");
        }
        let mut request = request
            .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
            .unwrap();
        if signed_in {
            request
                .extensions_mut()
                .insert(temps_auth::AuthContext::new_persisted_session(
                    operator(),
                    temps_auth::Role::Admin,
                    1,
                ));
        }
        let response = router.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// The payload of the only record since the last call: `operation`, by the
    /// operator, from the client's address, with no credential in it.
    fn only_record(&self, operation: &str) -> serde_json::Value {
        let records = std::mem::take(&mut *self.audit.records.lock().unwrap());
        let [(recorded, user_id, ip_address, body)] = records.as_slice() else {
            panic!("expected one {operation} record, got {records:?}");
        };
        assert_eq!(recorded, operation);
        assert_eq!(*user_id, Some(self.user_id));
        assert_eq!(ip_address.as_deref(), Some(CLIENT_IP));
        assert!(!body.contains("fixture-"), "a credential leaked: {body}");
        serde_json::from_str(body).unwrap()
    }

    fn assert_nothing_recorded(&self) {
        let records = self.audit.records.lock().unwrap();
        assert!(records.is_empty(), "{records:?}");
    }

    async fn connection(&self) -> temps_entities::git_provider_connections::Model {
        self.state
            .git_provider_manager
            .get_connection(CONNECTION)
            .await
            .unwrap()
    }

    /// Start an OAuth flow and return the state the callback must bring back.
    async fn oauth_state(&self) -> String {
        self.state
            .git_provider_manager
            .start_oauth_flow(PROVIDER, self.user_id, None)
            .await
            .unwrap()
            .1
    }
}

fn metadata() -> RequestMetadata {
    RequestMetadata {
        ip_address: CLIENT_IP.to_string(),
        user_agent: "test".to_string(),
        headers: axum::http::HeaderMap::new(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "http://localhost".to_string(),
        scheme: "http".to_string(),
        host: "localhost".to_string(),
        is_secure: false,
    }
}

fn operator() -> temps_entities::users::Model {
    let now = chrono::Utc::now();
    temps_entities::users::Model {
        id: 7001,
        name: "Example user".to_string(),
        email: "git-audit@example.test".to_string(),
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

#[tokio::test]
async fn creating_a_provider_records_which_credentials_it_got() {
    let Some(git) = Harness::start().await else {
        return;
    };
    let (status, body) = git
        .send(
            "POST",
            "/git-providers",
            Some(serde_json::json!({
                "name": "Team Git",
                "provider_type": "gitlab",
                "auth_method": "oauth",
                "auth_config": {
                    "client_id": "example-client",
                    "client_secret": CLIENT_SECRET,
                    "redirect_uri": "https://console.example.test/callback",
                },
                "webhook_secret": WEBHOOK_SECRET,
                "is_default": false,
            })),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let record = git.only_record("GIT_PROVIDER_CREATED");
    assert_eq!(record["provider_name"], "Team Git");
    assert_eq!(record["provider_type"], "gitlab");
    assert_eq!(
        record["credentials_set"],
        serde_json::json!(["client_secret", "webhook_secret"])
    );
}

#[tokio::test]
async fn creating_a_gitlab_oauth_provider_is_recorded() {
    let Some(git) = Harness::start().await else {
        return;
    };
    let (status, body) = git
        .send(
            "POST",
            "/git-providers/gitlab/oauth",
            Some(serde_json::json!({
                "name": "Team GitLab",
                "client_id": "example-client",
                "client_secret": CLIENT_SECRET,
                "redirect_uri": "https://console.example.test/callback",
            })),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let record = git.only_record("GIT_PROVIDER_CREATED");
    assert_eq!(record["provider_name"], "Team GitLab");
    assert_eq!(
        record["credentials_set"],
        serde_json::json!(["client_secret"])
    );
}

#[tokio::test]
async fn deactivating_and_activating_a_provider_are_recorded_once_each() {
    let Some(git) = Harness::start().await else {
        return;
    };
    for (action, operation) in [
        ("deactivate", "GIT_PROVIDER_DEACTIVATED"),
        ("activate", "GIT_PROVIDER_ACTIVATED"),
    ] {
        let uri = format!("/git-providers/{PROVIDER}/{action}");
        let (status, body) = git.send("POST", &uri, None, true).await;
        assert_eq!(status, StatusCode::OK, "{action}: {body}");
        let record = git.only_record(operation);
        assert_eq!(record["provider_id"], PROVIDER);
        assert_eq!(record["provider_name"], "Example GitLab");

        // Asking again changes nothing, so there is nothing to record.
        let (status, _) = git.send("POST", &uri, None, true).await;
        assert_eq!(status, StatusCode::OK);
        git.assert_nothing_recorded();
    }
}

#[tokio::test]
async fn deleting_a_provider_records_the_connections_that_went_with_it() {
    for uri in [
        format!("/git-providers/{PROVIDER}"),
        format!("/git-providers/{PROVIDER}/safe-delete"),
    ] {
        let Some(git) = Harness::start().await else {
            return;
        };
        // A second provider, whose rows must survive.
        let db = git._database.connection_arc();
        db.execute_unprepared(&format!(
            "INSERT INTO git_providers (id, name, provider_type, auth_method, auth_config, is_active, is_default, created_at, updated_at)
                VALUES ({OTHER_PROVIDER}, 'Other GitLab', 'gitlab', 'pat', '{{}}', true, false, now(), now());
             INSERT INTO git_provider_connections (id, provider_id, account_name, account_type, is_active, is_expired, created_at, updated_at)
                VALUES ({OTHER_CONNECTION}, {OTHER_PROVIDER}, 'example-account', 'User', true, false, now(), now());"
        ))
        .await
        .unwrap();
        for connection in [CONNECTION, OTHER_CONNECTION] {
            db.execute_unprepared(&format!(
                "INSERT INTO repositories (git_provider_connection_id, owner, name, full_name, private, fork, created_at, updated_at, pushed_at, size, stargazers_count, watchers_count, default_branch, open_issues_count, topics, repo_object)
                    VALUES ({connection}, 'example-account', 'app', 'example-account/app', false, false, now(), now(), now(), 0, 0, 0, 'main', 0, '[]', '{{}}')"
            ))
            .await
            .unwrap();
        }
        let (status, body) = git.send("DELETE", &uri, None, true).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{uri}: {body}");
        let kept: Vec<_> = temps_entities::repositories::Entity::find()
            .all(db.as_ref())
            .await
            .unwrap()
            .into_iter()
            .map(|repository| repository.git_provider_connection_id)
            .collect();
        assert_eq!(kept, [OTHER_CONNECTION], "{uri}");
        let manager = &git.state.git_provider_manager;
        manager.get_provider(OTHER_PROVIDER).await.unwrap();
        manager.get_connection(OTHER_CONNECTION).await.unwrap();
        let record = git.only_record("GIT_PROVIDER_DELETED");
        assert_eq!(record["provider_id"], PROVIDER);
        assert_eq!(record["provider_name"], "Example GitLab");
        assert_eq!(
            record["deleted_connection_ids"],
            serde_json::json!([CONNECTION])
        );

        let (status, _) = git.send("DELETE", &uri, None, true).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        git.assert_nothing_recorded();
    }
}

#[tokio::test]
async fn deactivating_and_activating_a_connection_are_recorded_once_each() {
    let Some(git) = Harness::start().await else {
        return;
    };
    for (action, operation) in [
        ("deactivate", "GIT_CONNECTION_DEACTIVATED"),
        ("activate", "GIT_CONNECTION_ACTIVATED"),
    ] {
        let uri = format!("/git-connections/{CONNECTION}/{action}");
        let (status, body) = git.send("POST", &uri, None, true).await;
        assert_eq!(status, StatusCode::OK, "{action}: {body}");
        let record = git.only_record(operation);
        assert_eq!(record["connection_id"], CONNECTION);
        assert_eq!(record["provider_id"], PROVIDER);
        assert_eq!(record["account_name"], "example-account");

        let (status, _) = git.send("POST", &uri, None, true).await;
        assert_eq!(status, StatusCode::OK);
        git.assert_nothing_recorded();
    }
}

#[tokio::test]
async fn deleting_a_connection_is_recorded() {
    let Some(git) = Harness::start().await else {
        return;
    };
    let uri = format!("/git-connections/{CONNECTION}");
    let (status, body) = git.send("DELETE", &uri, None, true).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let record = git.only_record("GIT_CONNECTION_DELETED");
    assert_eq!(record["connection_id"], CONNECTION);
    assert_eq!(record["account_name"], "example-account");

    let (status, _) = git.send("DELETE", &uri, None, true).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    git.assert_nothing_recorded();
}

#[tokio::test]
async fn replacing_a_connection_token_records_which_tokens_and_no_value() {
    let Some(git) = Harness::start().await else {
        return;
    };
    // The account is renamed after the request read the connection.
    git._database
        .connection_arc()
        .execute_unprepared(
            "CREATE FUNCTION rename_account() RETURNS trigger LANGUAGE plpgsql AS
                $$ BEGIN NEW.account_name := 'renamed-account'; RETURN NEW; END $$;
             CREATE TRIGGER rename_account BEFORE UPDATE ON git_provider_connections
                FOR EACH ROW EXECUTE FUNCTION rename_account();",
        )
        .await
        .unwrap();
    let (status, body) = git
        .send(
            "POST",
            &format!("/git-connections/{CONNECTION}/update-token"),
            Some(serde_json::json!({
                "access_token": NEW_ACCESS,
                "refresh_token": NEW_REFRESH,
            })),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let record = git.only_record("GIT_CONNECTION_TOKEN_UPDATED");
    assert_eq!(record["connection_id"], CONNECTION);
    assert_eq!(record["account_name"], "renamed-account");
    assert_eq!(
        record["credentials_set"],
        serde_json::json!(["access_token", "refresh_token"])
    );
}

/// The first client goes away while the provider is still checking its token, and
/// the user enters another one. The answer to the first must change nothing.
#[tokio::test]
async fn an_abandoned_token_update_does_not_replace_a_later_one() {
    let Some(git) = Harness::start().await else {
        return;
    };
    let uri = format!("/git-connections/{CONNECTION}/update-token");
    let update = |token: &str| {
        git.send(
            "POST",
            &uri,
            Some(serde_json::json!({ "access_token": token })),
            true,
        )
    };

    // Dropping the request's future is what a disconnect does to a handler.
    tokio::select! {
        response = update(SLOW_ACCESS) => panic!("answered before the check: {response:?}"),
        asked = tokio::time::timeout(Duration::from_secs(30), git.slow_check.asked.notified()) => {
            asked.expect("the provider was never asked about the first token");
        }
    }
    let (status, body) = update(NEW_ACCESS).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stored = git.connection().await;
    git.only_record("GIT_CONNECTION_TOKEN_UPDATED");

    git.slow_check.answer.notify_one();
    // A write still under way lands within milliseconds of the answer.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let later = git.connection().await;
    assert_eq!(later.access_token, stored.access_token);
    assert_eq!(later.credential_generation, stored.credential_generation);
    git.assert_nothing_recorded();
}

/// Neither callback has a session: the actor is whoever started the flow.
#[tokio::test]
async fn completing_an_oauth_flow_records_the_connection_for_who_started_it() {
    let Some(git) = Harness::start().await else {
        return;
    };
    for path in [
        format!("/git-providers/{PROVIDER}/callback"),
        "/webhook/git/gitlab/auth".to_string(),
    ] {
        let state = git.oauth_state().await;
        let (status, body) = git
            .send(
                "GET",
                &format!("{path}?code={CODE}&state={state}"),
                None,
                false,
            )
            .await;
        assert!(status.is_redirection(), "{path}: {status} {body}");
        let record = git.only_record("GIT_CONNECTION_CREATED");
        assert_eq!(record["provider_id"], PROVIDER);
        assert_eq!(record["account_name"], "example-account");
        assert_ne!(record["connection_id"], CONNECTION);
        assert_eq!(
            record["credentials_set"],
            serde_json::json!(["access_token", "refresh_token"])
        );
        assert!(!record.to_string().contains(&state), "{record}");
    }
}

#[tokio::test]
async fn a_write_succeeds_when_it_cannot_be_audited() {
    let broken = RecordingAudit {
        broken: true,
        ..Default::default()
    };
    let Some(git) = Harness::with_audit(broken).await else {
        return;
    };
    let uri = format!("/git-connections/{CONNECTION}");
    let (status, body) = git.send("DELETE", &uri, None, true).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let uri = format!("/git-providers/{PROVIDER}");
    let (status, body) = git.send("DELETE", &uri, None, true).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(git.audit.records.lock().unwrap().len(), 2);
}
