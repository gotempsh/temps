// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use axum::body::Body;
use axum::http::Request;
use sea_orm::{ActiveModelTrait, EntityTrait, Set};
use temps_auth::{DefaultSensitiveActionAuthorizer, Role};
use temps_core::EncryptionService;
use temps_test_utils::TestDatabase;
use tower::ServiceExt;

use super::super::refused_saves::explain_refused_saves;
use super::*;

/// A server whose key does not open the stored secret, and an administrator who
/// just confirmed a second factor.
struct Installation {
    database: TestDatabase,
    encryption: Arc<EncryptionService>,
    data_keys: Arc<DataKeys>,
    user: temps_entities::users::Model,
    session_id: i32,
    routes: Router,
}

async fn in_doubt() -> Option<Installation> {
    let database = match TestDatabase::with_migrations().await {
        Ok(database) => database,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&format!("{error:#}")) => {
            eprintln!("Skipping: no database and no container runtime: {error:#}");
            return None;
        }
        Err(error) => panic!("could not migrate a test database: {error:#}"),
    };
    let db = database.connection_arc();
    let original = EncryptionService::new(&"a".repeat(64)).unwrap();
    database
        .execute_sql(&format!(
            "INSERT INTO notification_providers \
             (name, provider_type, config, enabled, created_at, updated_at) \
             VALUES ('mail', 'email', '{}', true, now(), now())",
            original.encrypt_string("{}").unwrap()
        ))
        .await
        .unwrap();
    let encryption = Arc::new(EncryptionService::new(&"b".repeat(64)).unwrap());
    let provider = Arc::new(encryption.local_key_provider());
    let data_keys = Arc::new(DataKeys::new(db.clone(), encryption.clone(), provider));
    data_keys.ensure_derivation_key().await.expect("it starts");

    let now = chrono::Utc::now();
    let user = temps_entities::users::ActiveModel {
        name: Set("Admin".to_string()),
        email: Set("admin@example.com".to_string()),
        email_verified: Set(true),
        mfa_enabled: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    let session = temps_entities::sessions::ActiveModel {
        user_id: Set(user.id),
        session_token: Set("a-session".to_string()),
        expires_at: Set(now + chrono::Duration::days(1)),
        mfa_pending: Set(false),
        step_up_expires_at: Set(Some(now + chrono::Duration::minutes(5))),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    let config = temps_config::ServerConfig::new(
        "127.0.0.1:0".to_string(),
        "postgresql://test@localhost/test".to_string(),
        None,
        None,
    )
    .unwrap();
    let geoip = Arc::new(temps_geo::GeoIpService::Mock(
        temps_geo::MockGeoIpService::new(),
    ));
    let addresses = Arc::new(temps_geo::IpAddressService::new(db.clone(), geoip));
    // Once a key is kept nothing is read any more: a database that answers nothing
    // must not make a failure of it.
    let gone =
        Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
    let routes =
        configure_keep_encryption_key_routes().with_state(Arc::new(KeepEncryptionKeyState {
            config_service: Arc::new(ConfigService::new(Arc::new(config), gone)),
            encryption_service: encryption.clone(),
            data_keys: data_keys.clone(),
            sensitive_action_authorizer: Arc::new(DefaultSensitiveActionAuthorizer::new(
                db.clone(),
            )),
            audit_service: Arc::new(temps_audit::AuditService::new(db, addresses)),
        }));
    Some(Installation {
        database,
        encryption,
        data_keys,
        user,
        session_id: session.id,
        routes,
    })
}

impl Installation {
    fn admin(&self) -> AuthContext {
        self.person(Role::Admin)
    }

    fn person(&self, role: Role) -> AuthContext {
        AuthContext::new_persisted_session(self.user.clone(), role, self.session_id)
    }

    /// Asks to keep the key `key`.
    async fn keep(&self, auth: Option<AuthContext>, key: &str) -> (StatusCode, serde_json::Value) {
        let mut request = Request::builder()
            .method("POST")
            .uri("/settings/encryption-key/keep")
            .header("content-type", "application/json")
            .extension(RequestMetadata {
                ip_address: "192.0.2.10".into(),
                user_agent: "a browser".into(),
                headers: Default::default(),
                visitor_id_cookie: None,
                session_id_cookie: None,
                base_url: "http://localhost".into(),
                scheme: "http".into(),
                host: "localhost".into(),
                is_secure: false,
            })
            .body(Body::from(serde_json::json!({ "key": key }).to_string()))
            .unwrap();
        if let Some(auth) = auth {
            request.extensions_mut().insert(auth);
        }
        answer(self.routes.clone().oneshot(request).await.unwrap()).await
    }

    async fn is_kept(&self) -> bool {
        temps_config::installation_key_is_recorded(
            self.database.connection_arc().as_ref(),
            &self.encryption,
        )
        .await
        .unwrap()
    }

    async fn audited(&self) -> Vec<temps_entities::audit_logs::Model> {
        temps_entities::audit_logs::Entity::find()
            .all(self.database.connection_arc().as_ref())
            .await
            .unwrap()
    }
}

async fn answer(response: axum::response::Response) -> (StatusCode, serde_json::Value) {
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap_or_default())
}

#[tokio::test]
async fn an_administrator_keeps_the_key_they_saw() {
    let Some(server) = in_doubt().await else {
        return;
    };
    let own = server.data_keys.own_key();
    let (status, body) = server.keep(Some(server.admin()), &own).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "confirmed");
    assert_eq!(body["key"], own);
    assert_eq!(body["can_be_kept"], false);
    assert_eq!(body["refuses_secrets"], false);
    assert_eq!(body["started_in_spite_of_the_record"], false);
    assert!(server.is_kept().await);

    let entries = server.audited().await;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].operation_type, ENCRYPTION_KEY_KEPT);
    assert_eq!(entries[0].user_id, Some(server.user.id));
    let data: serde_json::Value = serde_json::from_str(&entries[0].data).unwrap();
    assert_eq!(data["key"], own);
    assert_eq!(data["secrets_opened"], 0);
    assert_eq!(data["secrets_tried"], 1);
    assert_eq!(
        data["unopened"],
        serde_json::json!(["notification_providers.config"])
    );

    let (status, body) = server.keep(Some(server.admin()), &own).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["title"], "Encryption Key On Record");
}

/// Servers that share a database note their doubt in one place, and each still says
/// what it found itself.
#[tokio::test]
async fn a_server_does_not_show_what_another_one_found() {
    let Some(server) = in_doubt().await else {
        return;
    };
    let db = server.database.connection_arc();
    let own = Arc::new(EncryptionService::new(&"c".repeat(64)).unwrap());
    server
        .database
        .execute_sql(&format!(
            "INSERT INTO notification_providers \
             (name, provider_type, config, enabled, created_at, updated_at) \
             VALUES ('chat', 'slack', '{}', true, now(), now())",
            own.encrypt_string("{}").unwrap()
        ))
        .await
        .unwrap();
    let provider = Arc::new(own.local_key_provider());
    let other = Arc::new(DataKeys::new(db.clone(), own.clone(), provider));
    other.ensure_derivation_key().await.expect("it starts");

    for (encryption, data_keys, opened, tried) in [
        (&server.encryption, &server.data_keys, 0, 1),
        (&own, &other, 1, 2),
    ] {
        let config = temps_config::ServerConfig::new(
            "127.0.0.1:0".to_string(),
            "postgresql://test@localhost/test".to_string(),
            None,
            None,
        )
        .unwrap();
        let state = Arc::new(super::super::EncryptionKeyHandlerState {
            config_service: Arc::new(ConfigService::new(Arc::new(config), db.clone())),
            encryption_service: encryption.clone(),
            data_keys: Some(data_keys.clone()),
        });
        let routes = super::super::configure_encryption_key_routes().with_state(state);
        let request = Request::builder()
            .uri("/settings/encryption-key")
            .extension(server.admin())
            .body(Body::empty())
            .unwrap();
        let (status, body) = answer(routes.oneshot(request).await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["can_be_kept"], true);
        assert_eq!(
            (&body["secrets_opened"], &body["secrets_tried"]),
            (&serde_json::json!(opened), &serde_json::json!(tried)),
            "{body}"
        );
    }
}

#[tokio::test]
async fn nobody_else_keeps_a_key() {
    let Some(mut server) = in_doubt().await else {
        return;
    };
    let own = server.data_keys.own_key();
    let user = server.user.clone();
    let api_key = AuthContext::new_api_key(user.clone(), Some(Role::Admin), None, "k".into(), 1);
    let token = AuthContext::new_deployment_token(1, None, None, 1, "t".into(), Vec::new());
    for (auth, expected) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some(server.person(Role::User)), StatusCode::FORBIDDEN),
        (Some(server.person(Role::Reader)), StatusCode::FORBIDDEN),
        (Some(api_key), StatusCode::FORBIDDEN),
        (
            Some(AuthContext::new_cli_token(user, Role::Admin)),
            StatusCode::FORBIDDEN,
        ),
        (Some(token), StatusCode::FORBIDDEN),
    ] {
        let who = format!("{auth:?}");
        let (status, body) = server.keep(auth, &own).await;
        assert_eq!(status, expected, "{who}: {body}");
    }

    // The second factor was confirmed too long ago.
    server
        .database
        .execute_sql("UPDATE sessions SET step_up_expires_at = now() - interval '1 minute'")
        .await
        .unwrap();
    let (status, body) = server.keep(Some(server.admin()), &own).await;
    assert_eq!(status, StatusCode::PRECONDITION_REQUIRED, "{body}");
    // There is none.
    server.user.mfa_enabled = false;
    let (status, body) = server.keep(Some(server.admin()), &own).await;
    assert_eq!(status, StatusCode::PRECONDITION_REQUIRED, "{body}");

    assert!(!server.is_kept().await);
    assert!(server
        .audited()
        .await
        .iter()
        .all(|entry| entry.operation_type != ENCRYPTION_KEY_KEPT));
}

#[tokio::test]
async fn another_key_than_the_one_seen_is_not_kept() {
    let Some(server) = in_doubt().await else {
        return;
    };
    let (status, body) = server
        .keep(Some(server.admin()), "local:0123456789abcdef")
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["title"], "Encryption Key Changed");
    assert!(!server.is_kept().await);

    server
        .database
        .execute_sql("DELETE FROM encryption_key_doubts")
        .await
        .unwrap();
    let own = server.data_keys.own_key();
    let (status, body) = server.keep(Some(server.admin()), &own).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["title"], "Encryption Key Not In Doubt");
}

#[tokio::test]
async fn a_decision_that_cannot_be_audited_is_not_made() {
    let Some(server) = in_doubt().await else {
        return;
    };
    server
        .database
        .execute_sql(
            "ALTER TABLE audit_logs ADD CONSTRAINT full_disk CHECK (operation_type = 'none')",
        )
        .await
        .unwrap();
    let own = server.data_keys.own_key();
    let (status, body) = server.keep(Some(server.admin()), &own).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!body.to_string().contains("full_disk"), "{body}");
    assert!(!server.is_kept().await);
}

/// Routes that save a secret, each with its own words for a failure.
fn saving(server: &Installation) -> Router {
    let encryption = server.encryption.clone();
    let save = move || {
        let encryption = encryption.clone();
        async move {
            match encryption.encrypt_string("entered") {
                Ok(_) => (StatusCode::CREATED, "saved"),
                Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "it went wrong"),
            }
        }
    };
    let data_keys = server.data_keys.clone();
    let missing = || async { (StatusCode::NOT_FOUND, "no such thing") };
    // As handlers finish a write and its audit entry for a client that has gone.
    let detached = {
        let encryption = server.encryption.clone();
        move || {
            temps_core::detached_write::run_to_completion("save a secret", async move {
                encryption
                    .encrypt_string("entered")
                    .map_err(|_| temps_core::error_builder::internal_server_error().build())
            })
        }
    };
    let finished =
        axum::middleware::from_fn(temps_core::completed_writes::run_writes_to_completion);
    Router::new()
        .route("/secrets", post(save.clone()).get(save))
        .route("/missing", post(missing))
        .route("/detached", post(detached).layer(finished))
        .layer(axum::middleware::from_fn(move |request, next| {
            explain_refused_saves(data_keys.clone(), request, next)
        }))
}

async fn send(routes: &Router, method: &str, path: &str) -> (StatusCode, String) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .unwrap();
    let response = routes.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

#[tokio::test]
async fn a_refused_save_says_why_and_how_to_go_on() {
    let Some(server) = in_doubt().await else {
        return;
    };
    let routes = saving(&server);
    let (status, body) = send(&routes, "POST", "/secrets").await;
    assert_eq!(status, StatusCode::CONFLICT);
    for part in [
        "encryption-key-does-not-fit",
        "original encryption_key",
        "notice at the top of the console",
        "temps encryption-key keep",
    ] {
        assert!(body.contains(part), "{part}: {body}");
    }
    let (status, body) = send(&routes, "POST", "/detached").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.contains("temps encryption-key keep"), "{body}");
    // What has another reason keeps its answer, and so does what only reads.
    let (status, body) = send(&routes, "POST", "/missing").await;
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::NOT_FOUND, "no such thing")
    );
    let (status, _) = send(&routes, "GET", "/secrets").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);

    // Kept on another server a moment ago: this one saves at the next request.
    let own = Arc::new(EncryptionService::new(&"b".repeat(64)).unwrap());
    let provider = Arc::new(own.local_key_provider());
    let other = DataKeys::new(server.database.connection_arc(), own, provider);
    let key = other.own_key();
    let recorded = other.keep_key(&key, |_, _| Box::pin(async { Ok(()) }));
    recorded.await.expect("it is kept");
    let (status, body) = send(&routes, "POST", "/secrets").await;
    assert_eq!((status, body.as_str()), (StatusCode::CREATED, "saved"));
}
