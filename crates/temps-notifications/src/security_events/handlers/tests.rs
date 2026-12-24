// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Mutex;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, MockDatabase, Set};
use temps_core::security_events::{NOTIFICATION_SETTINGS_RULE_KEY, SECURITY_EVENT_RULES};
use temps_core::{AuditEventSink, AuditEventTap, AuditedEvent};
use temps_entities::{audit_logs, notification_providers};
use temps_geo::geoip_service::{GeoIpService, MockGeoIpService};
use temps_geo::IpAddressService;
use temps_test_utils::TestDatabase;
use tower::ServiceExt;

use super::*;

/// Records what the audit writer offers to the notifier.
#[derive(Default)]
struct RecordingSink {
    offered: Mutex<Vec<AuditedEvent>>,
}

impl RecordingSink {
    /// What was offered: operation type and stored payload.
    fn events(&self) -> Vec<(String, serde_json::Value)> {
        self.offered
            .lock()
            .unwrap()
            .iter()
            .map(|event| {
                (
                    event.operation_type.clone(),
                    serde_json::from_str(&event.data).unwrap(),
                )
            })
            .collect()
    }
}

impl AuditEventSink for RecordingSink {
    fn accepts(&self, _operation_type: &str) -> bool {
        true
    }

    fn offer(&self, event: AuditedEvent) {
        self.offered.lock().unwrap().push(event);
    }
}

/// The real audit writer over `db`, telling `sink` about what it stores.
fn audit_over(db: Arc<DatabaseConnection>, sink: Arc<RecordingSink>) -> Arc<AuditService> {
    let geoip = Arc::new(GeoIpService::Mock(MockGeoIpService::new()));
    let ip_service = Arc::new(IpAddressService::new(db.clone(), geoip));
    let tap = Arc::new(AuditEventTap::new());
    tap.install(sink).unwrap();
    Arc::new(AuditService::new(db, ip_service).with_event_tap(tap))
}

fn state_over(
    db: Arc<DatabaseConnection>,
    audit: Arc<RecordingSink>,
) -> Arc<SecurityNotificationState> {
    let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
        "security-notification-handler-test",
    ));
    Arc::new(SecurityNotificationState::new(
        Arc::new(SecurityNotificationSettingsService::new(db.clone())),
        Arc::new(NotificationService::new(db.clone(), encryption)),
        Arc::new(SecurityEventStats::default()),
        audit_over(db, audit),
    ))
}

fn auth(role: temps_authz::Role) -> temps_authz::AuthContext {
    let now = chrono::Utc::now();
    let user = temps_entities::users::Model {
        id: 0,
        name: "Ada".to_string(),
        email: "ada@example.test".to_string(),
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
    };
    temps_authz::AuthContext::new_session(user, role)
}

fn metadata() -> RequestMetadata {
    RequestMetadata {
        ip_address: "203.0.113.9".to_string(),
        user_agent: "handler-test".to_string(),
        headers: axum::http::HeaderMap::new(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "http://localhost".to_string(),
        scheme: "http".to_string(),
        host: "localhost".to_string(),
        is_secure: false,
    }
}

/// Send `method /security-notifications` with `body`, as `auth` (anonymous
/// when `None`).
async fn send(
    state: Arc<SecurityNotificationState>,
    method: &str,
    body: Option<serde_json::Value>,
    auth: Option<temps_authz::AuthContext>,
) -> (StatusCode, serde_json::Value) {
    send_from(state, method, body, auth, false).await
}

/// [`send`], as the assistant when `assistant`.
async fn send_from(
    state: Arc<SecurityNotificationState>,
    method: &str,
    body: Option<serde_json::Value>,
    auth: Option<temps_authz::AuthContext>,
    assistant: bool,
) -> (StatusCode, serde_json::Value) {
    let mut request = Request::builder()
        .method(method)
        .uri("/security-notifications");
    if body.is_some() {
        request = request.header("content-type", "application/json");
    }
    let mut request = request
        .body(match body {
            Some(body) => Body::from(body.to_string()),
            None => Body::empty(),
        })
        .unwrap();
    request.extensions_mut().insert(metadata());
    if let Some(auth) = auth {
        request.extensions_mut().insert(auth);
    }
    if assistant {
        request.extensions_mut().insert(AiToolCall);
    }
    let response = configure_routes()
        .with_state(state)
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            serde_json::Value::String(String::from_utf8_lossy(&bytes).into_owned())
        })
    };
    (status, json)
}

fn approve(key: &str, approved: bool) -> serde_json::Value {
    serde_json::json!({"destinations": [{"key": key, "approved": approved}]})
}

fn turn(key: &str, enabled: bool) -> serde_json::Value {
    serde_json::json!({"events": [{"key": key, "enabled": enabled}]})
}

/// A state whose database would fail any query: the guards must answer first.
fn unreachable_state() -> Arc<SecurityNotificationState> {
    state_over(
        Arc::new(MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection()),
        Arc::new(RecordingSink::default()),
    )
}

#[tokio::test]
async fn both_endpoints_require_authentication() {
    for (method, body) in [
        ("GET", None),
        ("PUT", Some(turn("administrator_granted", false))),
    ] {
        let (status, _) = send(unreachable_state(), method, body, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method}");
    }
}

#[tokio::test]
async fn a_user_without_the_settings_permissions_is_refused() {
    for role in [temps_authz::Role::User, temps_authz::Role::Reader] {
        let (status, body) = send(unreachable_state(), "GET", None, Some(auth(role.clone()))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "GET as {role}");
        assert_eq!(
            body["type"], "https://temps.sh/probs/insufficient-permissions",
            "{body}"
        );
        assert_eq!(body["required_permission"], "settings:read");

        let audit = Arc::new(RecordingSink::default());
        let state = state_over(
            Arc::new(MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection()),
            audit.clone(),
        );
        let (status, _) = send(
            state,
            "PUT",
            Some(turn("administrator_granted", false)),
            Some(auth(role.clone())),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "PUT as {role}");
        assert!(audit.events().is_empty());
    }
}

/// The assistant acts with an administrator's permissions, and text it reads
/// must not be able to redirect or silence security notifications.
#[tokio::test]
async fn the_assistant_cannot_change_the_settings_or_who_receives_them() {
    for body in [
        turn("administrator_granted", false),
        approve("provider:1", true),
        approve("provider:1", false),
    ] {
        let (status, problem) = send_from(
            unreachable_state(),
            "PUT",
            Some(body),
            Some(auth(temps_authz::Role::Admin)),
            true,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
        assert_eq!(problem["error_code"], "FORBIDDEN", "{problem}");
        assert!(problem["timestamp"].is_string(), "{problem}");
        assert_eq!(
            problem["type"],
            "https://temps.sh/probs/security-notification-destination-protected"
        );
    }
}

#[tokio::test]
async fn invalid_changes_answer_400_as_problem_details() {
    for (body, problem_type, title, key) in [
        (
            turn("not_an_event", false),
            "https://temps.sh/probs/unknown-security-notification",
            "Unknown security notification",
            Some("not_an_event"),
        ),
        (
            turn(NOTIFICATION_SETTINGS_RULE_KEY, false),
            "https://temps.sh/probs/security-notification-always-on",
            "Security notification cannot be turned off",
            Some(NOTIFICATION_SETTINGS_RULE_KEY),
        ),
        (
            serde_json::json!({"events": [
                {"key": "administrator_granted", "enabled": false},
                {"key": "administrator_granted", "enabled": true}
            ]}),
            "https://temps.sh/probs/duplicate-security-notification",
            "Security notification listed twice",
            Some("administrator_granted"),
        ),
        (
            approve("slack", true),
            "https://temps.sh/probs/unknown-security-notification-destination",
            "Unknown notification destination",
            Some("slack"),
        ),
        // Temps Cloud delivers nothing here, so there is nothing to approve.
        (
            approve("temps_cloud", true),
            "https://temps.sh/probs/unknown-security-notification-destination",
            "Unknown notification destination",
            Some("temps_cloud"),
        ),
        (
            serde_json::json!({"destinations": [
                {"key": "provider:4", "approved": true},
                {"key": "provider:4", "approved": false}
            ]}),
            "https://temps.sh/probs/duplicate-security-notification-destination",
            "Notification destination listed twice",
            Some("provider:4"),
        ),
        (
            serde_json::json!({}),
            "https://temps.sh/probs/no-security-notification-changes",
            "No security notification to change",
            None,
        ),
        (
            serde_json::json!({"events": []}),
            "https://temps.sh/probs/no-security-notification-changes",
            "No security notification to change",
            None,
        ),
    ] {
        let audit = Arc::new(RecordingSink::default());
        let state = state_over(
            Arc::new(MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection()),
            audit.clone(),
        );

        let (status, problem) = send(
            state,
            "PUT",
            Some(body),
            Some(auth(temps_authz::Role::Admin)),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
        assert_eq!(problem["type"], problem_type);
        assert_eq!(problem["title"], title);
        assert!(problem["detail"].as_str().is_some_and(|d| !d.is_empty()));
        if let Some(key) = key {
            assert_eq!(problem["key"], key);
        }
        assert!(audit.events().is_empty(), "a refused change is not audited");
    }
}

#[tokio::test]
async fn a_database_failure_answers_500_without_the_database_error() {
    let state = state_over(
        Arc::new(
            MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_errors([sea_orm::DbErr::Custom(
                    "connection to 10.0.0.5 refused".to_string(),
                )])
                .into_connection(),
        ),
        Arc::new(RecordingSink::default()),
    );

    let (status, problem) = send(state, "GET", None, Some(auth(temps_authz::Role::Admin))).await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        problem["title"],
        "Security notification settings unavailable"
    );
    assert!(!problem.to_string().contains("10.0.0.5"), "{problem}");
    assert!(
        problem["detail"]
            .as_str()
            .is_some_and(|detail| detail.starts_with("Failed to load security notification")),
        "{problem}"
    );
}

/// The answer says what was not changed; the reason, which may quote the
/// database, is in the server log.
#[test]
fn a_change_that_was_not_recorded_names_what_was_not_changed() {
    let problem = Problem::from(SecurityNotificationSettingsError::NotRecorded {
        change: Box::new(
            crate::security_events::settings::SecurityNotificationUpdate {
                turned_off: vec!["administrator_granted"],
                destinations_removed: vec!["On-call (slack, provider:3)".to_string()],
                ..Default::default()
            },
        ),
        source: temps_core::audit::AuditError::Write {
            operation: "SECURITY_NOTIFICATIONS_UPDATED".to_string(),
            source: "connection to 10.0.0.5 refused".into(),
        },
    });
    let body = format!("{:?}", problem.body);
    assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
    for named in ["administrator_granted", "On-call (slack, provider:3)"] {
        assert!(body.contains(named), "{named}: {body}");
    }
    assert!(!body.contains("10.0.0.5"), "{body}");
}

async fn test_db() -> Option<TestDatabase> {
    if !temps_test_utils::external_database_configured()
        && !temps_test_utils::docker_available().await
    {
        eprintln!("Skipping security notification handler test: database unavailable");
        return None;
    }
    Some(TestDatabase::with_migrations().await.unwrap())
}

fn event<'a>(body: &'a serde_json::Value, key: &str) -> &'a serde_json::Value {
    body["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["key"] == key)
        .unwrap_or_else(|| panic!("{key} is not listed in {body}"))
}

/// With no provider the section is still served: every notification is
/// listed and on, and the response says exactly what is missing and where
/// to fix it.
#[tokio::test]
async fn without_a_provider_the_settings_are_listed_with_what_is_missing() {
    let Some(mut test) = test_db().await else {
        return;
    };
    let state = state_over(test.connection_arc(), Arc::new(RecordingSink::default()));

    let (status, body) = send(state, "GET", None, Some(auth(temps_authz::Role::Admin))).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["configured"], false);
    assert_eq!(body["reason"], "No notification provider is configured");
    assert_eq!(body["setup_path"], "/settings/notifications/new");
    let events = body["events"].as_array().unwrap();
    assert_eq!(events.len(), SECURITY_EVENT_RULES.len());
    assert!(events.iter().all(|event| event["enabled"] == true));
    let granted = event(&body, "administrator_granted");
    assert_eq!(granted["label"], "Administrator created or promoted");
    assert_eq!(granted["severity"], "critical");
    assert_eq!(granted["can_be_turned_off"], true);
    assert_eq!(
        event(&body, NOTIFICATION_SETTINGS_RULE_KEY)["can_be_turned_off"],
        false
    );
    // What the page and the CLI show under the key alert: a key made with a
    // command on the server is outside it, and outside the audit log too.
    let key_created = event(&body, "administrator_api_key_created")["description"]
        .as_str()
        .unwrap();
    assert!(
        key_created.contains("Not covered, and not in the audit log")
            && key_created.contains("temps api-key"),
        "{key_created}"
    );
    assert_eq!(body["destinations"], serde_json::json!([]));
    assert_eq!(body["partly_delivered_events"], 0);
    assert_eq!(body["dropped_events"], 0);
    assert_eq!(body["queue_capacity"], SECURITY_EVENT_QUEUE_CAPACITY as u64);
    assert_eq!(
        body["remembered_networks_per_account"],
        MAX_REMEMBERED_NETWORKS_PER_ACCOUNT
    );
    test.cleanup().await;
}

/// An enabled provider and the routes that reach it are not enough: it
/// receives security notifications once an administrator approves it, and
/// approving and removing it are audited with its name.
#[tokio::test]
async fn a_provider_receives_them_once_an_administrator_approves_it() {
    let Some(mut test) = test_db().await else {
        return;
    };
    let db = test.connection_arc();
    let now = chrono::Utc::now();
    let provider = notification_providers::ActiveModel {
        name: Set("On-call channel".to_string()),
        provider_type: Set("slack".to_string()),
        config: Set("test-config".to_string()),
        enabled: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    let audit = Arc::new(RecordingSink::default());
    let state = state_over(db.clone(), audit.clone());
    let admin = || Some(auth(temps_authz::Role::Admin));
    let key = format!("provider:{}", provider.id);
    let listed = |approved: bool, enabled: bool| {
        serde_json::json!([{
            "key": key,
            "provider_id": provider.id,
            "name": "On-call channel",
            "destination_type": "slack",
            "enabled": enabled,
            "approved": approved,
        }])
    };

    let (status, body) = send(state.clone(), "GET", None, admin()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["destinations"], listed(false, true));
    assert_eq!(body["configured"], false);
    assert_eq!(
        body["reason"],
        "No destination is approved to receive security notifications"
    );
    assert_eq!(body["setup_path"], "/settings/notifications?tab=security");

    let (status, body) = send(state.clone(), "PUT", Some(approve(&key, true)), admin()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["destinations"], listed(true, true));
    assert_eq!(body["configured"], true);
    assert!(body["reason"].is_null(), "{body}");

    let mut disabled: notification_providers::ActiveModel = provider.clone().into();
    disabled.enabled = Set(false);
    disabled.update(db.as_ref()).await.unwrap();
    let (_, body) = send(state.clone(), "GET", None, admin()).await;
    assert_eq!(body["destinations"], listed(true, false));
    assert_eq!(
        body["reason"],
        "Every destination approved for security notifications is disabled or not connected"
    );
    // Nothing else could be approved in its place, so it links to enabling it.
    assert_eq!(body["setup_path"], "/settings/notifications");

    let (status, body) = send(state.clone(), "PUT", Some(approve(&key, false)), admin()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["destinations"], listed(false, false));

    let described = serde_json::json!([format!("On-call channel (slack, {key})")]);
    let events = audit.events();
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0].1["destinations_approved"], described);
    assert_eq!(events[0].1["destinations_removed"], serde_json::json!([]));
    assert_eq!(events[1].1["destinations_removed"], described);
    test.cleanup().await;
}

/// The link leads to what would help: enabling the approved provider,
/// connecting Temps Cloud, or approving a destination that can be sent to.
#[test]
fn the_gap_links_to_the_page_that_closes_it() {
    let destination =
        |provider_id: Option<i32>, enabled: bool, approved: bool| SecurityDestination {
            id: provider_id.map_or(
                SecurityDestinationId::TempsCloud,
                SecurityDestinationId::Provider,
            ),
            name: "A destination".to_string(),
            destination_type: "email".to_string(),
            enabled,
            approved,
        };
    const SECURITY_TAB: &str = "/settings/notifications?tab=security";
    for (destinations, setup_path) in [
        (vec![], Some("/settings/notifications/new")),
        (vec![destination(Some(1), true, false)], Some(SECURITY_TAB)),
        (
            vec![destination(Some(1), false, true)],
            Some("/settings/notifications"),
        ),
        (
            vec![destination(None, false, true)],
            Some("/settings/cloud"),
        ),
        (
            vec![
                destination(Some(1), false, true),
                destination(Some(2), true, false),
            ],
            Some(SECURITY_TAB),
        ),
        (
            vec![
                destination(Some(1), false, true),
                destination(None, true, true),
            ],
            None,
        ),
    ] {
        assert_eq!(delivery_gap(&destinations).map(|gap| gap.1), setup_path);
    }
}

#[tokio::test]
async fn turning_a_notification_off_stores_it_and_audits_who_did_it() {
    let Some(mut test) = test_db().await else {
        return;
    };
    let audit = Arc::new(RecordingSink::default());
    let state = state_over(test.connection_arc(), audit.clone());
    let admin = || Some(auth(temps_authz::Role::Admin));

    let (status, body) = send(
        state.clone(),
        "PUT",
        Some(turn("administrator_granted", false)),
        admin(),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(event(&body, "administrator_granted")["enabled"], false);
    assert!(event(&body, "administrator_granted")["updated_at"].is_string());
    assert_eq!(event(&body, "worker_node_enrolled")["enabled"], true);
    let events = audit.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, "SECURITY_NOTIFICATION_SETTINGS_UPDATED");
    assert_eq!(
        events[0].1["turned_off"],
        serde_json::json!(["administrator_granted"])
    );
    assert_eq!(events[0].1["turned_on"], serde_json::json!([]));
    assert_eq!(events[0].1["context"]["ip_address"], "203.0.113.9");

    // Saying it again changes nothing, so there is nothing to audit.
    let (status, _) = send(
        state.clone(),
        "PUT",
        Some(turn("administrator_granted", false)),
        admin(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(audit.events().len(), 1);

    // The stored setting is what the next read returns.
    let (_, body) = send(state.clone(), "GET", None, admin()).await;
    assert_eq!(event(&body, "administrator_granted")["enabled"], false);

    let (status, body) = send(
        state,
        "PUT",
        Some(turn("administrator_granted", true)),
        admin(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(event(&body, "administrator_granted")["enabled"], true);
    assert_eq!(
        audit.events()[1].1["turned_on"],
        serde_json::json!(["administrator_granted"])
    );
    test.cleanup().await;
}

/// The audit record is what tells the other administrators. When the
/// database refuses it the notification stays on, nothing is stored, and
/// nobody is told of a change that did not happen.
#[tokio::test]
async fn a_change_that_cannot_be_audited_is_not_kept() {
    let Some(mut test) = test_db().await else {
        return;
    };
    // One statement per call: a prepared statement holds a single command.
    test.execute_sql(
        "CREATE FUNCTION refuse_audit_rows() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'audit store unavailable'; END $$",
    )
    .await
    .unwrap();
    test.execute_sql(
        "CREATE TRIGGER refuse_audit_rows BEFORE INSERT ON audit_logs
         FOR EACH ROW EXECUTE FUNCTION refuse_audit_rows()",
    )
    .await
    .unwrap();
    let audit = Arc::new(RecordingSink::default());
    let state = state_over(test.connection_arc(), audit.clone());

    let (status, problem) = send(
        state.clone(),
        "PUT",
        Some(turn("administrator_granted", false)),
        Some(auth(temps_authz::Role::Admin)),
    )
    .await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{problem}");
    assert_eq!(
        problem["title"],
        "Security notification settings not changed"
    );
    assert!(audit.events().is_empty(), "nothing is announced");
    let (_, body) = send(state, "GET", None, Some(auth(temps_authz::Role::Admin))).await;
    assert_eq!(event(&body, "administrator_granted")["enabled"], true);
    test.cleanup().await;
}

/// The record is written through the settings transaction, so a change the
/// database refuses at commit leaves neither the setting nor its audit row,
/// and nobody is told of a change that did not happen. A deferred check fails
/// the settings row only at `COMMIT`, after the record was written.
#[tokio::test]
async fn a_change_whose_commit_fails_leaves_no_audit_record() {
    let Some(mut test) = test_db().await else {
        return;
    };
    // One statement per call: a prepared statement holds a single command.
    test.execute_sql(
        "CREATE FUNCTION refuse_settings_commit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'settings commit refused'; END $$",
    )
    .await
    .unwrap();
    test.execute_sql(
        "CREATE CONSTRAINT TRIGGER refuse_settings_commit
         AFTER INSERT OR UPDATE ON security_notification_settings
         DEFERRABLE INITIALLY DEFERRED
         FOR EACH ROW EXECUTE FUNCTION refuse_settings_commit()",
    )
    .await
    .unwrap();
    let audit = Arc::new(RecordingSink::default());
    let state = state_over(test.connection_arc(), audit.clone());

    let (status, problem) = send(
        state.clone(),
        "PUT",
        Some(turn("administrator_granted", false)),
        Some(auth(temps_authz::Role::Admin)),
    )
    .await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{problem}");
    let stored = audit_logs::Entity::find()
        .all(test.connection())
        .await
        .unwrap();
    assert!(stored.is_empty(), "{stored:?}");
    assert!(audit.events().is_empty(), "nothing is announced");
    let (_, body) = send(state, "GET", None, Some(auth(temps_authz::Role::Admin))).await;
    assert_eq!(event(&body, "administrator_granted")["enabled"], true);
    test.cleanup().await;
}

/// The change and its record share one connection: a pool of one, a
/// supported size, can still save a change. Writing the record through a
/// second connection would wait for the one the settings transaction holds
/// until the pool gave up, and roll the change back.
#[tokio::test]
async fn a_change_is_saved_and_recorded_with_a_single_database_connection() {
    let Some(mut test) = test_db().await else {
        return;
    };
    let mut options = sea_orm::ConnectOptions::new(test.database_url.clone());
    options
        .max_connections(1)
        .min_connections(1)
        .acquire_timeout(Duration::from_secs(5));
    let single = Arc::new(sea_orm::Database::connect(options).await.unwrap());
    let audit = Arc::new(RecordingSink::default());
    let state = state_over(single.clone(), audit.clone());

    let (status, body) = tokio::time::timeout(
        Duration::from_secs(30),
        send(
            state,
            "PUT",
            Some(turn("administrator_granted", false)),
            Some(auth(temps_authz::Role::Admin)),
        ),
    )
    .await
    .expect("the change finishes");

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(event(&body, "administrator_granted")["enabled"], false);
    let stored = audit_logs::Entity::find()
        .all(test.connection())
        .await
        .unwrap();
    assert_eq!(stored.len(), 1, "{stored:?}");
    assert_eq!(
        stored[0].operation_type,
        "SECURITY_NOTIFICATION_SETTINGS_UPDATED"
    );
    // Offered once committed, as the row that was stored.
    let offered = audit.offered.lock().unwrap().clone();
    assert_eq!(offered.len(), 1);
    assert_eq!(offered[0].audit_log_id, stored[0].id);
    drop(single);
    test.cleanup().await;
}
