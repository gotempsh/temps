// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult, Value};
use temps_core::notifications::{NotificationData, NotificationError as CoreNotificationError};
use temps_core::retry::RetryConfig;
use temps_core::security_events::{
    security_event_rule, security_operation, DEVICE_APPROVAL_METHOD,
    NOTIFICATION_CHANNELS_RULE_KEY, NOTIFICATION_SETTINGS_OPERATION,
    NOTIFICATION_SETTINGS_RULE_KEY, SECOND_FACTOR_SIGN_IN_OPERATION, SECURITY_EVENT_RULES,
    SIGN_IN_OPERATION,
};
use temps_core::{AuditEventTap, AuditLogger, AuditOperation, AuditedEvent, AuditedNetwork};
use temps_entities::security_notification_settings;

use super::*;
use crate::security_events::destinations::{DeliveryOutcome, SecurityDeliveryAttempt};
use crate::security_events::queue::{security_event_queue, Repeats};

/// Values planted in audit payloads that no notification may ever carry.
const PLANTED_SECRETS: &[&str] = &[
    "plaintext-password-value",
    "tk_live_plaintext_api_key",
    "oidc-client-secret-value",
    "join-token-value",
    "user-agent-chosen-by-the-caller",
];

#[derive(Clone, Copy)]
enum Behaviour {
    /// The one approved destination accepts the notification.
    Accept,
    /// No destination is approved.
    NoDestination,
    /// The one approved destination refuses it.
    Refuse,
    /// Destination 1 accepts it and destination 2 refuses it until the given
    /// attempt.
    SecondAcceptsAtAttempt(usize),
    /// The one approved destination accepts it for some of its recipients.
    AcceptForSome,
    /// Destination 1 accepts it and destination 2 does not answer in time.
    SecondTimesOut,
    /// The one approved destination does not answer in time until the given
    /// attempt.
    AnswersAtAttempt(usize),
    /// The one approved destination is not to be tried again: it rejected
    /// the notification for good, or its sender made its own attempts.
    GivesUp,
    /// Destination 1 accepts it and destination 2 is not to be tried again.
    SecondGivesUp,
    /// The one approved destination has not accepted it and its sender goes
    /// on trying by itself, and delivers it in the end or not.
    StillTrying(bool),
    /// Destination 1 accepts it and destination 2's sender goes on trying,
    /// and delivers it in the end or not.
    SecondStillTrying(bool),
    /// The one approved destination asks to wait this long, then accepts.
    AsksToWait(Duration),
    /// The send fails.
    Fail,
    /// The send never returns.
    Hang,
}

struct RecordingNotifier {
    behaviour: Behaviour,
    sent: Mutex<Vec<NotificationData>>,
    attempts: AtomicUsize,
    started: tokio::sync::Notify,
}

impl RecordingNotifier {
    fn new(behaviour: Behaviour) -> Arc<Self> {
        Arc::new(Self {
            behaviour,
            sent: Mutex::new(Vec::new()),
            attempts: AtomicUsize::new(0),
            started: tokio::sync::Notify::new(),
        })
    }

    fn sent(&self) -> Vec<NotificationData> {
        self.sent.lock().unwrap().clone()
    }

    fn only(&self) -> NotificationData {
        let sent = self.sent();
        assert_eq!(sent.len(), 1, "expected exactly one notification");
        sent.into_iter().next().unwrap()
    }
}

const FIRST: SecurityDestinationId = SecurityDestinationId::Provider(1);
const SECOND: SecurityDestinationId = SecurityDestinationId::Provider(2);

#[async_trait::async_trait]
impl SecurityEventDelivery for RecordingNotifier {
    async fn deliver(
        &self,
        notification: &NotificationData,
        skip: &HashSet<SecurityDestinationId>,
    ) -> Result<SecurityDeliveryAttempt, CoreNotificationError> {
        let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
        self.started.notify_one();
        let mut outcome = SecurityDeliveryAttempt::default();
        let mut answer = |id: SecurityDestinationId, accepts: bool| {
            if skip.contains(&id) {
                return;
            }
            if accepts {
                self.sent.lock().unwrap().push(notification.clone());
                outcome.accepted.push(id);
            } else {
                outcome.refused.push(id);
            }
        };
        match self.behaviour {
            Behaviour::Accept => answer(FIRST, true),
            Behaviour::NoDestination => {}
            Behaviour::Refuse => answer(FIRST, false),
            Behaviour::SecondAcceptsAtAttempt(accepts_at) => {
                answer(FIRST, true);
                answer(SECOND, attempt >= accepts_at);
            }
            Behaviour::AcceptForSome => {
                answer(FIRST, true);
                outcome.partly.push(FIRST);
            }
            Behaviour::SecondTimesOut => {
                answer(FIRST, true);
                outcome.timed_out.push(SECOND);
            }
            Behaviour::AnswersAtAttempt(answers_at) if attempt < answers_at => {
                outcome.timed_out.push(FIRST);
            }
            Behaviour::AnswersAtAttempt(_) => answer(FIRST, true),
            Behaviour::GivesUp => outcome.record(FIRST, DeliveryOutcome::GaveUp),
            Behaviour::SecondGivesUp => {
                answer(FIRST, true);
                outcome.record(SECOND, DeliveryOutcome::GaveUp);
            }
            Behaviour::StillTrying(_) => outcome.record(FIRST, DeliveryOutcome::StillTrying),
            Behaviour::SecondStillTrying(_) => {
                answer(FIRST, true);
                outcome.record(SECOND, DeliveryOutcome::StillTrying);
            }
            Behaviour::AsksToWait(wait) if attempt == 1 => {
                outcome.record(FIRST, DeliveryOutcome::TryAgain { after: Some(wait) });
            }
            Behaviour::AsksToWait(_) => answer(FIRST, true),
            Behaviour::Fail => {
                return Err(CoreNotificationError::SendError(
                    "provider unavailable".to_string(),
                ))
            }
            Behaviour::Hang => std::future::pending().await,
        }
        Ok(outcome)
    }

    async fn settled(
        &self,
        _notification: &NotificationData,
    ) -> Vec<(SecurityDestinationId, bool)> {
        match self.behaviour {
            Behaviour::StillTrying(delivers) => vec![(FIRST, delivers)],
            Behaviour::SecondStillTrying(delivers) => vec![(SECOND, delivers)],
            _ => Vec::new(),
        }
    }
}

fn dispatcher_over(
    db: MockDatabase,
    notifier: Arc<RecordingNotifier>,
) -> (SecurityEventDispatcher, Arc<SecurityEventStats>) {
    let db = Arc::new(db.into_connection());
    let stats = Arc::new(SecurityEventStats::default());
    let mut dispatcher = SecurityEventDispatcher::new(
        db.clone(),
        Arc::new(SecurityNotificationSettingsService::new(db)),
        notifier,
        stats.clone(),
    );
    dispatcher.send_retry = RetryConfig::new(3).with_base_delay(Duration::ZERO);
    (dispatcher, stats)
}

fn postgres() -> MockDatabase {
    MockDatabase::new(DatabaseBackend::Postgres)
}

/// The settings lookup finds no row: the notification is on.
fn setting_absent(db: MockDatabase) -> MockDatabase {
    db.append_query_results([Vec::<security_notification_settings::Model>::new()])
}

/// When [`event`] says its row was recorded.
const EVENT_RECORDED_AT: &str = "2026-03-04T05:06:07Z";

fn at(rfc3339: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(rfc3339)
        .unwrap()
        .with_timezone(&chrono::Utc)
}

/// A setting last changed before the events of these tests were recorded.
fn setting_stored(db: MockDatabase, key: &str, enabled: bool) -> MockDatabase {
    setting_changed_at(db, key, enabled, at("2026-01-01T00:00:00Z"))
}

fn setting_changed_at(
    db: MockDatabase,
    key: &str,
    enabled: bool,
    changed_at: chrono::DateTime<chrono::Utc>,
) -> MockDatabase {
    db.append_query_results([vec![security_notification_settings::Model {
        event_key: key.to_string(),
        enabled,
        updated_by: None,
        created_at: changed_at,
        updated_at: changed_at,
    }]])
}

fn actor_row(db: MockDatabase, name: &str, email: &str, is_administrator: bool) -> MockDatabase {
    db.append_query_results([vec![BTreeMap::from([
        ("name".to_string(), Value::from(name)),
        ("email".to_string(), Value::from(email)),
        (
            "is_administrator".to_string(),
            Value::from(is_administrator),
        ),
    ])]])
}

fn actor_missing(db: MockDatabase) -> MockDatabase {
    db.append_query_results([Vec::<BTreeMap<String, Value>>::new()])
}

/// The answer to whether the sign-in's network is remembered.
fn network_known(db: MockDatabase, known: bool) -> MockDatabase {
    db.append_exec_results([rows_affected(u64::from(known))])
}

/// The lock, the insert and the forgetting of networks beyond the limit.
fn network_remembered(db: MockDatabase) -> MockDatabase {
    db.append_exec_results([rows_affected(1), rows_affected(1), rows_affected(0)])
}

fn rows_affected(rows_affected: u64) -> MockExecResult {
    MockExecResult {
        last_insert_id: 0,
        rows_affected,
    }
}

fn lisbon() -> AuditedNetwork {
    AuditedNetwork {
        country: Some("Portugal".to_string()),
        country_code: Some("PT".to_string()),
        city: Some("Lisbon".to_string()),
        asn_number: Some(64500),
        asn_organization: Some("Example Networks".to_string()),
    }
}

fn event(
    operation_type: &str,
    actor_user_id: Option<i32>,
    data: serde_json::Value,
) -> AuditedEvent {
    AuditedEvent {
        audit_log_id: 31,
        operation_type: operation_type.to_string(),
        actor_user_id,
        ip_address: Some("203.0.113.9".to_string()),
        user_agent: "user-agent-chosen-by-the-caller".to_string(),
        data: data.to_string(),
        network: Some(lisbon()),
        recorded_at: at(EVENT_RECORDED_AT),
    }
}

/// A payload as the audit event serializes it, with values planted that a
/// notification must never show.
fn payload(fields: serde_json::Value) -> serde_json::Value {
    let mut payload = serde_json::json!({
        "context": {
            "user_id": 1,
            "ip_address": "203.0.113.9",
            "user_agent": "user-agent-chosen-by-the-caller"
        },
        "password": "plaintext-password-value",
        "api_key": "tk_live_plaintext_api_key",
        "client_secret": "oidc-client-secret-value",
        "join_token": "join-token-value"
    });
    for (name, value) in fields.as_object().unwrap() {
        payload[name] = value.clone();
    }
    payload
}

fn assert_no_secret(notification: &NotificationData) {
    let rendered = format!(
        "{}\n{}\n{:?}",
        notification.title, notification.message, notification.metadata
    );
    for secret in PLANTED_SECRETS {
        assert!(
            !rendered.contains(secret),
            "notification carries {secret}: {rendered}"
        );
    }
}

/// One audited event of a known type, sent by Ada (user 1): the sentence
/// that names the actor and the action, and the lines that name the object.
struct Case {
    operation: &'static str,
    actor: Option<i32>,
    fields: serde_json::Value,
    rule: &'static str,
    sentence: &'static str,
    object: &'static [&'static str],
}

fn cases() -> Vec<Case> {
    vec![
        Case {
            operation: "USER_CREATED",
            actor: Some(1),
            fields: serde_json::json!({"target_user_id": 7, "username": "sam", "assigned_roles": ["admin"]}),
            rule: "administrator_granted",
            sentence: "Ada <ada@example.test> created a user with an administrator role.",
            object: &["User: sam", "User ID: 7", "Roles: admin"],
        },
        Case {
            operation: "ROLE_ASSIGNED",
            actor: Some(1),
            fields: serde_json::json!({"target_user_id": 7, "username": "sam", "role": "admin"}),
            rule: "administrator_granted",
            sentence: "Ada <ada@example.test> gave a user an administrator role.",
            object: &["User: sam", "User ID: 7", "Role: admin"],
        },
        Case {
            operation: "USER_CREATED",
            actor: Some(1),
            fields: serde_json::json!({
                "target_user_id": 1, "username": "ada", "assigned_roles": ["admin"],
                "source": "oidc_sign_in", "provider_name": "workforce"
            }),
            rule: "administrator_granted",
            sentence: "Ada <ada@example.test> created a user with an administrator role.",
            object: &[
                "User: ada",
                "User ID: 1",
                "Roles: admin",
                "Granted through: oidc_sign_in",
                "Sign-in provider: workforce",
            ],
        },
        Case {
            operation: "ROLE_ASSIGNED",
            actor: Some(1),
            fields: serde_json::json!({
                "target_user_id": 1, "username": "ada", "role": "platform_admin",
                "source": "oidc_sign_in", "provider_name": "workforce"
            }),
            rule: "administrator_granted",
            sentence: "Ada <ada@example.test> gave a user an administrator role.",
            object: &[
                "User: ada",
                "Role: platform_admin",
                "Granted through: oidc_sign_in",
                "Sign-in provider: workforce",
            ],
        },
        Case {
            operation: "API_KEY_CREATED",
            actor: Some(1),
            fields: serde_json::json!({
                "api_key_id": 3, "api_key_name": "deploy", "role_type": "admin",
                "owner_user_id": 1, "project_id": null, "environment_id": null, "permissions": null
            }),
            rule: "administrator_api_key_created",
            sentence: "Ada <ada@example.test> created an API key with administrator access.",
            object: &[
                "API key: deploy",
                "API key ID: 3",
                "Role: admin",
                "Owner user ID: 1",
            ],
        },
        Case {
            operation: "API_KEY_CREATED",
            actor: Some(1),
            fields: serde_json::json!({
                "api_key_id": 4, "api_key_name": "ops", "role_type": "custom",
                "owner_user_id": 1, "project_id": null, "environment_id": null,
                "permissions": ["projects:read", "users:manage"]
            }),
            rule: "administrator_api_key_created",
            sentence: "Ada <ada@example.test> created an API key with administrator access.",
            object: &[
                "API key: ops",
                "Role: custom",
                "Permissions: projects:read; users:manage",
            ],
        },
        Case {
            operation: "NODE_REGISTERED",
            actor: None,
            fields: serde_json::json!({
                "node_id": 5, "name": "worker-a", "address": "10.90.0.4", "role": "worker"
            }),
            rule: "worker_node_enrolled",
            sentence: "A caller without a user account registered a worker node.",
            object: &[
                "Node: worker-a",
                "Node ID: 5",
                "Role: worker",
                "Node address: 10.90.0.4",
            ],
        },
        Case {
            operation: "NODE_PAIRING_CREATED",
            actor: Some(1),
            fields: serde_json::json!({"pairing_id": 9, "name": "worker-b", "node_endpoint": "198.51.100.7:51820"}),
            rule: "worker_node_enrolled",
            sentence: "Ada <ada@example.test> started pairing a worker node.",
            object: &[
                "Node: worker-b",
                "Pairing ID: 9",
                "Node endpoint: 198.51.100.7:51820",
            ],
        },
        Case {
            operation: "OIDC_PROVIDER_CREATED",
            actor: Some(1),
            fields: serde_json::json!({
                "provider_id": 4, "name": "workforce", "issuer_url": "https://idp.example.test",
                "template": "generic", "enabled": true, "jit_provisioning": true, "trust_idp_email": false
            }),
            rule: "single_sign_on_changed",
            sentence: "Ada <ada@example.test> created an OIDC provider.",
            object: &[
                "Provider: workforce",
                "Provider ID: 4",
                "Issuer: https://idp.example.test",
                "Enabled: yes",
                "Creates accounts on first sign-in: yes",
                "Accepts unverified email: no",
            ],
        },
        Case {
            operation: "OIDC_PROVIDER_UPDATED",
            actor: Some(1),
            fields: serde_json::json!({"provider_id": 4, "name": "workforce", "fields_changed": ["client_secret", "issuer_url"]}),
            rule: "single_sign_on_changed",
            sentence: "Ada <ada@example.test> changed an OIDC provider.",
            object: &[
                "Provider: workforce",
                "Provider ID: 4",
                "Changed fields: client_secret; issuer_url",
            ],
        },
        Case {
            operation: "OIDC_PROVIDER_DELETED",
            actor: Some(1),
            fields: serde_json::json!({"provider_id": 4, "name": "workforce", "issuer_url": "https://idp.example.test"}),
            rule: "single_sign_on_changed",
            sentence: "Ada <ada@example.test> deleted an OIDC provider.",
            object: &["Provider: workforce", "Provider ID: 4"],
        },
        Case {
            operation: "OIDC_ROLE_MAPPING_CREATED",
            actor: Some(1),
            fields: serde_json::json!({"provider_id": 4, "mapping_id": 12, "idp_group": "platform-team", "role": "admin", "priority": 1}),
            rule: "single_sign_on_changed",
            sentence: "Ada <ada@example.test> created an OIDC role mapping.",
            object: &[
                "Provider ID: 4",
                "Mapping ID: 12",
                "Identity provider group: platform-team",
                "Mapped role: admin",
            ],
        },
        Case {
            operation: "OIDC_ROLE_MAPPING_DELETED",
            actor: Some(1),
            fields: serde_json::json!({"mapping_id": 12}),
            rule: "single_sign_on_changed",
            sentence: "Ada <ada@example.test> deleted an OIDC role mapping.",
            object: &["Mapping ID: 12"],
        },
        Case {
            operation: "cloud.console_oidc_provider.revoked",
            actor: Some(1),
            fields: serde_json::json!({"action": "cloud.console_oidc_provider.revoked"}),
            rule: "single_sign_on_changed",
            sentence: "Ada <ada@example.test> deleted the OIDC provider that Temps Cloud manages for console access, and ended its sessions.",
            object: &[],
        },
        Case {
            operation: "project.compose_security.updated",
            actor: Some(1),
            fields: serde_json::json!({
                "project_id": 21, "actor": 1,
                "previous": {"allow_privileged": false},
                "policy": {"allow_privileged": true},
                "acknowledged_legacy_migration": false
            }),
            rule: "compose_security_policy_changed",
            sentence: "Ada <ada@example.test> changed a project's Compose security policy.",
            object: &[
                "Project ID: 21",
                "Previous policy: allow_privileged: no",
                "New policy: allow_privileged: yes",
            ],
        },
        Case {
            operation: "ADMIN_MFA_RESET",
            actor: Some(1),
            fields: serde_json::json!({"target_user_id": 7, "username": "sam", "sessions_revoked": 2}),
            rule: "mfa_reset_by_administrator",
            sentence: "Ada <ada@example.test> removed another user's second factor.",
            object: &["User: sam", "User ID: 7", "Sessions ended: 2"],
        },
        Case {
            operation: "SECURITY_SETTINGS_UPDATED",
            actor: Some(1),
            fields: serde_json::json!({"changes": {"require_mfa_for_admins": {"from": true, "to": false}}}),
            rule: "security_settings_changed",
            sentence: "Ada <ada@example.test> changed the instance's security settings.",
            object: &["Changes: require_mfa_for_admins: {from: yes, to: no}"],
        },
        Case {
            operation: "NOTIFICATION_PROVIDER_DELETED",
            actor: Some(1),
            fields: serde_json::json!({"provider_id": 2, "provider_type": "email", "action": "NOTIFICATION_PROVIDER_DELETED", "receives_security_events": true}),
            rule: NOTIFICATION_CHANNELS_RULE_KEY,
            sentence: "Ada <ada@example.test> deleted a notification provider that received security notifications.",
            object: &["Provider ID: 2", "Provider type: email"],
        },
        Case {
            operation: "USER_UPDATED",
            actor: Some(1),
            fields: serde_json::json!({
                "target_user_id": 7, "username": "sam", "previous_email": "sam@example.test",
                "new_values": {"email": "other@example.test"}, "affects_administrator": true
            }),
            rule: "administrator_account_changed",
            sentence: "Ada <ada@example.test> changed the email address of an administrator.",
            object: &[
                "User: sam",
                "Previous email address: sam@example.test",
                "New email address: other@example.test",
            ],
        },
        Case {
            operation: "ROLE_REMOVED",
            actor: Some(1),
            fields: serde_json::json!({"target_user_id": 7, "username": "sam", "role": "admin"}),
            rule: "administrator_account_changed",
            sentence: "Ada <ada@example.test> took an administrator role away from a user.",
            object: &["User: sam", "User ID: 7", "Role: admin"],
        },
        // Single sign-on changed the role, not the administrator who is
        // named as the actor because they signed in.
        Case {
            operation: "ROLE_REMOVED",
            actor: Some(1),
            fields: serde_json::json!({
                "target_user_id": 1, "username": "ada", "role": "admin",
                "source": "oidc_sign_in", "provider_name": "workforce"
            }),
            rule: "administrator_account_changed",
            sentence: "Ada <ada@example.test> took an administrator role away from a user.",
            object: &[
                "User: ada",
                "Role: admin",
                "Changed through: oidc_sign_in",
                "Sign-in provider: workforce",
            ],
        },
        Case {
            operation: "USER_DELETED",
            actor: Some(1),
            fields: serde_json::json!({"target_user_id": 7, "username": "sam", "affects_administrator": true}),
            rule: "administrator_account_changed",
            sentence: "Ada <ada@example.test> deleted an administrator.",
            object: &["User: sam", "User ID: 7"],
        },
        Case {
            operation: "API_KEY_ROTATED",
            actor: Some(1),
            fields: serde_json::json!({
                "api_key_id": 4, "api_key_name": "ops", "role_type": "custom",
                "permissions": ["settings:write"]
            }),
            rule: "administrator_api_key_created",
            sentence: "Ada <ada@example.test> rotated an API key with administrator access.",
            object: &["API key: ops", "Permissions: settings:write"],
        },
        Case {
            operation: "ADMIN_GATE_UPDATED",
            actor: Some(1),
            fields: serde_json::json!({
                "old_allowed_ips": ["203.0.113.0/24"], "new_allowed_ips": ["0.0.0.0/0"]
            }),
            rule: "console_access_changed",
            sentence: "Ada <ada@example.test> changed who may reach the console.",
            object: &[
                "Previously allowed addresses: 203.0.113.0/24",
                "Allowed addresses: 0.0.0.0/0",
            ],
        },
        Case {
            operation: "CLOUD_FEATURES_UPDATED",
            actor: Some(1),
            fields: serde_json::json!({
                "previous_features": {"notifications_enabled": true},
                "new_features": {"notifications_enabled": false},
                "receives_security_events": true
            }),
            rule: NOTIFICATION_CHANNELS_RULE_KEY,
            sentence: "Ada <ada@example.test> switched Temps Cloud notifications, which carry security notifications, on or off.",
            object: &[
                "Temps Cloud notifications before: yes",
                "Temps Cloud notifications: no",
            ],
        },
        Case {
            operation: NOTIFICATION_SETTINGS_OPERATION,
            actor: Some(1),
            fields: serde_json::json!({"turned_on": [], "turned_off": ["administrator_granted"]}),
            rule: NOTIFICATION_SETTINGS_RULE_KEY,
            sentence:
                "Ada <ada@example.test> changed which security notifications are sent, or to whom.",
            object: &["Turned off: administrator_granted"],
        },
    ]
}

/// The queries a case's dispatch makes, in order: the setting (unless the
/// notification is always on), then the actor (when the event has one).
fn database_for(case: &Case) -> MockDatabase {
    let rule = security_event_rule(case.rule).unwrap();
    let mut db = postgres();
    if rule.can_be_turned_off {
        db = setting_absent(db);
    }
    if case.actor.is_some() {
        db = actor_row(db, "Ada", "ada@example.test", true);
    }
    db
}

#[tokio::test]
async fn each_event_type_notifies_with_its_actor_and_object_and_no_secret() {
    for case in cases() {
        let notifier = RecordingNotifier::new(Behaviour::Accept);
        let (dispatcher, _stats) = dispatcher_over(database_for(&case), notifier.clone());

        let outcome = dispatcher
            .dispatch(&event(
                case.operation,
                case.actor,
                payload(case.fields.clone()),
            ))
            .await
            .unwrap_or_else(|error| panic!("{}: {error}", case.operation));

        assert_eq!(outcome, DispatchOutcome::Delivered, "{}", case.operation);
        let notification = notifier.only();
        let rule = security_event_rule(case.rule).unwrap();
        assert_eq!(notification.title, rule.label, "{}", case.operation);
        let lines: Vec<&str> = notification.message.lines().collect();
        assert_eq!(lines[0], case.sentence, "{}", case.operation);
        for expected in case.object {
            assert!(
                lines.contains(expected),
                "{}: missing {expected:?} in {lines:?}",
                case.operation
            );
        }
        assert!(lines.contains(&"From: 203.0.113.9 (Lisbon, Portugal; AS64500 Example Networks)"));
        assert!(lines.contains(&"When: 2026-03-04T05:06:07Z"));
        assert!(lines.contains(&format!("Audit log entry: 31 ({})", case.operation).as_str()));
        assert_eq!(
            notification.severity.as_deref(),
            Some(rule.severity.as_str())
        );
        assert_eq!(notification.metadata["event_kind"], case.rule);
        assert_eq!(notification.metadata["audit_log_id"], "31");
        assert_eq!(
            notification
                .metadata
                .get("actor_user_id")
                .map(String::as_str),
            case.actor.map(|_| "1")
        );
        assert!(
            notification.bypass_throttling,
            "{}: a security event must not be batched behind an earlier one",
            case.operation
        );
        assert_no_secret(&notification);
    }
}

/// The table above names every operation declared today. This one needs no
/// table: whatever is declared, now or later, yields a notification built
/// only from the rule's own fields.
#[tokio::test]
async fn every_declared_operation_yields_a_notification_from_declared_fields_only() {
    for rule in SECURITY_EVENT_RULES {
        for operation in rule.operations {
            if rule.condition == SecurityEventCondition::NewSignInNetwork {
                // Decided by the account's remembered networks; see below.
                continue;
            }
            let mut fields = serde_json::Map::new();
            for detail in rule.details {
                fields.insert(
                    detail.field.to_string(),
                    serde_json::Value::String(format!("value-of-{}", detail.field)),
                );
            }
            // Make the payload satisfy the rule's condition.
            for field in ["assigned_roles", "role", "role_type"] {
                if fields.contains_key(field) {
                    fields.insert(field.to_string(), serde_json::json!("admin"));
                }
            }
            if let SecurityEventCondition::SecurityDestination { field } = rule.condition {
                fields.insert(field.to_string(), serde_json::json!(true));
            }
            fields.insert(
                "undeclared".to_string(),
                serde_json::json!("plaintext-password-value"),
            );

            let mut db = postgres();
            if rule.can_be_turned_off {
                db = setting_absent(db);
            }
            let notifier = RecordingNotifier::new(Behaviour::Accept);
            let (dispatcher, _stats) = dispatcher_over(
                actor_row(db, "Ada", "ada@example.test", true),
                notifier.clone(),
            );

            let outcome = dispatcher
                .dispatch(&event(
                    operation.audit_operation,
                    Some(1),
                    payload(serde_json::Value::Object(fields)),
                ))
                .await
                .unwrap();

            assert_eq!(
                outcome,
                DispatchOutcome::Delivered,
                "{}",
                operation.audit_operation
            );
            let notification = notifier.only();
            assert_eq!(
                notification.message.lines().next().unwrap(),
                format!("Ada <ada@example.test> {}.", operation.action)
            );
            assert_no_secret(&notification);
        }
    }
}

#[tokio::test]
async fn an_event_that_does_not_meet_its_rule_sends_nothing_and_reads_nothing() {
    // No query results: any database read would fail the dispatch.
    for (operation, actor, fields) in [
        (
            "USER_CREATED",
            Some(1),
            serde_json::json!({"target_user_id": 7, "username": "sam", "assigned_roles": ["user"]}),
        ),
        (
            "ROLE_ASSIGNED",
            Some(1),
            serde_json::json!({"target_user_id": 7, "username": "sam", "role": "user"}),
        ),
        (
            "API_KEY_CREATED",
            Some(1),
            serde_json::json!({"api_key_id": 3, "api_key_name": "read", "role_type": "reader"}),
        ),
        (
            // An administrator removing their own second factor.
            "ADMIN_MFA_RESET",
            Some(7),
            serde_json::json!({"target_user_id": 7, "username": "sam", "sessions_revoked": 1}),
        ),
        (
            // The account is not an administrator's.
            "USER_DELETED",
            Some(1),
            serde_json::json!({"target_user_id": 7, "username": "sam", "affects_administrator": false}),
        ),
        (
            "ROLE_REMOVED",
            Some(1),
            serde_json::json!({"target_user_id": 7, "username": "sam", "role": "user"}),
        ),
        (
            // Temps Cloud was never approved to receive them.
            "CLOUD_LINK_DISCONNECTED",
            Some(1),
            serde_json::json!({"receives_security_events": false}),
        ),
        (
            "PROJECT_CREATED",
            Some(1),
            serde_json::json!({"project_id": 2}),
        ),
    ] {
        let notifier = RecordingNotifier::new(Behaviour::Accept);
        let (dispatcher, _stats) = dispatcher_over(postgres(), notifier.clone());

        let outcome = dispatcher
            .dispatch(&event(operation, actor, payload(fields)))
            .await
            .unwrap();

        assert_eq!(outcome, DispatchOutcome::NotASecurityEvent, "{operation}");
        assert!(notifier.sent().is_empty(), "{operation}");
    }
}

#[tokio::test]
async fn a_notification_turned_off_is_not_sent() {
    let notifier = RecordingNotifier::new(Behaviour::Accept);
    let (dispatcher, _stats) = dispatcher_over(
        setting_stored(postgres(), "administrator_granted", false),
        notifier.clone(),
    );

    let outcome = dispatcher
        .dispatch(&event(
            "ROLE_ASSIGNED",
            Some(1),
            payload(serde_json::json!({"target_user_id": 7, "username": "sam", "role": "admin"})),
        ))
        .await
        .unwrap();

    assert_eq!(outcome, DispatchOutcome::TurnedOff);
    assert!(notifier.sent().is_empty());
}

/// The worker can reach an event after an administrator turned its
/// notification off; what happened while it was on is still notified.
#[tokio::test]
async fn an_event_recorded_before_its_notification_was_turned_off_is_still_sent() {
    let notifier = RecordingNotifier::new(Behaviour::Accept);
    let (dispatcher, _stats) = dispatcher_over(
        actor_row(
            setting_changed_at(
                postgres(),
                "administrator_granted",
                false,
                at(EVENT_RECORDED_AT) + chrono::Duration::seconds(1),
            ),
            "Ada",
            "ada@example.test",
            true,
        ),
        notifier.clone(),
    );

    let outcome = dispatcher
        .dispatch(&event(
            "ROLE_ASSIGNED",
            Some(1),
            payload(serde_json::json!({"target_user_id": 7, "username": "sam", "role": "admin"})),
        ))
        .await
        .unwrap();

    assert_eq!(outcome, DispatchOutcome::Delivered);
    assert_eq!(notifier.sent().len(), 1);
}

/// Turning a notification off is announced whatever the settings say: the
/// announcement reads no setting at all, so no stored row can silence it.
#[tokio::test]
async fn turning_a_notification_off_is_always_announced_to_everyone() {
    let notifier = RecordingNotifier::new(Behaviour::Accept);
    // Only the actor is prepared: a settings read would consume it as the
    // wrong type and fail.
    let (dispatcher, _stats) = dispatcher_over(
        actor_row(postgres(), "Ada", "ada@example.test", true),
        notifier.clone(),
    );

    let outcome = dispatcher
        .dispatch(&event(
            NOTIFICATION_SETTINGS_OPERATION,
            Some(1),
            payload(serde_json::json!({
                "turned_on": [],
                "turned_off": ["administrator_granted", "worker_node_enrolled"]
            })),
        ))
        .await
        .unwrap();

    assert_eq!(outcome, DispatchOutcome::Delivered);
    let notification = notifier.only();
    assert!(notification.message.starts_with(
        "Ada <ada@example.test> changed which security notifications are sent, or to whom."
    ));
    assert!(notification
        .message
        .contains("Turned off: administrator_granted; worker_node_enrolled"));
    let (rule, _) = security_operation(NOTIFICATION_SETTINGS_OPERATION).unwrap();
    assert!(!rule.can_be_turned_off);
}

#[tokio::test]
async fn an_actor_whose_account_is_gone_is_named_by_its_id() {
    let notifier = RecordingNotifier::new(Behaviour::Accept);
    let (dispatcher, _stats) =
        dispatcher_over(actor_missing(setting_absent(postgres())), notifier.clone());

    dispatcher
        .dispatch(&event(
            "ROLE_ASSIGNED",
            Some(12),
            payload(serde_json::json!({"target_user_id": 7, "username": "sam", "role": "admin"})),
        ))
        .await
        .unwrap();

    assert!(notifier
        .only()
        .message
        .starts_with("User #12 gave a user an administrator role."));
}

fn sign_in(actor_user_id: Option<i32>) -> AuditedEvent {
    event(
        SIGN_IN_OPERATION,
        actor_user_id,
        payload(serde_json::json!({"success": true, "login_method": "password"})),
    )
}

#[tokio::test]
async fn an_administrator_signing_in_from_a_new_network_is_notified() {
    let notifier = RecordingNotifier::new(Behaviour::Accept);
    let db = setting_absent(network_remembered(network_known(
        actor_row(postgres(), "Ada", "ada@example.test", true),
        false,
    )));
    let (dispatcher, _stats) = dispatcher_over(db, notifier.clone());

    let outcome = dispatcher.dispatch(&sign_in(Some(1))).await.unwrap();

    assert_eq!(outcome, DispatchOutcome::Delivered);
    let notification = notifier.only();
    assert_eq!(
        notification.title,
        "Administrator sign-in from a new network"
    );
    assert_eq!(notification.severity.as_deref(), Some("warning"));
    let lines: Vec<&str> = notification.message.lines().collect();
    assert_eq!(
        lines[0],
        "Ada <ada@example.test> signed in from a network not seen for this account before."
    );
    assert!(lines.contains(&"Sign-in method: password"));
    assert!(lines.contains(&"From: 203.0.113.9 (Lisbon, Portugal; AS64500 Example Networks)"));
    assert_no_secret(&notification);
}

/// An account that uses a second factor finishes signing in under
/// `MFA_VERIFIED`, not `LOGIN_SUCCESS`: without it, administrators who use
/// one (all of them, when it is required) would never be reported.
#[tokio::test]
async fn a_sign_in_completed_with_a_second_factor_is_judged_too() {
    let notifier = RecordingNotifier::new(Behaviour::Accept);
    let db = setting_absent(network_remembered(network_known(
        actor_row(postgres(), "Ada", "ada@example.test", true),
        false,
    )));
    let (dispatcher, _stats) = dispatcher_over(db, notifier.clone());

    let outcome = dispatcher
        .dispatch(&event(
            SECOND_FACTOR_SIGN_IN_OPERATION,
            Some(1),
            payload(serde_json::json!({"username": "ada@example.test"})),
        ))
        .await
        .unwrap();

    assert_eq!(outcome, DispatchOutcome::Delivered);
    let notification = notifier.only();
    assert_eq!(
        notification.title,
        "Administrator sign-in from a new network"
    );
    assert!(notification.message.starts_with(
        "Ada <ada@example.test> signed in with a second factor from a network not seen for this account before."
    ));
    assert_no_secret(&notification);
}

#[tokio::test]
async fn a_sign_in_from_a_remembered_network_is_not_notified() {
    let notifier = RecordingNotifier::new(Behaviour::Accept);
    let (dispatcher, _stats) = dispatcher_over(
        network_known(actor_row(postgres(), "Ada", "ada@example.test", true), true),
        notifier.clone(),
    );

    let outcome = dispatcher.dispatch(&sign_in(Some(1))).await.unwrap();

    assert_eq!(outcome, DispatchOutcome::KnownNetwork);
    assert!(notifier.sent().is_empty());
}

/// Only administrators' networks are remembered: for anyone else nothing is
/// written (the mock has no further result to give) and nothing is sent.
#[tokio::test]
async fn a_sign_in_by_someone_who_is_not_an_administrator_is_ignored() {
    for db in [
        actor_row(postgres(), "Sam", "sam@example.test", false),
        actor_missing(postgres()),
    ] {
        let notifier = RecordingNotifier::new(Behaviour::Accept);
        let (dispatcher, _stats) = dispatcher_over(db, notifier.clone());

        let outcome = dispatcher.dispatch(&sign_in(Some(7))).await.unwrap();

        assert_eq!(outcome, DispatchOutcome::NotAnAdministrator);
        assert!(notifier.sent().is_empty());
    }

    let notifier = RecordingNotifier::new(Behaviour::Accept);
    let (dispatcher, _stats) = dispatcher_over(postgres(), notifier.clone());
    assert_eq!(
        dispatcher.dispatch(&sign_in(None)).await.unwrap(),
        DispatchOutcome::NotAnAdministrator
    );
}

#[tokio::test]
async fn a_sign_in_without_a_usable_address_is_not_judged() {
    let notifier = RecordingNotifier::new(Behaviour::Accept);
    let (dispatcher, _stats) = dispatcher_over(
        actor_row(postgres(), "Ada", "ada@example.test", true),
        notifier.clone(),
    );
    let mut event = sign_in(Some(1));
    event.ip_address = Some("unknown".to_string());
    event.network = None;

    assert_eq!(
        dispatcher.dispatch(&event).await.unwrap(),
        DispatchOutcome::UnknownNetwork
    );
    assert!(notifier.sent().is_empty());
}

/// While the notification is off the network is still remembered, so turning it back on does not
/// report every network used in the meantime.
#[tokio::test]
async fn a_new_network_is_remembered_while_its_notification_is_off() {
    let notifier = RecordingNotifier::new(Behaviour::Accept);
    let db = setting_stored(
        network_remembered(network_known(
            actor_row(postgres(), "Ada", "ada@example.test", true),
            false,
        )),
        "administrator_new_network_sign_in",
        false,
    );
    let connection = Arc::new(db.into_connection());
    let stats = Arc::new(SecurityEventStats::default());
    let dispatcher = SecurityEventDispatcher::new(
        connection.clone(),
        Arc::new(SecurityNotificationSettingsService::new(connection.clone())),
        notifier.clone(),
        stats,
    );

    let outcome = dispatcher.dispatch(&sign_in(Some(1))).await.unwrap();

    assert_eq!(outcome, DispatchOutcome::TurnedOff);
    assert!(notifier.sent().is_empty());
    drop(dispatcher);
    let statements: Vec<String> = Arc::try_unwrap(connection)
        .unwrap()
        .into_transaction_log()
        .iter()
        .flat_map(|transaction| transaction.statements())
        .map(|statement| statement.sql.clone())
        .collect();
    assert!(statements
        .iter()
        .any(|sql| sql.contains("INSERT INTO user_sign_in_networks")));
}

#[tokio::test]
async fn a_notification_no_destination_accepts_is_counted_as_undelivered() {
    let notifier = RecordingNotifier::new(Behaviour::Refuse);
    let (dispatcher, stats) = dispatcher_over(
        actor_row(setting_absent(postgres()), "Ada", "ada@example.test", true),
        notifier.clone(),
    );

    dispatcher
        .process(event(
            "ROLE_ASSIGNED",
            Some(1),
            payload(serde_json::json!({"target_user_id": 7, "username": "sam", "role": "admin"})),
        ))
        .await;

    // Every destination may be briefly down: the send is retried first.
    assert_eq!(notifier.attempts.load(Ordering::SeqCst), 3);
    assert_eq!(stats.undelivered(), 1);
    assert_eq!(stats.failed(), 0);
    assert_eq!(stats.delivered.load(Ordering::Relaxed), 0);
}

/// Nothing approved is not a transient failure: it is counted and not
/// retried.
#[tokio::test]
async fn without_an_approved_destination_the_notification_is_undelivered_at_once() {
    let notifier = RecordingNotifier::new(Behaviour::NoDestination);
    let (dispatcher, stats) = dispatcher_over(
        actor_row(setting_absent(postgres()), "Ada", "ada@example.test", true),
        notifier.clone(),
    );

    dispatcher.process(role_assigned()).await;

    assert_eq!(notifier.attempts.load(Ordering::SeqCst), 1);
    assert_eq!(stats.undelivered(), 1);
}

fn role_assigned() -> AuditedEvent {
    event(
        "ROLE_ASSIGNED",
        Some(1),
        payload(serde_json::json!({"target_user_id": 7, "username": "sam", "role": "admin"})),
    )
}

/// A destination that failed is tried again on its own: the one that accepted
/// the notification is not sent it twice, and when the other never recovers
/// the notification is reported as partly delivered, not as delivered.
#[tokio::test]
async fn only_the_destination_that_failed_is_tried_again() {
    for (accepts_at, outcome, sent, partly) in [
        (2, DispatchOutcome::Delivered, 2, 0),
        (9, DispatchOutcome::PartlyDelivered, 1, 1),
    ] {
        let notifier = RecordingNotifier::new(Behaviour::SecondAcceptsAtAttempt(accepts_at));
        let db = |db| actor_row(setting_absent(db), "Ada", "ada@example.test", true);
        let (dispatcher, stats) = dispatcher_over(db(db(postgres())), notifier.clone());

        assert_eq!(
            dispatcher.dispatch(&role_assigned()).await.unwrap(),
            outcome
        );
        assert_eq!(
            notifier.sent().len(),
            sent,
            "one per destination that accepted"
        );

        notifier.attempts.store(0, Ordering::SeqCst);
        dispatcher.process(role_assigned()).await;
        assert_eq!(stats.delivered.load(Ordering::Relaxed), 1);
        assert_eq!(stats.partly_delivered(), partly);
        assert_eq!(stats.undelivered(), 0);
    }
}

/// An email provider that missed a mailbox is not tried again, which would
/// repeat it to the others, and does not count as delivered.
#[tokio::test]
async fn a_destination_that_missed_some_recipients_counts_as_partly_delivered() {
    let notifier = RecordingNotifier::new(Behaviour::AcceptForSome);
    let (dispatcher, stats) = dispatcher_over(
        actor_row(setting_absent(postgres()), "Ada", "ada@example.test", true),
        notifier.clone(),
    );
    dispatcher.process(role_assigned()).await;
    assert_eq!(notifier.attempts.load(Ordering::SeqCst), 1);
    assert_eq!(stats.partly_delivered(), 1);
    assert_eq!(stats.undelivered(), 0);
}

/// Waiting again for a destination that does not answer would hold up every
/// event behind this one, so once somebody has the notification it is left
/// out. While nobody has it, it is tried again.
#[tokio::test]
async fn a_destination_that_does_not_answer_is_tried_again_only_while_nobody_was_told() {
    for (behaviour, attempts, outcome) in [
        (
            Behaviour::SecondTimesOut,
            1,
            DispatchOutcome::PartlyDelivered,
        ),
        (
            Behaviour::AnswersAtAttempt(2),
            2,
            DispatchOutcome::Delivered,
        ),
        (
            Behaviour::AnswersAtAttempt(9),
            3,
            DispatchOutcome::Undelivered,
        ),
    ] {
        let notifier = RecordingNotifier::new(behaviour);
        let (dispatcher, _stats) = dispatcher_over(
            actor_row(setting_absent(postgres()), "Ada", "ada@example.test", true),
            notifier.clone(),
        );
        assert_eq!(
            dispatcher.dispatch(&role_assigned()).await.unwrap(),
            outcome
        );
        assert_eq!(notifier.attempts.load(Ordering::SeqCst), attempts);
    }
}

/// A destination that rejected the notification for good, or whose sender
/// made the attempts it allows itself, is not started again: the dispatcher's
/// attempts would multiply with the sender's own.
#[tokio::test]
async fn a_destination_that_gave_up_is_not_tried_again() {
    for (behaviour, outcome) in [
        (Behaviour::GivesUp, DispatchOutcome::Undelivered),
        (Behaviour::SecondGivesUp, DispatchOutcome::PartlyDelivered),
    ] {
        let notifier = RecordingNotifier::new(behaviour);
        let (dispatcher, _stats) = dispatcher_over(
            actor_row(setting_absent(postgres()), "Ada", "ada@example.test", true),
            notifier.clone(),
        );
        assert_eq!(
            dispatcher.dispatch(&role_assigned()).await.unwrap(),
            outcome
        );
        assert_eq!(notifier.attempts.load(Ordering::SeqCst), 1);
    }
}

/// A destination whose sender goes on trying by itself is not started again
/// here, and the event is counted as what it is once that sender is done:
/// delivered when it got there, lost or partly delivered when it did not.
#[tokio::test]
async fn an_event_still_being_sent_is_counted_when_its_sender_is_done() {
    // (behaviour, somebody reached at once, then delivered, partly, undelivered)
    for (behaviour, reached_someone, counted) in [
        (Behaviour::StillTrying(true), false, (1, 0, 0)),
        (Behaviour::StillTrying(false), false, (0, 0, 1)),
        (Behaviour::SecondStillTrying(true), true, (1, 0, 0)),
        (Behaviour::SecondStillTrying(false), true, (1, 1, 0)),
    ] {
        let notifier = RecordingNotifier::new(behaviour);
        let (dispatcher, stats) = dispatcher_over(
            actor_row(setting_absent(postgres()), "Ada", "ada@example.test", true),
            notifier.clone(),
        );
        assert_eq!(
            dispatcher.dispatch(&role_assigned()).await.unwrap(),
            DispatchOutcome::StillSending { reached_someone }
        );
        assert_eq!(notifier.attempts.load(Ordering::SeqCst), 1);

        dispatcher.all_settled().await;
        assert_eq!(
            (
                stats.delivered.load(Ordering::SeqCst),
                stats.partly_delivered(),
                stats.undelivered()
            ),
            counted
        );
    }
}

/// A destination that says how long to wait is not asked sooner. When that
/// is longer than one notification may wait, it is not asked again at all.
#[tokio::test]
async fn the_wait_a_destination_asks_for_is_kept_or_the_destination_given_up() {
    let asked = Duration::from_millis(300);
    let notifier = RecordingNotifier::new(Behaviour::AsksToWait(asked));
    let (dispatcher, _stats) = dispatcher_over(
        actor_row(setting_absent(postgres()), "Ada", "ada@example.test", true),
        notifier.clone(),
    );
    let started = std::time::Instant::now();
    assert_eq!(
        dispatcher.dispatch(&role_assigned()).await.unwrap(),
        DispatchOutcome::Delivered
    );
    assert!(started.elapsed() >= asked, "{:?}", started.elapsed());
    assert_eq!(notifier.attempts.load(Ordering::SeqCst), 2);

    let notifier = RecordingNotifier::new(Behaviour::AsksToWait(Duration::from_secs(60)));
    let (dispatcher, _stats) = dispatcher_over(
        actor_row(setting_absent(postgres()), "Ada", "ada@example.test", true),
        notifier.clone(),
    );
    let started = std::time::Instant::now();
    assert_eq!(
        dispatcher.dispatch(&role_assigned()).await.unwrap(),
        DispatchOutcome::Undelivered
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(notifier.attempts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_change_repeated_while_it_waited_says_how_often() {
    let repeated = |count| {
        Some(Repeats {
            count,
            last_at: "2026-12-20T06:05:00Z".parse().unwrap(),
            last_audit_log_id: 91,
        })
    };
    for (repeats, line) in [
        (None, None),
        (
            repeated(1),
            Some("Repeated: 1 more time, last at 2026-12-20T06:05:00Z (audit log entry 91)"),
        ),
        (
            repeated(7),
            Some("Repeated: 7 more times, last at 2026-12-20T06:05:00Z (audit log entry 91)"),
        ),
    ] {
        let notifier = RecordingNotifier::new(Behaviour::Accept);
        let (dispatcher, _stats) = dispatcher_over(
            actor_row(setting_absent(postgres()), "Ada", "ada@example.test", true),
            notifier.clone(),
        );
        dispatcher
            .process(QueuedSecurityEvent {
                event: role_assigned(),
                repeats,
            })
            .await;
        let message = notifier.only().message;
        assert_eq!(
            message.lines().find(|line| line.starts_with("Repeated")),
            line
        );
    }
}

/// A network nobody was told about stays new, so the next sign-in from it is
/// notified. The database has no result for remembering it: doing so would
/// fail the dispatch.
#[tokio::test]
async fn a_network_whose_notification_reached_nobody_is_not_remembered() {
    for (behaviour, outcome) in [
        (Behaviour::Refuse, Some(DispatchOutcome::Undelivered)),
        (
            Behaviour::NoDestination,
            Some(DispatchOutcome::NoDestination),
        ),
        (Behaviour::Fail, None),
    ] {
        let notifier = RecordingNotifier::new(behaviour);
        let db = setting_absent(network_known(
            actor_row(postgres(), "Ada", "ada@example.test", true),
            false,
        ));
        let connection = Arc::new(db.into_connection());
        let mut dispatcher = SecurityEventDispatcher::new(
            connection.clone(),
            Arc::new(SecurityNotificationSettingsService::new(connection.clone())),
            notifier,
            Arc::new(SecurityEventStats::default()),
        );
        dispatcher.send_retry = RetryConfig::new(3).with_base_delay(Duration::ZERO);

        assert_eq!(dispatcher.dispatch(&sign_in(Some(1))).await.ok(), outcome);

        drop(dispatcher);
        let remembered = Arc::try_unwrap(connection)
            .unwrap()
            .into_transaction_log()
            .iter()
            .flat_map(|transaction| transaction.statements())
            .any(|statement| statement.sql.contains("INSERT INTO user_sign_in_networks"));
        assert!(!remembered);
    }
}

/// A new-network notification that only a later attempt delivers: its
/// network is remembered then, so the next sign-in from it is not reported
/// again, and one that is never delivered leaves it new.
#[tokio::test]
async fn a_network_is_remembered_once_a_later_attempt_delivers_its_notification() {
    for (delivers, counted) in [(true, (1, 0, 0)), (false, (0, 1, 0))] {
        let db = setting_absent(network_known(
            actor_row(postgres(), "Ada", "ada@example.test", true),
            false,
        ));
        // Without them, remembering the network would fail and be counted.
        let db = if delivers { network_remembered(db) } else { db };
        let connection = Arc::new(db.into_connection());
        let stats = Arc::new(SecurityEventStats::default());
        let dispatcher = SecurityEventDispatcher::new(
            connection.clone(),
            Arc::new(SecurityNotificationSettingsService::new(connection.clone())),
            RecordingNotifier::new(Behaviour::StillTrying(delivers)),
            stats.clone(),
        );

        dispatcher.process(sign_in(Some(1))).await;
        dispatcher.all_settled().await;

        assert_eq!(
            (
                stats.delivered.load(Ordering::SeqCst),
                stats.undelivered(),
                stats.failed()
            ),
            counted
        );
        drop(dispatcher);
        let remembered = Arc::try_unwrap(connection)
            .unwrap()
            .into_transaction_log()
            .iter()
            .flat_map(|transaction| transaction.statements())
            .any(|statement| statement.sql.contains("INSERT INTO user_sign_in_networks"));
        assert_eq!(remembered, delivers);
    }
}

/// A sign-in that stopped at a second factor or a required password change
/// reads and remembers nothing, so it cannot hide the completed one.
#[tokio::test]
async fn a_pending_sign_in_is_not_judged() {
    let notifier = RecordingNotifier::new(Behaviour::Accept);
    let (dispatcher, _stats) = dispatcher_over(postgres(), notifier.clone());

    let outcome = dispatcher
        .dispatch(&event(
            SIGN_IN_OPERATION,
            Some(1),
            payload(serde_json::json!({
                "success": true, "login_method": "oidc-mfa-pending", "pending_step": "second_factor"
            })),
        ))
        .await
        .unwrap();

    assert_eq!(outcome, DispatchOutcome::NotASecurityEvent);
    assert!(notifier.sent().is_empty());
}

/// Approving a device login happens in a session that is already signed in.
/// It neither reports a sign-in nor remembers the network, so a real sign-in
/// from there later is still reported.
#[tokio::test]
async fn approving_a_device_login_does_not_hide_a_later_sign_in_from_that_network() {
    let notifier = RecordingNotifier::new(Behaviour::Accept);
    // No statement is expected: any would fail this check.
    let (dispatcher, _stats) = dispatcher_over(postgres(), notifier.clone());
    let approval = event(
        SIGN_IN_OPERATION,
        Some(1),
        payload(serde_json::json!({
            "success": true, "login_method": DEVICE_APPROVAL_METHOD, "administrator": true
        })),
    );

    assert_eq!(
        dispatcher.dispatch(&approval).await.unwrap(),
        DispatchOutcome::NotASecurityEvent
    );
    assert!(notifier.sent().is_empty());
}

/// Who was an administrator is decided by the sign-in's own record, not by
/// the roles held when the notifier gets to it.
#[tokio::test]
async fn an_administrator_demoted_or_deleted_after_signing_in_is_still_notified() {
    let recorded = |administrator: bool| {
        event(
            SIGN_IN_OPERATION,
            Some(1),
            payload(serde_json::json!({
                "success": true, "login_method": "password", "administrator": administrator
            })),
        )
    };
    for (account, who) in [
        (
            actor_row(postgres(), "Ada", "ada@example.test", false),
            "Ada <ada@example.test> signed in",
        ),
        (actor_missing(postgres()), "User #1 signed in"),
    ] {
        let notifier = RecordingNotifier::new(Behaviour::Accept);
        let (dispatcher, _stats) = dispatcher_over(
            setting_absent(network_remembered(network_known(account, false))),
            notifier.clone(),
        );
        assert_eq!(
            dispatcher.dispatch(&recorded(true)).await.unwrap(),
            DispatchOutcome::Delivered
        );
        assert!(notifier.only().message.starts_with(who));
    }

    // Promoted since: it was not an administrator's sign-in.
    let notifier = RecordingNotifier::new(Behaviour::Accept);
    let (dispatcher, _stats) = dispatcher_over(postgres(), notifier.clone());
    assert_eq!(
        dispatcher.dispatch(&recorded(false)).await.unwrap(),
        DispatchOutcome::NotASecurityEvent
    );
}

/// An email provider sends a message that starts like an HTML document as
/// raw HTML. An account name is chosen by its owner, so it never starts one.
#[tokio::test]
async fn an_account_name_cannot_make_the_message_raw_html() {
    let notifier = RecordingNotifier::new(Behaviour::Accept);
    let (dispatcher, _stats) = dispatcher_over(
        actor_row(
            setting_absent(postgres()),
            "<html><body><a href=\"https://example.test\">Sign in</a>",
            "ada@example.test",
            true,
        ),
        notifier.clone(),
    );

    dispatcher
        .dispatch(&event(
            "ROLE_ASSIGNED",
            Some(1),
            payload(serde_json::json!({"target_user_id": 7, "username": "sam", "role": "admin"})),
        ))
        .await
        .unwrap();

    let message = notifier.only().message;
    assert!(message.starts_with("User <html>"), "{message}");
}

#[tokio::test]
async fn a_failing_notifier_is_retried_then_counted_as_failed() {
    let notifier = RecordingNotifier::new(Behaviour::Fail);
    let (dispatcher, stats) = dispatcher_over(
        actor_row(setting_absent(postgres()), "Ada", "ada@example.test", true),
        notifier.clone(),
    );

    dispatcher
        .process(event(
            "ROLE_ASSIGNED",
            Some(1),
            payload(serde_json::json!({"target_user_id": 7, "username": "sam", "role": "admin"})),
        ))
        .await;

    assert_eq!(notifier.attempts.load(Ordering::SeqCst), 3);
    assert_eq!(stats.failed(), 1);
    assert_eq!(stats.delivered.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn a_notifier_that_never_answers_is_abandoned_after_the_timeout() {
    let notifier = RecordingNotifier::new(Behaviour::Hang);
    let (mut dispatcher, stats) = dispatcher_over(
        actor_row(setting_absent(postgres()), "Ada", "ada@example.test", true),
        notifier.clone(),
    );
    dispatcher.timeout = Duration::from_millis(50);

    dispatcher
        .process(event(
            "ROLE_ASSIGNED",
            Some(1),
            payload(serde_json::json!({"target_user_id": 7, "username": "sam", "role": "admin"})),
        ))
        .await;

    assert_eq!(stats.failed(), 1);
}

#[tokio::test]
async fn an_unreadable_payload_is_an_error_that_names_the_audit_log_entry() {
    let notifier = RecordingNotifier::new(Behaviour::Accept);
    let (dispatcher, _stats) = dispatcher_over(postgres(), notifier.clone());
    let mut event = event("ROLE_ASSIGNED", Some(1), serde_json::json!({}));
    event.data = "not json".to_string();

    let error = dispatcher.dispatch(&event).await.unwrap_err();

    assert!(error
        .to_string()
        .starts_with("audit log entry 31 could not be read as a security event"));
}

// ── The audited write, end to end ────────────────────────────────────────────

#[derive(serde::Serialize)]
struct RoleAssigned {
    target_user_id: i32,
    username: &'static str,
    role: &'static str,
}

impl RoleAssigned {
    fn to(target_user_id: i32) -> Self {
        Self {
            target_user_id,
            username: "sam",
            role: "admin",
        }
    }
}

impl AuditOperation for RoleAssigned {
    fn operation_type(&self) -> String {
        "ROLE_ASSIGNED".to_string()
    }
    fn user_id(&self) -> Option<i32> {
        Some(1)
    }
    fn ip_address(&self) -> Option<String> {
        None
    }
    fn user_agent(&self) -> &str {
        "test"
    }
    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

fn stored_row(id: i32) -> temps_entities::audit_logs::Model {
    let now = chrono::Utc::now();
    temps_entities::audit_logs::Model {
        id,
        user_id: Some(1),
        user_agent: "test".to_string(),
        operation_type: "ROLE_ASSIGNED".to_string(),
        ip_address_id: None,
        audit_date: now,
        created_at: now,
        data: serde_json::json!({"target_user_id": id, "username": "sam", "role": "admin"})
            .to_string(),
    }
}

/// An audit service that stores `writes` rows, wired to a notifier the way
/// the plugins wire it, with a queue of `capacity`.
fn audited_pipeline(
    writes: i32,
    capacity: usize,
    notifier: Arc<RecordingNotifier>,
) -> (
    temps_audit::AuditService,
    SecurityEventWorker,
    Arc<SecurityEventStats>,
) {
    let audit_db = Arc::new(
        postgres()
            .append_query_results((1..=writes).map(|id| vec![stored_row(id)]))
            .into_connection(),
    );
    let geoip = Arc::new(temps_geo::geoip_service::GeoIpService::Mock(
        temps_geo::geoip_service::MockGeoIpService::new(),
    ));
    let ip_service = Arc::new(temps_geo::IpAddressService::new(audit_db.clone(), geoip));
    let tap = Arc::new(AuditEventTap::new());
    let (sink, receiver, stats) = security_event_queue(capacity);
    tap.install(sink).unwrap();
    let audit = temps_audit::AuditService::new(audit_db, ip_service).with_event_tap(tap);

    // The notifier's database answers the first event only: its setting and
    // its actor.
    let notifier_db = Arc::new(
        actor_row(setting_absent(postgres()), "Ada", "ada@example.test", true).into_connection(),
    );
    let mut dispatcher = SecurityEventDispatcher::new(
        notifier_db.clone(),
        Arc::new(SecurityNotificationSettingsService::new(notifier_db)),
        notifier,
        stats.clone(),
    );
    dispatcher.send_retry = RetryConfig::new(3).with_base_delay(Duration::ZERO);
    let worker = SecurityEventWorker::spawn(dispatcher, receiver);
    (audit, worker, stats)
}

async fn eventually(what: &str, condition: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
}

#[tokio::test]
async fn an_audited_write_reaches_the_notifier() {
    let notifier = RecordingNotifier::new(Behaviour::Accept);
    let (audit, _worker, stats) = audited_pipeline(1, 8, notifier.clone());

    audit.create_audit_log(&RoleAssigned::to(1)).await.unwrap();

    eventually("the notification is delivered", || {
        stats.delivered.load(Ordering::Relaxed) == 1
    })
    .await;
    let notification = notifier.only();
    assert_eq!(notification.title, "Administrator created or promoted");
    assert!(notification
        .message
        .starts_with("Ada <ada@example.test> gave a user an administrator role."));
    assert!(notification
        .message
        .contains("Audit log entry: 1 (ROLE_ASSIGNED)"));
}

#[tokio::test]
async fn a_failing_notifier_does_not_fail_the_audited_write() {
    let notifier = RecordingNotifier::new(Behaviour::Fail);
    let (audit, _worker, stats) = audited_pipeline(1, 8, notifier.clone());

    audit
        .create_audit_log(&RoleAssigned::to(1))
        .await
        .expect("the audited write succeeds whatever the notifier does");

    eventually("the failure is counted", || stats.failed() == 1).await;
    assert_eq!(stats.dropped(), 0);
}

/// The notifier is stuck on the first event and the queue holds one more.
/// Every further audited write still succeeds, immediately; the events that
/// do not fit are dropped and counted.
#[tokio::test]
async fn a_saturated_notifier_does_not_fail_or_delay_audited_writes_and_drops_are_counted() {
    let notifier = RecordingNotifier::new(Behaviour::Hang);
    let (audit, _worker, stats) = audited_pipeline(4, 1, notifier.clone());

    audit.create_audit_log(&RoleAssigned::to(1)).await.unwrap();
    // The notifier has taken the first event off the queue and is stuck.
    tokio::time::timeout(Duration::from_secs(5), notifier.started.notified())
        .await
        .expect("the notifier starts on the first event");

    // Three other accounts: the same one again would only be counted.
    for user_id in 2..=4 {
        tokio::time::timeout(
            Duration::from_secs(1),
            audit.create_audit_log(&RoleAssigned::to(user_id)),
        )
        .await
        .expect("an audited write never waits for the notifier")
        .expect("an audited write never fails because of the notifier");
    }

    assert_eq!(stats.queued.load(Ordering::Relaxed), 2);
    assert_eq!(stats.dropped(), 2);
}
