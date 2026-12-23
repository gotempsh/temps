// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::{collections::HashMap, sync::Arc, sync::Mutex};

use chrono::{Duration, Utc};
use sea_orm::{ConnectionTrait, DatabaseConnection};
use temps_alarms::alarm_service::{AlarmError, AlarmSeverity, AlarmType, FireAlarmRequest};
use temps_service_access_runtime::{AuditEvent, AuditOutcome, AuditShipper};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::{
    alerts::{AlarmSink, AlertAction, AlertWindow, VaultAlarm, MAX_ALERT_KEYS},
    event::AccessEvent,
    resolve::{GrantCache, GrantResolution},
    store::StoredEvent,
    writer::{
        apply_alarm, name_sandbox, run_alarms, with_deadline, AccessLogShipper, AlarmFeedback,
        AlarmFeedbackBox, DropCounter, OpenAlarmsRead, TimedOut, Writer, ALARM_QUEUE,
        OPEN_ALARMS_FIRST_RETRY, OPEN_ALARMS_MAX_RETRY,
    },
    *,
};

const RULE: &str = "6b1f2a4c-0d3e-4f5a-9b8c-7d6e5f4a3b2c";

fn grant_of_rule() -> String {
    format!("grant_{}", Uuid::parse_str(RULE).unwrap().simple())
}

/// An event shaped like the data plane's `proxy_event`: session details,
/// the binding's labels, and the request.
fn proxy_event(action: &str, outcome: AuditOutcome) -> AuditEvent {
    AuditEvent::new("node:00000000-0000-4000-8000-000000000001", action, outcome)
        .detail("scope", "temps:project:7")
        .detail("session_id", "8f0e1d2c-3b4a-4596-8778-695a4b3c2d1e")
        .detail("label.sandbox_id", "42")
        .detail("label.runtime_id", "1c2b3a49-5867-4f3e-8d2c-1b0a9f8e7d6c")
        .detail("host", "api.example.com:443")
        .detail("method", "POST")
        .detail("path", "/v1/messages")
}

fn brokered(action: &str) -> AuditEvent {
    proxy_event(action, AuditOutcome::Success)
        .target(format!("rule:{RULE}"))
        .detail("credential_id", "3a2b1c0d-9e8f-4a6b-8c5d-4e3f2a1b0c9d")
        .detail("request_id", "req-1")
}

#[test]
fn conversion_keeps_only_named_fields_and_allowlisted_details() {
    let secret = "sk-live-do-not-store";
    let event = brokered("proxy.response")
        .detail("status", "401")
        .detail("duration_ms", "37")
        // What a future data plane, or a mistake, might add: none of it is
        // copied.
        .detail("authorization", format!("Bearer {secret}"))
        .detail("header.x-api-key", secret)
        .detail("body", format!("{{\"key\":\"{secret}\"}}"))
        .detail("substituted", "ANTHROPIC_API_KEY")
        .detail("mcp_tool", "delete_everything")
        .detail("query", format!("token={secret}"));
    let converted = AccessEvent::from_audit(&event);
    let stored = format!("{converted:?}");
    assert!(!stored.contains(secret), "{stored}");
    assert!(!stored.contains("ANTHROPIC_API_KEY"));
    assert!(!stored.contains("delete_everything"));
    assert_eq!(
        converted
            .detail
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["credential_id", "request_id"]
    );
    assert!(converted
        .detail
        .keys()
        .all(|key| DETAIL_ALLOWLIST.contains(&key.as_str())));
    assert_eq!(converted.event_id, event.id.to_string());
    assert_eq!(converted.at, event.at);
    assert_eq!(converted.grant_id, Some(grant_of_rule()));
    assert_eq!(converted.sandbox_id, Some(42));
    assert_eq!(converted.project_id, Some(7));
    assert_eq!(converted.method.as_deref(), Some("POST"));
    assert_eq!(converted.host.as_deref(), Some("api.example.com:443"));
    // Masked by default: only a rule marked `log_path` keeps segments.
    assert_eq!(converted.path.as_deref(), Some("/*/*"));
    assert_eq!(converted.status, Some(401));
    assert_eq!(converted.duration_ms, Some(37));
    assert!(converted.is_credential_rejection());
}

#[test]
fn a_query_string_never_survives_even_if_the_data_plane_sent_one() {
    let event = proxy_event("proxy.deny", AuditOutcome::Denied)
        .detail("path", "/v1/models?api_key=sk-live-123#frag");
    let converted = AccessEvent::from_audit(&event);
    assert_eq!(converted.path.as_deref(), Some("/*/*"));
    assert!(!format!("{converted:?}").contains("sk-live-123"));
}

#[test]
fn identity_comes_from_trusted_labels_and_scope_and_ignores_garbage() {
    // A projectless sandbox's scope names the sandbox.
    let event = AuditEvent::new("node:x", "proxy.deny", AuditOutcome::Denied)
        .detail("scope", "temps:sandbox:9")
        .target("rule:not-a-uuid");
    let converted = AccessEvent::from_audit(&event);
    assert_eq!(
        (
            converted.sandbox_id,
            converted.project_id,
            converted.grant_id
        ),
        (Some(9), None, None)
    );
    for bad in ["0", "-3", "abc", ""] {
        let event = AuditEvent::new("node:x", "proxy.deny", AuditOutcome::Denied)
            .detail("label.sandbox_id", bad)
            .detail("scope", format!("temps:project:{bad}"));
        let converted = AccessEvent::from_audit(&event);
        assert_eq!((converted.sandbox_id, converted.project_id), (None, None));
    }
    assert_eq!(
        event::grant_id_of_target(&format!("rule:{}", Uuid::nil())),
        None
    );
}

fn resolution() -> GrantResolution {
    GrantResolution {
        grant_id: grant_of_rule(),
        consumer_id: Some("consumer_sandbox_42".into()),
        sandbox_id: Some(42),
        project_id: Some(7),
        service_id: "svc_model".into(),
        service_name: Some("Model API".into()),
        session_id: Some("session_1".into()),
        vault_id: Some("vault_1".into()),
        sandbox_link: false,
        logged_path_prefixes: None,
    }
}

#[test]
fn a_grant_resolves_who_and_what_and_unmatched_events_keep_their_labels() {
    let grants = HashMap::from([(grant_of_rule(), resolution())]);
    let stored = StoredEvent::resolve(AccessEvent::from_audit(&brokered("proxy.inject")), &grants);
    assert_eq!(stored.consumer_id.as_deref(), Some("consumer_sandbox_42"));
    assert_eq!(stored.session_id.as_deref(), Some("session_1"));
    assert_eq!(stored.vault_id.as_deref(), Some("vault_1"));
    assert_eq!(stored.service_id.as_deref(), Some("svc_model"));

    // A refusal that matched no rule has no grant: the binding's label still
    // names the sandbox.
    let refused = StoredEvent::resolve(
        AccessEvent::from_audit(&proxy_event("proxy.deny", AuditOutcome::Denied)),
        &grants,
    );
    assert_eq!(refused.consumer_id.as_deref(), Some("consumer_sandbox_42"));
    assert_eq!(refused.project_id, Some(7));
    assert_eq!((refused.vault_id, refused.service_id), (None, None));
}

#[test]
fn an_agent_keys_events_name_its_consumer_without_a_sandbox() {
    // A grant held by an agent's key resolves to the key's consumer.
    let mut agent = resolution();
    agent.consumer_id = Some("consumer_api_key_5".into());
    agent.sandbox_id = None;
    let grants = HashMap::from([(grant_of_rule(), agent)]);
    let event = AuditEvent::new("node:x", "proxy.inject", AuditOutcome::Success)
        .target(format!("rule:{RULE}"))
        .detail("label.api_key_id", "5")
        .detail("scope", "temps:project:7");
    let stored = StoredEvent::resolve(AccessEvent::from_audit(&event), &grants);
    assert_eq!(stored.consumer_id.as_deref(), Some("consumer_api_key_5"));
    assert_eq!(stored.sandbox_id, None);

    // A refusal that matched no rule takes the key from the binding's label,
    // or from a projectless binding's scope.
    for event in [
        AuditEvent::new("node:x", "proxy.deny", AuditOutcome::Denied)
            .detail("label.api_key_id", "5")
            .detail("scope", "temps:project:7"),
        AuditEvent::new("node:x", "proxy.deny", AuditOutcome::Denied)
            .detail("scope", "temps:api_key:5"),
    ] {
        let converted = AccessEvent::from_audit(&event);
        assert_eq!(
            (converted.api_key_id, converted.sandbox_id),
            (Some(5), None)
        );
        let refused = StoredEvent::resolve(converted, &HashMap::new());
        assert_eq!(refused.consumer_id.as_deref(), Some("consumer_api_key_5"));
    }
    for bad in ["0", "-1", "x"] {
        let event = AuditEvent::new("node:x", "proxy.deny", AuditOutcome::Denied)
            .detail("label.api_key_id", bad);
        assert_eq!(AccessEvent::from_audit(&event).api_key_id, None);
    }
}

#[test]
fn session_labels_are_taken_only_from_an_agent_binding_of_their_own_consumer() {
    let agent = |consumer: &str| {
        AuditEvent::new("node:x", "proxy.deny", AuditOutcome::Denied)
            .detail("label.api_key_id", "5")
            .detail("label.consumer_id", consumer)
            .detail("label.session_id", "session_1")
            .detail("label.vault_id", "vault_1")
            .detail("label.project_id", "7")
    };
    let trusted = AccessEvent::from_audit(&agent("consumer_api_key_5"));
    assert_eq!(
        (
            trusted.session_id.as_deref(),
            trusted.vault_id.as_deref(),
            trusted.project_id
        ),
        (Some("session_1"), Some("vault_1"), Some(7))
    );
    // Another key's consumer, or labels on a sandbox binding: ignored.
    let mismatched = AccessEvent::from_audit(&agent("consumer_api_key_6"));
    assert_eq!(
        (
            mismatched.session_id,
            mismatched.vault_id,
            mismatched.project_id
        ),
        (None, None, None)
    );
    let sandbox = AccessEvent::from_audit(
        &proxy_event("proxy.deny", AuditOutcome::Denied)
            .detail("label.consumer_id", "consumer_sandbox_42")
            .detail("label.vault_id", "vault_1"),
    );
    assert_eq!(sandbox.vault_id, None);
    // And only in the shape Temps writes them.
    let garbage = AccessEvent::from_audit(
        &agent("consumer_api_key_5")
            .detail("label.session_id", "not-a-session")
            .detail("label.vault_id", "x".repeat(200)),
    );
    assert_eq!((garbage.session_id, garbage.vault_id), (None, None));
}

/// A refusal that matched no rule still counts toward its consumer's
/// denied-requests alarm, and is stored with the vault it came through.
#[test]
fn an_agent_refusal_that_matched_no_rule_counts_for_its_consumer() {
    let start = Utc::now();
    let mut window = AlertWindow::new(start);
    let refused = StoredEvent::resolve(
        AccessEvent::from_audit(
            &AuditEvent::new("node:x", "proxy.deny", AuditOutcome::Denied)
                .detail("label.api_key_id", "5")
                .detail("label.consumer_id", "consumer_api_key_5")
                .detail("label.session_id", "session_1")
                .detail("label.vault_id", "vault_1"),
        ),
        &HashMap::new(),
    );
    assert_eq!(refused.consumer_id.as_deref(), Some("consumer_api_key_5"));
    assert_eq!(refused.vault_id.as_deref(), Some("vault_1"));
    assert_eq!(refused.session_id.as_deref(), Some("session_1"));
    let mut fired = Vec::new();
    for _ in 0..DENIED_THRESHOLD {
        fired.extend(window.observe(&refused, start));
    }
    assert_eq!(
        fires(&fired),
        [(VaultAlarm::AccessDenied, DENIED_THRESHOLD)]
    );
    let AlertAction::Fire(fire) = &fired[0] else {
        panic!("expected a fire")
    };
    assert_eq!(
        fire.request().metadata.unwrap()["consumer_id"],
        "consumer_api_key_5"
    );
}

fn stored(event: AuditEvent) -> StoredEvent {
    StoredEvent::resolve(
        AccessEvent::from_audit(&event),
        &HashMap::from([(grant_of_rule(), resolution())]),
    )
}

fn fires(actions: &[AlertAction]) -> Vec<(VaultAlarm, u32)> {
    actions
        .iter()
        .filter_map(|action| match action {
            AlertAction::Fire(fire) => Some((fire.alarm, fire.count)),
            AlertAction::Resolve { .. } | AlertAction::Recheck(_) => None,
        })
        .collect()
}

#[test]
fn denied_requests_fire_once_at_the_threshold_and_resolve_after_a_quiet_window() {
    let start = Utc::now();
    let mut window = AlertWindow::new(start);
    let refused = stored(proxy_event("proxy.deny", AuditOutcome::Denied));
    let mut fired = Vec::new();
    for _ in 0..DENIED_THRESHOLD - 1 {
        fired.extend(window.observe(&refused, start));
    }
    assert!(fired.is_empty(), "nothing below the threshold");
    let at_threshold = window.observe(&refused, start);
    assert_eq!(
        fires(&at_threshold),
        [(VaultAlarm::AccessDenied, DENIED_THRESHOLD)]
    );
    let AlertAction::Fire(fire) = &at_threshold[0] else {
        panic!("expected a fire")
    };
    let request = fire.request();
    assert_eq!(request.alarm_type, AlarmType::VaultAccessDenied);
    assert_eq!(request.project_id, Some(7));
    assert!(request.message.contains("consumer_sandbox_42"));
    assert!(request.message.contains("20 requests"));
    let metadata = request.metadata.unwrap();
    assert_eq!(metadata["consumer_id"], "consumer_sandbox_42");
    assert_eq!(metadata["count"], 20);
    // A consumer's refusals span vaults (or none): the alarm names no vault,
    // so its link is the sandbox's log, not one vault's.
    assert!(metadata.get("vault_id").is_none(), "{metadata:?}");
    // Past the threshold in the same window: no second alarm.
    for _ in 0..50 {
        assert!(window.observe(&refused, start).is_empty());
    }
    // The window it fired in was over the threshold: still firing.
    let next = start + Duration::seconds(ALERT_WINDOW_SECS);
    assert!(window.rotate(next).is_empty());
    assert_eq!(window.firing(), 1);
    // A whole window below the threshold resolves it.
    for _ in 0..5 {
        window.observe(&refused, next);
    }
    let resolved = window.rotate(next + Duration::seconds(ALERT_WINDOW_SECS));
    assert_eq!(
        resolved,
        [AlertAction::Resolve {
            alarm: VaultAlarm::AccessDenied,
            project_id: Some(7)
        }]
    );
    assert_eq!(window.firing(), 0);
}

#[test]
fn a_window_still_over_the_threshold_keeps_the_open_alarm_without_raising_another() {
    let start = Utc::now();
    let mut window = AlertWindow::new(start);
    let refused = stored(proxy_event("proxy.deny", AuditOutcome::Denied));
    for _ in 0..DENIED_THRESHOLD {
        window.observe(&refused, start);
    }
    // The problem lasts for an hour: still one alarm, never resolved, no
    // new alarm (and notification) each window.
    let mut actions = Vec::new();
    let mut second = start;
    for n in 1..=12 {
        second = start + Duration::seconds(n * ALERT_WINDOW_SECS);
        for _ in 0..DENIED_THRESHOLD * 2 {
            actions.extend(window.observe(&refused, second));
        }
    }
    assert_eq!(actions.len(), 12);
    assert!(actions
        .iter()
        .all(|action| matches!(action, AlertAction::Recheck(_))));
    assert_eq!(window.firing(), 1);
    // Nothing at all for two windows: resolved on the next tick.
    let resolved = window.rotate(second + Duration::seconds(3 * ALERT_WINDOW_SECS));
    assert_eq!(resolved.len(), 1);
}

#[test]
fn a_fire_that_never_reached_the_alarm_service_is_raised_again_next_window() {
    let start = Utc::now();
    let mut window = AlertWindow::new(start);
    let refused = stored(proxy_event("proxy.deny", AuditOutcome::Denied));
    let mut first = Vec::new();
    for _ in 0..DENIED_THRESHOLD {
        first.extend(window.observe(&refused, start));
    }
    let AlertAction::Fire(fire) = &first[0] else {
        panic!("expected a fire")
    };
    window.forget(fire.key(), fire.attempt);
    let next = start + Duration::seconds(ALERT_WINDOW_SECS);
    let mut again = Vec::new();
    for _ in 0..DENIED_THRESHOLD {
        again.extend(window.observe(&refused, next));
    }
    assert_eq!(
        fires(&again),
        [(VaultAlarm::AccessDenied, DENIED_THRESHOLD)]
    );
}

#[test]
fn only_401_and_403_responses_count_as_rejected_credentials_per_service() {
    let start = Utc::now();
    let mut window = AlertWindow::new(start);
    for status in ["200", "404", "429", "500"] {
        for _ in 0..REJECTED_THRESHOLD {
            assert!(window
                .observe(
                    &stored(brokered("proxy.response").detail("status", status)),
                    start
                )
                .is_empty());
        }
    }
    // An inject is not a response, whatever it carries.
    for _ in 0..REJECTED_THRESHOLD {
        assert!(window
            .observe(
                &stored(brokered("proxy.inject").detail("status", "401")),
                start
            )
            .is_empty());
    }
    let mut actions = Vec::new();
    for status in ["401", "403"]
        .iter()
        .cycle()
        .take(REJECTED_THRESHOLD as usize)
    {
        actions.extend(window.observe(
            &stored(brokered("proxy.response").detail("status", *status)),
            start,
        ));
    }
    assert_eq!(
        fires(&actions),
        [(VaultAlarm::CredentialRejected, REJECTED_THRESHOLD)]
    );
    let AlertAction::Fire(fire) = &actions[0] else {
        panic!("expected a fire")
    };
    let request = fire.request();
    assert_eq!(request.alarm_type, AlarmType::VaultCredentialRejected);
    assert_eq!(request.severity, AlarmSeverity::Critical);
    assert_eq!(request.project_id, Some(7));
    assert!(request.message.contains("Model API"));
    let metadata = request.metadata.unwrap();
    assert_eq!(metadata["access_service_id"], "svc_model");
    assert_eq!(metadata["vault_id"], "vault_1");
}

#[test]
fn the_counters_are_capped() {
    let start = Utc::now();
    let mut window = AlertWindow::new(start);
    for sandbox in 1..=(MAX_ALERT_KEYS as i32 + 10) {
        let event = AuditEvent::new("node:x", "proxy.deny", AuditOutcome::Denied)
            .detail("scope", "temps:project:7")
            .detail("label.sandbox_id", sandbox.to_string());
        window.observe(&stored(event), start);
    }
    // A key past the cap is never counted, so it can never fire.
    let late = AuditEvent::new("node:x", "proxy.deny", AuditOutcome::Denied)
        .detail("scope", "temps:project:7")
        .detail("label.sandbox_id", (MAX_ALERT_KEYS as i32 + 5).to_string());
    let late = stored(late);
    for _ in 0..DENIED_THRESHOLD * 2 {
        assert!(window.observe(&late, start).is_empty());
    }
}

#[derive(Default)]
struct RecordingAlarms {
    fired: Mutex<Vec<FireAlarmRequest>>,
    resolved: Mutex<Vec<(Option<i32>, AlarmType)>>,
    /// Open alarms the sink reports for `open_projects`.
    open: Vec<(AlarmType, Option<i32>)>,
}

#[async_trait::async_trait]
impl AlarmSink for RecordingAlarms {
    async fn fire(&self, request: FireAlarmRequest) -> Result<Option<i32>, AlarmError> {
        self.fired.lock().unwrap().push(request);
        Ok(Some(1))
    }
    async fn resolve(
        &self,
        project_id: Option<i32>,
        alarm_type: AlarmType,
        _fired_before: chrono::DateTime<Utc>,
    ) -> Result<Vec<i32>, AlarmError> {
        self.resolved.lock().unwrap().push((project_id, alarm_type));
        Ok(vec![1])
    }
    async fn open_projects(
        &self,
        alarm_type: AlarmType,
        _limit: u64,
    ) -> Result<Vec<Option<i32>>, AlarmError> {
        Ok(self
            .open
            .iter()
            .filter(|(kind, _)| *kind == alarm_type)
            .map(|(_, project)| *project)
            .collect())
    }
    async fn close(&self, _: i32, _: Option<i32>) -> Result<(), AlarmError> {
        Ok(())
    }
}

#[tokio::test]
async fn manual_resolution_during_a_continuing_breach_allows_a_new_alarm() {
    let start = Utc::now();
    let mut window = AlertWindow::new(start);
    let mut alarms = RecordingAlarms::default();
    let mut denied = stored(proxy_event("proxy.deny", AuditOutcome::Denied));
    let mut rejected = stored(brokered("proxy.response").detail("status", "401"));
    rejected.project_id = None;
    for n in 0..3 {
        let now = start + Duration::seconds(n * ALERT_WINDOW_SECS);
        if n == 1 {
            alarms.open = vec![
                (AlarmType::VaultAccessDenied, Some(7)),
                (AlarmType::VaultCredentialRejected, None),
            ];
        } else if n == 2 {
            // Both alarms were resolved by hand. A different sandbox and
            // service now reach the thresholds in the same scopes.
            alarms.open.clear();
            denied.consumer_id = Some("consumer_sandbox_99".into());
            rejected.service_id = Some("svc_other".into());
        }
        for (event, threshold) in [(&denied, DENIED_THRESHOLD), (&rejected, REJECTED_THRESHOLD)] {
            for _ in 0..threshold {
                for action in window.observe(event, now) {
                    assert_eq!(apply_alarm(&alarms, action, now).await, None);
                }
            }
        }
        assert_eq!(
            alarms.fired.lock().unwrap().len(),
            if n == 2 { 4 } else { 2 }
        );
    }
    let fired = alarms.fired.lock().unwrap();
    assert_eq!(
        fired[2].metadata.as_ref().unwrap()["consumer_id"],
        "consumer_sandbox_99"
    );
    assert_eq!(
        fired[3].metadata.as_ref().unwrap()["access_service_id"],
        "svc_other"
    );
    assert!(alarms.resolved.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_late_extra_rejection_does_not_suppress_the_next_windows_recheck() {
    let start = Utc::now();
    let mut window = AlertWindow::new(start);
    let rejected = stored(brokered("proxy.response").detail("status", "401"));
    for _ in 0..REJECTED_THRESHOLD {
        window.count(&rejected);
    }
    let next = start + Duration::seconds(ALERT_WINDOW_SECS);
    assert!(window.rotate(next).is_empty());
    assert!(window.observe_previous_window([&rejected]).is_empty());
    let checks: Vec<_> = (0..REJECTED_THRESHOLD)
        .flat_map(|_| window.count(&rejected))
        .collect();
    assert!(matches!(checks.as_slice(), [AlertAction::Recheck(_)]));
    // A failed read must preserve tracking and retry on the next breach.
    for action in checks {
        assert_eq!(apply_alarm(&FailingAlarms, action, next).await, None);
    }
    assert!(window
        .rotate(next + Duration::seconds(ALERT_WINDOW_SECS))
        .is_empty());
    let actions: Vec<_> = (0..REJECTED_THRESHOLD)
        .flat_map(|_| window.count(&rejected))
        .collect();
    assert!(matches!(actions.as_slice(), [AlertAction::Recheck(_)]));
}

#[tokio::test]
async fn alert_actions_fire_and_resolve_by_project_and_type() {
    let alarms = RecordingAlarms::default();
    let mut window = AlertWindow::new(Utc::now());
    let refused = stored(proxy_event("proxy.deny", AuditOutcome::Denied));
    let mut actions = Vec::new();
    for _ in 0..DENIED_THRESHOLD {
        actions.extend(window.observe(&refused, Utc::now()));
    }
    actions.push(AlertAction::Resolve {
        alarm: VaultAlarm::CredentialRejected,
        project_id: Some(7),
    });
    for action in actions {
        assert_eq!(apply_alarm(&alarms, action, Utc::now()).await, None);
    }
    let fired = alarms.fired.lock().unwrap();
    assert_eq!(fired.len(), 1);
    assert_eq!(fired[0].alarm_type, AlarmType::VaultAccessDenied);
    assert_eq!(fired[0].project_id, Some(7));
    assert_eq!(
        *alarms.resolved.lock().unwrap(),
        [(Some(7), AlarmType::VaultCredentialRejected)]
    );
}

struct FailingAlarms;

fn unavailable() -> AlarmError {
    AlarmError::Database {
        operation: "storing an alarm".into(),
        reason: "unavailable".into(),
    }
}

#[async_trait::async_trait]
impl AlarmSink for FailingAlarms {
    async fn fire(&self, _: FireAlarmRequest) -> Result<Option<i32>, AlarmError> {
        Err(unavailable())
    }
    async fn resolve(
        &self,
        _: Option<i32>,
        _: AlarmType,
        _: chrono::DateTime<Utc>,
    ) -> Result<Vec<i32>, AlarmError> {
        Err(unavailable())
    }
    async fn open_projects(&self, _: AlarmType, _: u64) -> Result<Vec<Option<i32>>, AlarmError> {
        Err(unavailable())
    }
    async fn close(&self, _: i32, _: Option<i32>) -> Result<(), AlarmError> {
        Ok(())
    }
}

fn mock_db() -> Arc<DatabaseConnection> {
    Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection())
}

#[tokio::test]
async fn a_fire_that_fails_is_handed_back_and_the_writer_forgets_it() {
    let mut window = AlertWindow::new(Utc::now());
    let refused = stored(proxy_event("proxy.deny", AuditOutcome::Denied));
    let mut actions = Vec::new();
    for _ in 0..DENIED_THRESHOLD {
        actions.extend(window.observe(&refused, Utc::now()));
    }
    let key = (VaultAlarm::AccessDenied, Some(7));
    let failed = apply_alarm(&FailingAlarms, actions.remove(0), Utc::now()).await;
    assert_eq!(failed, Some(AlarmFeedback::FireFailed(key, 1)));

    let (mut writer, _, _alarms, feedback) = writer_with_queue(mock_db(), 1);
    writer.window = window;
    assert_eq!(writer.window.firing(), 1);
    feedback.report(failed.unwrap());
    writer.apply_feedback();
    assert_eq!(writer.window.firing(), 0);
}

#[tokio::test]
async fn a_resolve_that_fails_stays_open_and_the_next_quiet_window_tries_again() {
    let start = Utc::now();
    let key = (VaultAlarm::CredentialRejected, Some(7));
    let resolve = AlertAction::Resolve {
        alarm: key.0,
        project_id: key.1,
    };
    let failed = apply_alarm(&FailingAlarms, resolve.clone(), Utc::now()).await;
    assert_eq!(failed, Some(AlarmFeedback::ResolveFailed(key)));

    let (mut writer, _, _alarms, feedback) = writer_with_queue(mock_db(), 4);
    writer.window = AlertWindow::new(start);
    feedback.report(failed.unwrap());
    writer.apply_feedback();
    assert_eq!(writer.window.firing(), 1, "still open, so tracked");
    let again = writer
        .window
        .rotate(start + Duration::seconds(ALERT_WINDOW_SECS));
    assert_eq!(again, [resolve]);
}

#[tokio::test]
async fn a_change_the_alarm_queue_cannot_take_is_tried_again_later() {
    let (mut writer, _, _alarms, _feedback) = writer_with_queue(mock_db(), 1);
    // Fill the one-slot queue with a resolution: it is kept open.
    writer.queue_alarms(vec![AlertAction::Resolve {
        alarm: VaultAlarm::CredentialRejected,
        project_id: Some(7),
    }]);
    writer.queue_alarms(vec![AlertAction::Resolve {
        alarm: VaultAlarm::CredentialRejected,
        project_id: Some(8),
    }]);
    assert_eq!(
        writer.window.firing(),
        1,
        "the dropped resolution is retried"
    );
    let refused = stored(proxy_event("proxy.deny", AuditOutcome::Denied));
    let mut actions = Vec::new();
    for _ in 0..DENIED_THRESHOLD {
        actions.extend(writer.window.observe(&refused, Utc::now()));
    }
    assert_eq!(writer.window.firing(), 2);
    writer.queue_alarms(actions);
    assert_eq!(
        writer.window.firing(),
        1,
        "the dropped fire can be raised again"
    );
    let mut rejected = stored(brokered("proxy.response").detail("status", "401"));
    rejected.project_id = Some(8);
    let actions: Vec<_> = (0..REJECTED_THRESHOLD)
        .flat_map(|_| writer.window.count(&rejected))
        .collect();
    assert!(matches!(actions.as_slice(), [AlertAction::Recheck(_)]));
    writer.queue_alarms(actions);
    assert_eq!(
        writer.window.firing(),
        1,
        "a dropped check preserves tracking"
    );
}

#[tokio::test]
async fn alarms_open_before_a_restart_are_tracked_closed_when_quiet_and_not_raised_twice() {
    let start = Utc::now();
    let alarms = RecordingAlarms {
        open: vec![(AlarmType::VaultAccessDenied, Some(7))],
        ..Default::default()
    };
    let (mut writer, _, _alarms, _feedback) = writer_with_queue(mock_db(), 4);
    writer.window = AlertWindow::new(start);
    writer.alarms = Arc::new(alarms);
    read_open_alarms_now(&mut writer).await;
    assert_eq!(writer.window.firing(), 1);
    // Still refusing after the restart: no second alarm.
    let refused = stored(proxy_event("proxy.deny", AuditOutcome::Denied));
    for _ in 0..DENIED_THRESHOLD {
        for action in writer.window.observe(&refused, start) {
            assert!(matches!(action, AlertAction::Recheck(_)));
            assert_eq!(
                apply_alarm(writer.alarms.as_ref(), action, start).await,
                None
            );
        }
    }
    // Quiet for a whole window: closed.
    let next = start + Duration::seconds(ALERT_WINDOW_SECS);
    assert!(
        writer.window.rotate(next).is_empty(),
        "the first window was over"
    );
    let resolved = writer
        .window
        .rotate(next + Duration::seconds(ALERT_WINDOW_SECS));
    assert_eq!(
        resolved,
        [AlertAction::Resolve {
            alarm: VaultAlarm::AccessDenied,
            project_id: Some(7)
        }]
    );
    // An alarm service that cannot answer leaves nothing tracked yet.
    let (mut blind, _, _alarms, _feedback) = writer_with_queue(mock_db(), 4);
    blind.alarms = Arc::new(FailingAlarms);
    read_open_alarms_now(&mut blind).await;
    assert_eq!(blind.window.firing(), 0);
    assert_eq!(
        blind.open_alarms.unread.len(),
        2,
        "both types are read again"
    );
}

/// Cannot answer `open_projects` for the first `failures` calls, then
/// reports one open alarm of each type for project 7.
struct FlakyAlarms {
    failures: std::sync::atomic::AtomicU32,
}

#[async_trait::async_trait]
impl AlarmSink for FlakyAlarms {
    async fn fire(&self, _: FireAlarmRequest) -> Result<Option<i32>, AlarmError> {
        Ok(Some(1))
    }
    async fn resolve(
        &self,
        _: Option<i32>,
        _: AlarmType,
        _: chrono::DateTime<Utc>,
    ) -> Result<Vec<i32>, AlarmError> {
        Ok(vec![1])
    }
    async fn open_projects(&self, _: AlarmType, _: u64) -> Result<Vec<Option<i32>>, AlarmError> {
        let left = self.failures.load(std::sync::atomic::Ordering::Relaxed);
        if left > 0 {
            self.failures
                .store(left - 1, std::sync::atomic::Ordering::Relaxed);
            return Err(unavailable());
        }
        Ok(vec![Some(7)])
    }
    async fn close(&self, _: i32, _: Option<i32>) -> Result<(), AlarmError> {
        Ok(())
    }
}

/// Lets a spawned read run to completion on the paused clock.
async fn settle() {
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
}

/// Starts the restart read as the writer does, and applies it once it is
/// done.
async fn read_open_alarms_now(writer: &mut Writer) {
    writer.start_open_alarms_read();
    settle().await;
    writer.retry_open_alarms().await;
    assert!(writer.open_alarms.running.is_none(), "the read is done");
}

fn fire(alarm: VaultAlarm, project_id: Option<i32>) -> AlertAction {
    AlertAction::Fire(super::alerts::FireVaultAlarm {
        alarm,
        project_id,
        subject: "subject".into(),
        sandbox_id: None,
        sandbox: None,
        service_name: None,
        vault_id: None,
        count: DENIED_THRESHOLD,
        attempt: 1,
    })
}

/// Reports project 7's `VaultAccessDenied` alarm as open, after 5 seconds.
struct SlowReadAlarms;

#[async_trait::async_trait]
impl AlarmSink for SlowReadAlarms {
    async fn fire(&self, _: FireAlarmRequest) -> Result<Option<i32>, AlarmError> {
        Ok(Some(1))
    }
    async fn resolve(
        &self,
        _: Option<i32>,
        _: AlarmType,
        _: chrono::DateTime<Utc>,
    ) -> Result<Vec<i32>, AlarmError> {
        Ok(vec![1])
    }
    async fn open_projects(
        &self,
        alarm_type: AlarmType,
        _: u64,
    ) -> Result<Vec<Option<i32>>, AlarmError> {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        Ok(match alarm_type {
            AlarmType::VaultAccessDenied => vec![Some(7)],
            _ => Vec::new(),
        })
    }
    async fn close(&self, _: i32, _: Option<i32>) -> Result<(), AlarmError> {
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn alarms_raised_during_the_restart_read_wait_for_it_and_open_ones_are_not_raised_again() {
    let (mut writer, _, mut alarm_rx, _feedback) = writer_with_queue(mock_db(), 4);
    writer.alarms = Arc::new(SlowReadAlarms);
    // Starting the read does not wait for it: the writer keeps draining.
    writer.start_open_alarms_read();
    writer.queue_alarms(vec![
        fire(VaultAlarm::AccessDenied, Some(7)),
        fire(VaultAlarm::CredentialRejected, Some(7)),
    ]);
    assert!(alarm_rx.try_recv().is_err(), "held until the read is done");
    writer.retry_open_alarms().await;
    assert!(alarm_rx.try_recv().is_err(), "the read is still running");

    tokio::time::sleep(std::time::Duration::from_secs(11)).await;
    writer.retry_open_alarms().await;
    // Already open before the restart: tracked, not raised a second time.
    assert!(writer.window.is_firing((VaultAlarm::AccessDenied, Some(7))));
    let raised = alarm_rx.try_recv().unwrap();
    assert!(matches!(
        raised,
        AlertAction::Fire(ref fire) if fire.key() == (VaultAlarm::CredentialRejected, Some(7))
    ));
    assert!(alarm_rx.try_recv().is_err());
    // From now on alarms go straight to the queue.
    writer.queue_alarms(vec![fire(VaultAlarm::AccessDenied, Some(8))]);
    assert!(alarm_rx.try_recv().is_ok());
}

#[tokio::test(start_paused = true)]
async fn a_failed_read_of_open_alarms_is_retried_with_backoff_until_it_works() {
    let (mut writer, _, _alarms, _feedback) = writer_with_queue(mock_db(), 4);
    // Both types fail at startup, then once more on the first retry.
    writer.alarms = Arc::new(FlakyAlarms { failures: 3.into() });
    read_open_alarms_now(&mut writer).await;
    assert_eq!(writer.window.firing(), 0);
    assert_eq!(writer.open_alarms.delay, OPEN_ALARMS_FIRST_RETRY);

    // Not due yet: nothing starts.
    writer.retry_open_alarms().await;
    assert!(writer.open_alarms.running.is_none());

    tokio::time::advance(OPEN_ALARMS_FIRST_RETRY).await;
    writer.retry_open_alarms().await;
    assert!(writer.open_alarms.running.is_some(), "due: a read starts");
    settle().await;
    writer.retry_open_alarms().await;
    // One type read, the other failed again: tracked, and retried later.
    assert_eq!(writer.window.firing(), 1);
    assert_eq!(writer.open_alarms.unread.len(), 1);
    assert_eq!(writer.open_alarms.delay, OPEN_ALARMS_FIRST_RETRY * 2);

    tokio::time::advance(OPEN_ALARMS_FIRST_RETRY * 2).await;
    writer.retry_open_alarms().await;
    settle().await;
    writer.retry_open_alarms().await;
    assert_eq!(writer.window.firing(), 2, "both alarms are tracked");
    assert!(writer.open_alarms.unread.is_empty());
    assert!(writer.open_alarms.next_at.is_none(), "nothing left to read");
}

#[tokio::test]
async fn the_retry_delay_stops_growing_at_its_cap() {
    let (mut writer, _, _alarms, _feedback) = writer_with_queue(mock_db(), 4);
    let failed = || super::writer::OpenAlarms {
        open: Vec::new(),
        unread: vec![VaultAlarm::AccessDenied],
    };
    let mut delays = Vec::new();
    for _ in 0..6 {
        writer.apply_open_alarms(failed());
        delays.push(writer.open_alarms.delay.as_secs());
    }
    assert_eq!(delays, [30, 60, 120, 240, 300, 300]);
    assert_eq!(writer.open_alarms.delay, OPEN_ALARMS_MAX_RETRY);
    // A read that works ends the retries and starts the backoff over.
    writer.apply_open_alarms(super::writer::OpenAlarms::default());
    assert!(writer.open_alarms.next_at.is_none());
    writer.apply_open_alarms(failed());
    assert_eq!(writer.open_alarms.delay, OPEN_ALARMS_FIRST_RETRY);
}

#[test]
fn a_failed_resolution_is_kept_however_many_alarms_are_open() {
    let (mut writer, _, _alarms, feedback) = writer_with_queue(mock_db(), 4);
    for project in 0..MAX_ALERT_KEYS as i32 {
        writer
            .window
            .reopen((VaultAlarm::AccessDenied, Some(project)));
        writer
            .window
            .reopen((VaultAlarm::CredentialRejected, Some(project)));
    }
    let key = (
        VaultAlarm::CredentialRejected,
        Some(MAX_ALERT_KEYS as i32 + 1),
    );
    feedback.report(AlarmFeedback::ResolveFailed(key));
    writer.apply_feedback();
    assert!(
        writer.window.is_firing(key),
        "the next quiet window closes it"
    );
    assert_eq!(writer.window.firing(), 2 * MAX_ALERT_KEYS + 1);
}

#[tokio::test]
async fn every_failed_change_comes_back_however_many_fail_at_once() {
    // More failures than the alarm queue holds: none is lost.
    let failures = ALARM_QUEUE * 3;
    let (tx, rx) = mpsc::channel(failures);
    for project in 0..failures as i32 {
        tx.send(AlertAction::Resolve {
            alarm: VaultAlarm::CredentialRejected,
            project_id: Some(project),
        })
        .await
        .unwrap();
    }
    drop(tx);
    let feedback = Arc::new(AlarmFeedbackBox::default());
    run_alarms(
        rx,
        Arc::new(FailingAlarms),
        mock_db(),
        Arc::clone(&feedback),
    )
    .await;

    let (mut writer, _, _alarms, _) = writer_with_queue(mock_db(), 4);
    writer.feedback = feedback;
    writer.apply_feedback();
    assert_eq!(
        writer.window.firing(),
        failures,
        "every resolution stays open"
    );
}

#[test]
fn tunnel_cuts_from_revocation_or_expiry_are_not_refusals() {
    let start = Utc::now();
    let mut window = AlertWindow::new(start);
    let cut = stored(proxy_event("proxy.tunnel_cut", AuditOutcome::Denied));
    assert!(!cut.event.is_refusal());
    for _ in 0..DENIED_THRESHOLD * 3 {
        assert!(window.observe(&cut, start).is_empty());
    }
    let refused = stored(proxy_event("proxy.deny", AuditOutcome::Denied));
    assert!(refused.event.is_refusal());
}

#[tokio::test]
async fn a_failed_gap_write_keeps_the_gap_without_counting_its_events_twice() {
    let (mut writer, dropped, _alarms, _feedback) = writer_with_queue(mock_db(), 4);
    dropped.add_for_tests(10);
    // The mock database answers nothing, so every insert attempt fails.
    writer.flush(&mut Vec::new()).await;
    writer.flush(&mut Vec::new()).await;
    assert_eq!(dropped.unreported(), 10, "the gap is still to be written");
    assert_eq!(dropped.total(), 10, "and its events are counted once");
    // A failed batch adds only its own events.
    let mut batch = vec![AccessEvent::from_audit(&brokered("proxy.inject"))];
    writer.flush(&mut batch).await;
    assert_eq!((dropped.unreported(), dropped.total()), (11, 11));
}

#[tokio::test]
async fn events_the_proxy_dropped_before_shipping_become_a_gap() {
    let upstream = Arc::new(std::sync::atomic::AtomicU64::new(3));
    let (mut writer, dropped, _alarms, _feedback) = writer_with_queue(mock_db(), 4);
    let reader = Arc::clone(&upstream);
    writer.upstream = Arc::new(move || reader.load(std::sync::atomic::Ordering::Relaxed));
    writer.upstream_seen = 3;
    writer.count_upstream_drops();
    assert_eq!(
        dropped.total(),
        0,
        "drops from before the log started are not its gap"
    );
    upstream.store(8, std::sync::atomic::Ordering::Relaxed);
    writer.count_upstream_drops();
    writer.count_upstream_drops();
    assert_eq!((dropped.unreported(), dropped.total()), (5, 5));
}

#[tokio::test(start_paused = true)]
async fn a_database_call_that_never_answers_is_cut_off() {
    let stuck = std::future::pending::<()>();
    assert_eq!(with_deadline(stuck).await, Err(TimedOut));
    assert_eq!(with_deadline(async { 4 }).await, Ok(4));
}

#[tokio::test]
async fn a_full_channel_drops_counts_and_never_blocks_the_data_plane() {
    let (tx, mut rx) = mpsc::channel(1);
    let dropped = Arc::new(DropCounter::default());
    let shipper = AccessLogShipper::for_tests(tx, Arc::clone(&dropped));
    let batch = [brokered("proxy.inject"), brokered("proxy.response")];
    shipper.ship(&batch).await.unwrap();
    // The channel is full now; a second batch must return at once, Ok.
    tokio::time::timeout(std::time::Duration::from_millis(100), shipper.ship(&batch))
        .await
        .expect("ship must not wait for the writer")
        .unwrap();
    assert_eq!(dropped.total(), 2);
    assert_eq!(rx.recv().await.unwrap().len(), 2);
    // A stopped writer is a drop too, not an error the batcher would retry.
    drop(rx);
    shipper.ship(&batch).await.unwrap();
    assert_eq!(dropped.total(), 4);
}

/// A real database, or `None` (with a message) when Docker is unavailable.
async fn database() -> Option<temps_test_utils::TestDatabase> {
    if !temps_test_utils::external_database_configured()
        && !temps_test_utils::docker_available().await
    {
        eprintln!("Skipping vault access log database test: Docker unavailable");
        return None;
    }
    Some(
        temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap(),
    )
}

async fn seed(db: &DatabaseConnection) {
    db.execute_unprepared(&format!(
        "INSERT INTO users (id,name,email) VALUES (9701,'Log user','log@example.com'); \
         INSERT INTO sandboxes (id,public_id,name,user_id,status,backend) \
           VALUES (42,'sbx_log','log box',9701,'running','docker'), \
                  (43,'sbx_other','other box',9701,'running','docker'); \
         INSERT INTO sandbox_access_services(id,name,policy,max_ttl_seconds,enabled) \
           VALUES('svc_model','Model API','{{}}',60,true); \
         INSERT INTO access_vaults(id,name,service_ids) VALUES('vault_1','Team vault',ARRAY['svc_model']); \
         INSERT INTO access_bundles(id,vault_id,name,service_ids,ttl_seconds) \
           VALUES('bundle_1','vault_1','Bundle',ARRAY['svc_model'],60); \
         INSERT INTO access_vault_links(id,vault_id,sandbox_id) VALUES('link_1','vault_1',42); \
         INSERT INTO sandbox_service_grants(id,service_id,sandbox_id,service_version,policy_snapshot,created_by,expires_at) \
           VALUES('{grant}','svc_model',42,1,'{{}}',9701,now()+interval '60 seconds'); \
         INSERT INTO access_sessions(id,vault_id,link_id,bundle_id,bundle_name,bundle_version,consumer_kind,consumer_id,sandbox_id,created_by,consent,grant_ids,created_at,expires_at) \
           VALUES('session_1','vault_1','link_1','bundle_1','Bundle',1,'sandbox','sbx_log',42,9701,'{{}}',ARRAY['{grant}'],now(),now()+interval '60 seconds')",
        grant = grant_of_rule()
    ))
    .await
    .unwrap();
}

fn writer(db: Arc<DatabaseConnection>) -> (Writer, Arc<DropCounter>, mpsc::Receiver<AlertAction>) {
    let (writer, dropped, alarm_rx, _) = writer_with_queue(db, 64);
    (writer, dropped, alarm_rx)
}

type Feedback = Arc<AlarmFeedbackBox>;

fn writer_with_queue(
    db: Arc<DatabaseConnection>,
    alarm_queue: usize,
) -> (
    Writer,
    Arc<DropCounter>,
    mpsc::Receiver<AlertAction>,
    Feedback,
) {
    let dropped = Arc::new(DropCounter::default());
    let (alarm_tx, alarm_rx) = mpsc::channel(alarm_queue);
    let feedback = Arc::new(AlarmFeedbackBox::default());
    (
        Writer {
            db,
            dropped: Arc::clone(&dropped),
            grants: GrantCache::default(),
            window: AlertWindow::new(Utc::now()),
            alarm_tx,
            feedback: Arc::clone(&feedback),
            alarms: Arc::new(RecordingAlarms::default()),
            open_alarms: OpenAlarmsRead::default(),
            unresolved_rejections: Default::default(),
            upstream: Arc::new(|| 0),
            upstream_seen: 0,
        },
        dropped,
        alarm_rx,
        feedback,
    )
}

#[derive(sea_orm::FromQueryResult, Debug)]
struct StoredRow {
    action: String,
    outcome: String,
    consumer_id: Option<String>,
    sandbox_id: Option<i32>,
    session_id: Option<String>,
    grant_id: Option<String>,
    service_id: Option<String>,
    vault_id: Option<String>,
    path: Option<String>,
    status: Option<i16>,
    detail: serde_json::Value,
}

async fn stored_rows(db: &DatabaseConnection) -> Vec<StoredRow> {
    use sea_orm::FromQueryResult;
    StoredRow::find_by_statement(sea_orm::Statement::from_string(
        sea_orm::DatabaseBackend::Postgres,
        "SELECT action, outcome, consumer_id, sandbox_id, session_id, grant_id, service_id, \
         vault_id, path, status, detail FROM vault_access_events ORDER BY at, action",
    ))
    .all(db)
    .await
    .unwrap()
}

#[tokio::test]
async fn the_writer_stores_resolved_secret_free_rows_once_and_records_gaps() {
    let Some(mut test) = database().await else {
        return;
    };
    let db = test.connection_arc();
    seed(db.as_ref()).await;
    let (mut writer, dropped, _alarms) = writer(db.clone());

    let secret = "sk-live-never-stored";
    let inject = brokered("proxy.inject")
        .detail("authorization", format!("Bearer {secret}"))
        // A secret in a path segment as well as in the query string.
        .detail("path", format!("/v1/{secret}/messages?key={secret}"));
    let mut response = brokered("proxy.response")
        .detail("status", "200")
        .detail("duration_ms", "12");
    response.at = inject.at + Duration::milliseconds(5);
    let mut refused = proxy_event("proxy.deny", AuditOutcome::Denied)
        .detail("reason", "no rule allows POST /admin");
    refused.at = inject.at + Duration::milliseconds(10);
    let batch: Vec<AccessEvent> = [&inject, &response, &refused]
        .into_iter()
        .map(AccessEvent::from_audit)
        .collect();

    writer.flush(&mut batch.clone()).await;
    // A retried batch (the data plane resends until it is accepted) is not
    // stored twice.
    writer.flush(&mut batch.clone()).await;
    let rows = stored_rows(db.as_ref()).await;
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert_eq!(writer.grants.len(), 1, "the grant's resolution is cached");

    let inject_row = &rows[0];
    assert_eq!(inject_row.action, "proxy.inject");
    assert_eq!(
        inject_row.consumer_id.as_deref(),
        Some("consumer_sandbox_42")
    );
    assert_eq!(inject_row.sandbox_id, Some(42));
    assert_eq!(inject_row.session_id.as_deref(), Some("session_1"));
    assert_eq!(inject_row.grant_id, Some(grant_of_rule()));
    assert_eq!(inject_row.service_id.as_deref(), Some("svc_model"));
    assert_eq!(inject_row.vault_id.as_deref(), Some("vault_1"));
    // The rule is not marked `log_path`: every segment is masked.
    assert_eq!(inject_row.path.as_deref(), Some("/*/*/*"));
    assert!(
        !format!("{rows:?}").contains(secret),
        "no stored field carries the secret"
    );
    assert_eq!(rows[1].status, Some(200));
    let refused_row = &rows[2];
    assert_eq!(refused_row.outcome, "denied");
    assert_eq!(
        refused_row.consumer_id.as_deref(),
        Some("consumer_sandbox_42")
    );
    assert_eq!(refused_row.vault_id, None);
    assert_eq!(refused_row.detail["reason"], "no rule allows POST /*");

    // Nothing anywhere in the table carries the header, query or secret.
    let everything = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT row_to_json(e)::text AS row FROM vault_access_events e",
        ))
        .await
        .unwrap();
    for row in everything {
        let text: String = row.try_get("", "row").unwrap();
        assert!(!text.contains(secret), "{text}");
        assert!(!text.to_lowercase().contains("authorization"), "{text}");
        assert!(!text.contains("key="), "{text}");
    }

    // Events the shipper had to drop leave a gap row with their count.
    dropped.add_for_tests(128);
    writer.flush(&mut Vec::new()).await;
    let rows = stored_rows(db.as_ref()).await;
    let gap = rows
        .iter()
        .find(|row| row.action == DROPPED_ACTION)
        .expect("a gap row");
    assert_eq!(gap.outcome, "failure");
    assert_eq!(gap.detail["dropped_events"], 128);
    test.cleanup().await;
}

/// An agent's grant has no sandbox; its rows name the key's consumer, and
/// the grant is found in the table, not the sandbox-only compatibility view.
#[tokio::test]
async fn agent_requests_are_logged_under_the_keys_consumer() {
    let Some(mut test) = database().await else {
        return;
    };
    let db = test.connection_arc();
    seed(db.as_ref()).await;
    db.execute_unprepared(&format!(
        "INSERT INTO api_keys(id,name,key_hash,key_prefix,user_id,role_type,is_active,created_at,updated_at,bundle_id,expires_at) \
           VALUES(5,'Agent','hash-agent-log','tkv_abcd',9701,'vault_launcher',true,now(),now(),'bundle_1',now()+interval '30 days'); \
         INSERT INTO access_consumers(id,kind,api_key_id) VALUES('consumer_api_key_5','api_key',5); \
         INSERT INTO access_vault_links(id,vault_id,access_consumer_id) VALUES('link_agent','vault_1','consumer_api_key_5'); \
         UPDATE access_grants SET sandbox_id=NULL, access_consumer_id='consumer_api_key_5' WHERE id='{grant}'; \
         UPDATE access_sessions SET consumer_kind='api_key', consumer_id='consumer_api_key_5', sandbox_id=NULL, \
           link_id='link_agent', access_consumer_id='consumer_api_key_5', agent_token_hash=repeat('a',64) WHERE id='session_1'",
        grant = grant_of_rule()
    ))
    .await
    .unwrap();
    let (mut writer, _dropped, _alarms) = writer(db.clone());
    let inject = AuditEvent::new("node:x", "proxy.inject", AuditOutcome::Success)
        .target(format!("rule:{RULE}"))
        .detail("label.api_key_id", "5")
        .detail("scope", "temps:project:7");
    // A refusal that matched no rule names no grant: the binding's trusted
    // labels say which session and vault it came through.
    let mut refused = AuditEvent::new("node:x", "proxy.deny", AuditOutcome::Denied)
        .detail("label.api_key_id", "5")
        .detail("label.consumer_id", "consumer_api_key_5")
        .detail("label.session_id", "session_1")
        .detail("label.vault_id", "vault_1")
        .detail("label.project_id", "7");
    refused.at = inject.at + Duration::milliseconds(5);
    writer
        .flush(&mut vec![
            AccessEvent::from_audit(&inject),
            AccessEvent::from_audit(&refused),
        ])
        .await;
    let rows = stored_rows(db.as_ref()).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0].consumer_id.as_deref(), Some("consumer_api_key_5"));
    assert_eq!(rows[0].sandbox_id, None);
    assert_eq!(rows[0].session_id.as_deref(), Some("session_1"));
    assert_eq!(rows[0].vault_id.as_deref(), Some("vault_1"));
    assert_eq!(rows[0].service_id.as_deref(), Some("svc_model"));
    assert_eq!(rows[1].consumer_id.as_deref(), Some("consumer_api_key_5"));
    assert_eq!(rows[1].grant_id, None);
    assert_eq!(rows[1].session_id.as_deref(), Some("session_1"));
    assert_eq!(rows[1].vault_id.as_deref(), Some("vault_1"));
    test.cleanup().await;
}

/// A rule marked `log_path` stores its own literal segments, and still
/// masks whatever the request added past them.
#[tokio::test]
async fn a_rule_marked_log_path_stores_only_its_literal_segments() {
    let Some(mut test) = database().await else {
        return;
    };
    let db = test.connection_arc();
    seed(db.as_ref()).await;
    db.execute_unprepared(&format!(
        "UPDATE access_grants SET policy_snapshot = '{{\"log_path\":true,\"path_prefixes\":[\"/v1\"]}}' \
         WHERE id = '{}'",
        grant_of_rule()
    ))
    .await
    .unwrap();
    let (mut writer, _dropped, _alarms) = writer(db.clone());
    let secret = "abcdefghijkl";
    let mut logged = brokered("proxy.inject").detail("path", format!("/v1/{secret}/messages"));
    let mut outside = brokered("proxy.inject").detail("path", format!("/hooks/{secret}"));
    outside.at = logged.at + Duration::milliseconds(5);
    logged.at -= Duration::milliseconds(5);
    writer
        .flush(&mut vec![
            AccessEvent::from_audit(&logged),
            AccessEvent::from_audit(&outside),
        ])
        .await;
    let rows = stored_rows(db.as_ref()).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0].path.as_deref(), Some("/v1/*/*"));
    assert_eq!(
        rows[0].grant_id,
        Some(grant_of_rule()),
        "the rule is stored"
    );
    // Not under the rule's prefix: masked as any other path.
    assert_eq!(rows[1].path.as_deref(), Some("/*/*"));
    assert!(!format!("{rows:?}").contains(secret), "{rows:?}");
    test.cleanup().await;
}

/// A sandbox on a worker node has no rows because nothing records them yet,
/// and the list says so instead of reading as a sandbox that made no
/// requests.
#[tokio::test]
async fn a_worker_sandbox_s_log_says_its_requests_are_not_recorded() {
    let Some(mut test) = database().await else {
        return;
    };
    let db = test.connection_arc();
    seed(db.as_ref()).await;
    db.execute_unprepared(
        "INSERT INTO nodes (id, name, token_hash, address, private_address, role, status, \
           labels, capacity, compute_cidr) VALUES (9702, 'log-worker', 'log-worker-hash', \
           'http://127.0.0.1:9', '10.0.0.3', 'worker', 'active', '{}', '{}', '10.0.4.0/24'); \
         UPDATE sandboxes SET node_id = 9702 WHERE id = 43",
    )
    .await
    .unwrap();
    let service = AccessLogService::new(db.clone());
    let list = |sandbox: Option<&str>| {
        service.list(VaultAccessEventQuery {
            sandbox_id: sandbox.map(str::to_owned),
            ..Default::default()
        })
    };

    let worker = list(Some("sbx_other")).await.unwrap();
    assert_eq!(worker.total, 0);
    assert!(!worker.coverage.recorded);
    assert!(
        worker
            .coverage
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("worker node")),
        "{:?}",
        worker.coverage
    );
    for recorded in [list(Some("sbx_log")).await, list(None).await] {
        let recorded = recorded.unwrap();
        assert!(recorded.coverage.recorded);
        assert_eq!(recorded.coverage.reason, None);
    }
    test.cleanup().await;
}

#[tokio::test]
async fn the_log_lists_newest_first_with_names_filters_and_pages() {
    let Some(mut test) = database().await else {
        return;
    };
    let db = test.connection_arc();
    seed(db.as_ref()).await;
    let (mut writer, _, _alarms) = writer(db.clone());
    let base = Utc::now() - Duration::minutes(10);
    let mut events = Vec::new();
    for i in 0..25 {
        let mut event = brokered("proxy.inject");
        event.at = base + Duration::seconds(i);
        events.push(AccessEvent::from_audit(&event));
    }
    let mut other =
        proxy_event("proxy.deny", AuditOutcome::Denied).detail("label.sandbox_id", "43");
    other.at = base + Duration::seconds(100);
    events.push(AccessEvent::from_audit(&other));
    writer.flush(&mut events).await;

    let service = AccessLogService::new(db.clone());
    let all = service
        .list(VaultAccessEventQuery::default())
        .await
        .unwrap();
    assert_eq!((all.total, all.items.len(), all.page_size), (26, 20, 20));
    assert_eq!(all.items[0].action, "proxy.deny", "newest first");
    assert!(all.items.windows(2).all(|pair| pair[0].at >= pair[1].at));

    let vault = service
        .list(VaultAccessEventQuery {
            vault_id: Some("vault_1".into()),
            page: Some(2),
            page_size: Some(10),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!((vault.total, vault.items.len()), (25, 10));
    let item = &vault.items[0];
    assert_eq!(item.vault_name.as_deref(), Some("Team vault"));
    assert_eq!(item.service_name.as_deref(), Some("Model API"));
    assert_eq!(item.sandbox_id.as_deref(), Some("sbx_log"));
    assert_eq!(item.sandbox_name.as_deref(), Some("log box"));
    let json = serde_json::to_string(item).unwrap();
    assert!(json.contains("Z\""), "dates are UTC with a Z: {json}");

    let other_sandbox = service
        .list(VaultAccessEventQuery {
            sandbox_id: Some("sbx_other".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(other_sandbox.total, 1);
    assert_eq!(
        other_sandbox.items[0].consumer_id.as_deref(),
        Some("consumer_sandbox_43")
    );
    let denied = service
        .list(VaultAccessEventQuery {
            outcome: Some("denied".into()),
            consumer_id: Some("consumer_sandbox_43".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(denied.total, 1);
    let window = service
        .list(VaultAccessEventQuery {
            since: Some(base + Duration::seconds(10)),
            until: Some(base + Duration::seconds(20)),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(window.total, 10);
    let capped = service
        .list(VaultAccessEventQuery {
            page_size: Some(1000),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(capped.page_size, MAX_PAGE_SIZE);

    // Events lost to a full channel or a failed write belong to nobody we
    // know, so every scoped view shows the gap instead of looking complete.
    let (mut gap_writer, dropped, _alarms, _failed) = writer_with_queue(db.clone(), 64);
    dropped.add_for_tests(7);
    gap_writer.flush(&mut Vec::new()).await;
    for scoped in [
        VaultAccessEventQuery {
            vault_id: Some("vault_1".into()),
            ..Default::default()
        },
        VaultAccessEventQuery {
            sandbox_id: Some("sbx_other".into()),
            ..Default::default()
        },
        VaultAccessEventQuery {
            consumer_id: Some("consumer_sandbox_43".into()),
            outcome: Some("failure".into()),
            ..Default::default()
        },
    ] {
        let page = service.list(scoped).await.unwrap();
        assert_eq!(page.items[0].action, DROPPED_ACTION, "{:?}", page.items[0]);
        assert_eq!(page.items[0].detail["dropped_events"], "7");
    }
    // Other filters still apply to it.
    let denied_only = service
        .list(VaultAccessEventQuery {
            sandbox_id: Some("sbx_other".into()),
            outcome: Some("denied".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(denied_only.total, 1);
    assert_eq!(denied_only.items[0].action, "proxy.deny");

    // An alarm about a sandbox names it by its public ID, which the console
    // links to.
    let mut fire = super::alerts::FireVaultAlarm {
        alarm: VaultAlarm::AccessDenied,
        project_id: Some(7),
        subject: sandbox_consumer_id(42),
        sandbox_id: Some(42),
        sandbox: None,
        service_name: None,
        vault_id: None,
        count: DENIED_THRESHOLD,
        attempt: 1,
    };
    name_sandbox(db.as_ref(), &mut fire).await;
    let request = fire.request();
    assert!(
        request.message.contains("sandbox log box (sbx_log)"),
        "{}",
        request.message
    );
    let metadata = request.metadata.unwrap();
    assert_eq!(metadata["sandbox_id"], "sbx_log");
    assert_eq!(metadata["sandbox_name"], "log box");
    test.cleanup().await;
}

#[tokio::test]
async fn invalid_filters_are_refused_before_any_query() {
    // A mock with no results fails any query, so these must not reach it.
    let db =
        Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
    let service = AccessLogService::new(db);
    let now = Utc::now();
    for query in [
        VaultAccessEventQuery {
            outcome: Some("maybe".into()),
            ..Default::default()
        },
        VaultAccessEventQuery {
            since: Some(now),
            until: Some(now - Duration::seconds(1)),
            ..Default::default()
        },
        VaultAccessEventQuery {
            vault_id: Some(String::new()),
            ..Default::default()
        },
    ] {
        assert!(matches!(
            service.list(query).await,
            Err(AccessLogError::InvalidFilter { .. })
        ));
    }
}

/// Fires slowly (past the alarm loop's 15 s wait) and then fails; resolves
/// at once. Records the order in which changes finish.
#[derive(Default)]
struct SlowAlarms {
    finished: Mutex<Vec<&'static str>>,
}

#[async_trait::async_trait]
impl AlarmSink for SlowAlarms {
    async fn fire(&self, _: FireAlarmRequest) -> Result<Option<i32>, AlarmError> {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        self.finished.lock().unwrap().push("fire");
        Err(unavailable())
    }
    async fn resolve(
        &self,
        _: Option<i32>,
        _: AlarmType,
        _: chrono::DateTime<Utc>,
    ) -> Result<Vec<i32>, AlarmError> {
        self.finished.lock().unwrap().push("resolve");
        Ok(vec![1])
    }
    async fn open_projects(&self, _: AlarmType, _: u64) -> Result<Vec<Option<i32>>, AlarmError> {
        Ok(Vec::new())
    }
    async fn close(&self, _: i32, _: Option<i32>) -> Result<(), AlarmError> {
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn a_slow_alarm_change_is_left_to_finish_while_later_ones_go_ahead() {
    let alarms = Arc::new(SlowAlarms::default());
    let (tx, rx) = mpsc::channel(4);
    let feedback = Arc::new(AlarmFeedbackBox::default());
    let key = (VaultAlarm::CredentialRejected, Some(7));
    tx.send(AlertAction::Fire(super::alerts::FireVaultAlarm {
        alarm: key.0,
        project_id: key.1,
        subject: "svc_model".into(),
        sandbox_id: None,
        sandbox: None,
        service_name: None,
        vault_id: None,
        count: REJECTED_THRESHOLD,
        attempt: 1,
    }))
    .await
    .unwrap();
    tx.send(AlertAction::Resolve {
        alarm: VaultAlarm::AccessDenied,
        project_id: Some(8),
    })
    .await
    .unwrap();
    drop(tx);
    run_alarms(rx, alarms.clone(), mock_db(), Arc::clone(&feedback)).await;
    // The slow fire was not cancelled: it finished after the resolve that
    // was queued behind it, and reported its failure back.
    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
    assert_eq!(feedback.take(), [AlarmFeedback::FireFailed(key, 1)]);
    assert_eq!(*alarms.finished.lock().unwrap(), ["resolve", "fire"]);
}

#[test]
fn a_late_failure_of_an_old_raise_leaves_a_newer_raise_tracked() {
    let start = Utc::now();
    let key = (VaultAlarm::AccessDenied, Some(7));
    let refused = stored(proxy_event("proxy.deny", AuditOutcome::Denied));
    let raise = |window: &mut AlertWindow, at| {
        let mut actions = Vec::new();
        for _ in 0..DENIED_THRESHOLD {
            actions.extend(window.observe(&refused, at));
        }
        match actions.pop() {
            Some(AlertAction::Fire(fire)) => fire.attempt,
            other => panic!("expected a fire, got {other:?}"),
        }
    };
    let mut window = AlertWindow::new(start);
    let first = raise(&mut window, start);
    // A quiet window resolves it, and a new breach raises it again while
    // the first raise is still stuck in the alarm service.
    let quiet = start + Duration::seconds(ALERT_WINDOW_SECS);
    window.rotate(quiet);
    window.rotate(quiet + Duration::seconds(ALERT_WINDOW_SECS));
    let breach = quiet + Duration::seconds(ALERT_WINDOW_SECS);
    let second = raise(&mut window, breach);
    assert_ne!(first, second);

    window.forget(key, first);
    assert!(window.is_firing(key), "the newer raise is still tracked");
    window.forget(key, second);
    assert!(!window.is_firing(key));
}

#[test]
fn the_feedback_box_keeps_the_newest_failed_raise_of_an_alarm() {
    let key = (VaultAlarm::AccessDenied, Some(7));
    let feedback = AlarmFeedbackBox::default();
    feedback.report(AlarmFeedback::FireFailed(key, 2));
    feedback.report(AlarmFeedback::FireFailed(key, 1));
    assert_eq!(feedback.take(), [AlarmFeedback::FireFailed(key, 2)]);
}

#[test]
fn a_report_that_none_of_an_alarm_is_open_replaces_its_failed_resolution() {
    let key = (VaultAlarm::AccessDenied, Some(7));
    let feedback = AlarmFeedbackBox::default();
    feedback.report(AlarmFeedback::ResolveFailed(key));
    feedback.report(AlarmFeedback::FireFailed(key, 3));
    assert_eq!(
        feedback.take(),
        [AlarmFeedback::ResolveFailed(key)],
        "a failed raise does not hide an alarm left open"
    );
    feedback.report(AlarmFeedback::ResolveFailed(key));
    feedback.report(AlarmFeedback::FireFailed(key, 0));
    assert_eq!(
        feedback.take(),
        [AlarmFeedback::FireFailed(key, 0)],
        "checked after it, so it is newer"
    );
    feedback.report(AlarmFeedback::FireFailed(key, 3));
    feedback.report(AlarmFeedback::FireFailed(key, 0));
    assert_eq!(
        feedback.take(),
        [
            AlarmFeedback::FireFailed(key, 3),
            AlarmFeedback::FireFailed(key, 0)
        ],
        "a newer raise that failed is still forgotten"
    );
}

#[tokio::test(start_paused = true)]
async fn a_restart_read_does_not_track_again_an_alarm_found_closed_while_it_ran() {
    let key = (VaultAlarm::AccessDenied, Some(7));
    let (mut writer, _, _alarm_rx, feedback) = writer_with_queue(mock_db(), 4);
    // Its snapshot, taken before the late alarm was closed, lists project 7.
    writer.alarms = Arc::new(SlowReadAlarms);
    writer.open_alarms.unread = vec![VaultAlarm::AccessDenied];
    writer.open_alarms.next_at = Some(tokio::time::Instant::now());
    writer.retry_open_alarms().await;
    assert!(writer.open_alarms.running.is_some());
    feedback.report(AlarmFeedback::FireFailed(key, 0));
    writer.apply_feedback();

    tokio::time::sleep(std::time::Duration::from_secs(6)).await;
    writer.retry_open_alarms().await;
    assert!(writer.open_alarms.running.is_none(), "the read is done");
    assert!(
        !writer.window.is_firing(key),
        "a new breach can raise it again"
    );
}

#[tokio::test(start_paused = true)]
async fn a_retry_read_does_not_bring_back_an_alarm_resolved_while_it_ran() {
    let key = (VaultAlarm::AccessDenied, Some(7));
    let (mut writer, _, mut alarm_rx, _feedback) = writer_with_queue(mock_db(), 4);
    // Its snapshot, taken before the resolution, still lists project 7.
    writer.alarms = Arc::new(SlowReadAlarms);
    writer.open_alarms.unread = vec![VaultAlarm::AccessDenied];
    writer.open_alarms.next_at = Some(tokio::time::Instant::now());
    writer.retry_open_alarms().await;
    assert!(writer.open_alarms.running.is_some());
    writer.queue_alarms(vec![AlertAction::Resolve {
        alarm: key.0,
        project_id: key.1,
    }]);
    assert!(alarm_rx.try_recv().is_ok(), "the resolution goes ahead");

    tokio::time::sleep(std::time::Duration::from_secs(6)).await;
    writer.retry_open_alarms().await;
    assert!(writer.open_alarms.running.is_none(), "the read is done");
    assert!(
        !writer.window.is_firing(key),
        "a new breach can raise it again"
    );
}

#[tokio::test(start_paused = true)]
async fn alarms_wait_for_a_read_of_their_type_that_works() {
    // The first read of `VaultAccessDenied` fails; every later read lists
    // project 7 as open for both types.
    let (mut writer, _, mut alarm_rx, _feedback) = writer_with_queue(mock_db(), 8);
    writer.alarms = Arc::new(FlakyAlarms { failures: 1.into() });
    writer.start_open_alarms_read();
    writer.queue_alarms(vec![
        fire(VaultAlarm::AccessDenied, Some(7)),
        fire(VaultAlarm::CredentialRejected, Some(7)),
        fire(VaultAlarm::CredentialRejected, Some(8)),
    ]);
    settle().await;
    writer.retry_open_alarms().await;
    // The type that was read: project 8 is raised, project 7 is already open.
    let raised = alarm_rx.try_recv().unwrap();
    assert!(matches!(
        raised,
        AlertAction::Fire(ref fire) if fire.key() == (VaultAlarm::CredentialRejected, Some(8))
    ));
    assert!(alarm_rx.try_recv().is_err());
    // The type that was not read keeps its alarm until a read works.
    assert_eq!(writer.open_alarms.held.len(), 1);

    tokio::time::advance(OPEN_ALARMS_FIRST_RETRY).await;
    writer.retry_open_alarms().await;
    settle().await;
    writer.retry_open_alarms().await;
    assert!(writer.open_alarms.held.is_empty());
    assert!(
        alarm_rx.try_recv().is_err(),
        "already open: not raised again"
    );
    assert!(writer.window.is_firing((VaultAlarm::AccessDenied, Some(7))));
}

#[tokio::test(start_paused = true)]
async fn held_alarms_are_raised_when_their_type_cannot_be_read_in_time() {
    let (mut writer, _, mut alarm_rx, _feedback) = writer_with_queue(mock_db(), 4);
    writer.alarms = Arc::new(FailingAlarms);
    writer.start_open_alarms_read();
    let refused = stored(proxy_event("proxy.deny", AuditOutcome::Denied));
    let start = writer.window.started();
    for at in [start, start + Duration::seconds(ALERT_WINDOW_SECS)] {
        let actions = (0..DENIED_THRESHOLD)
            .flat_map(|_| writer.window.observe(&refused, at))
            .collect();
        writer.queue_alarms(actions);
    }
    assert_eq!(writer.open_alarms.held.len(), 1);
    settle().await;
    writer.retry_open_alarms().await;
    assert!(
        alarm_rx.try_recv().is_err(),
        "held while the read is retried"
    );

    tokio::time::advance(super::writer::OPEN_ALARMS_HOLD).await;
    writer.retry_open_alarms().await;
    let Ok(AlertAction::Fire(held)) = alarm_rx.try_recv() else {
        panic!("expected the held alarm to be raised");
    };
    assert_eq!(held.attempt, 2, "the current attempt owns the held raise");
    assert!(alarm_rx.try_recv().is_err());
    // From now on alarms of that type go straight to the queue.
    writer.queue_alarms(vec![fire(VaultAlarm::AccessDenied, Some(8))]);
    assert!(alarm_rx.try_recv().is_ok());
}

/// Records the cutoff each resolution was given.
#[derive(Default)]
struct CutoffAlarms {
    cutoffs: Mutex<Vec<chrono::DateTime<Utc>>>,
}

#[async_trait::async_trait]
impl AlarmSink for CutoffAlarms {
    async fn fire(&self, _: FireAlarmRequest) -> Result<Option<i32>, AlarmError> {
        Ok(Some(1))
    }
    async fn resolve(
        &self,
        _: Option<i32>,
        _: AlarmType,
        fired_before: chrono::DateTime<Utc>,
    ) -> Result<Vec<i32>, AlarmError> {
        self.cutoffs.lock().unwrap().push(fired_before);
        Ok(vec![1])
    }
    async fn open_projects(&self, _: AlarmType, _: u64) -> Result<Vec<Option<i32>>, AlarmError> {
        Ok(Vec::new())
    }
    async fn close(&self, _: i32, _: Option<i32>) -> Result<(), AlarmError> {
        Ok(())
    }
}

#[tokio::test]
async fn a_resolution_closes_only_alarms_fired_before_it_was_carried_out() {
    let alarms = Arc::new(CutoffAlarms::default());
    let (tx, rx) = mpsc::channel(1);
    tx.send(AlertAction::Resolve {
        alarm: VaultAlarm::AccessDenied,
        project_id: Some(7),
    })
    .await
    .unwrap();
    drop(tx);
    let before = Utc::now();
    run_alarms(rx, alarms.clone(), mock_db(), Arc::default()).await;
    let after = Utc::now();
    let cutoffs = alarms.cutoffs.lock().unwrap();
    assert_eq!(cutoffs.len(), 1);
    assert!(before <= cutoffs[0] && cutoffs[0] <= after);
}

#[tokio::test(start_paused = true)]
async fn a_held_alarm_whose_condition_ended_is_never_raised() {
    let key = (VaultAlarm::AccessDenied, Some(7));
    let (mut writer, _, mut alarm_rx, _feedback) = writer_with_queue(mock_db(), 4);
    writer.alarms = Arc::new(FailingAlarms);
    writer.start_open_alarms_read();
    writer.queue_alarms(vec![fire(key.0, key.1)]);
    assert_eq!(writer.open_alarms.held.len(), 1);
    // A quiet window resolves it before the hold runs out: neither the
    // raise nor the resolution goes out, so a failed resolution cannot
    // leave it tracked as open either.
    writer.queue_alarms(vec![AlertAction::Resolve {
        alarm: key.0,
        project_id: key.1,
    }]);
    assert!(writer.open_alarms.held.is_empty());
    assert!(alarm_rx.try_recv().is_err());
    assert!(!writer.window.is_firing(key), "a new breach raises it");
    tokio::time::advance(super::writer::OPEN_ALARMS_HOLD).await;
    settle().await;
    writer.retry_open_alarms().await;
    assert!(
        alarm_rx.try_recv().is_err(),
        "the ended condition is not raised"
    );
}

#[tokio::test(start_paused = true)]
async fn a_tick_closes_the_window_before_it_releases_held_alarms() {
    let key = (VaultAlarm::AccessDenied, Some(7));
    let (mut writer, _, mut alarm_rx, _feedback) = writer_with_queue(mock_db(), 4);
    writer.alarms = Arc::new(FailingAlarms);
    writer.start_open_alarms_read();
    writer.queue_alarms(vec![fire(key.0, key.1)]);
    // The window raised it and then stayed quiet; the hold runs out on the
    // same, idle, tick that closes the window.
    writer.window = AlertWindow::new(Utc::now() - Duration::seconds(ALERT_WINDOW_SECS));
    writer.window.reopen(key);
    tokio::time::advance(super::writer::OPEN_ALARMS_HOLD).await;
    settle().await;
    writer.on_tick(&mut Vec::new()).await;
    assert!(
        alarm_rx.try_recv().is_err(),
        "neither raised nor resolved: the condition ended before it went out"
    );
    assert!(!writer.window.is_firing(key));
}

#[test]
fn an_alarm_left_open_by_a_failed_resolution_stays_tracked_whatever_a_later_raise_does() {
    let key = (VaultAlarm::AccessDenied, Some(7));
    let refused = stored(proxy_event("proxy.deny", AuditOutcome::Denied));
    let mut window = AlertWindow::new(Utc::now());
    let mut actions = Vec::new();
    for _ in 0..DENIED_THRESHOLD {
        actions.extend(window.observe(&refused, Utc::now()));
    }
    let Some(AlertAction::Fire(raise)) = actions.pop() else {
        panic!("expected a fire")
    };
    // An earlier resolution of this alarm did not take effect (failed or
    // rejected by the queue), and then this raise fails too.
    window.reopen(key);
    window.forget(key, raise.attempt);
    assert!(
        window.is_firing(key),
        "the open alarm is still closed later"
    );

    let feedback = AlarmFeedbackBox::default();
    feedback.report(AlarmFeedback::ResolveFailed(key));
    feedback.report(AlarmFeedback::FireFailed(key, raise.attempt));
    assert_eq!(feedback.take(), [AlarmFeedback::ResolveFailed(key)]);
}

/// Fires suppressed by the alarm cooldown.
struct CooldownAlarms;

#[async_trait::async_trait]
impl AlarmSink for CooldownAlarms {
    async fn fire(&self, _: FireAlarmRequest) -> Result<Option<i32>, AlarmError> {
        Ok(None)
    }
    async fn resolve(
        &self,
        _: Option<i32>,
        _: AlarmType,
        _: chrono::DateTime<Utc>,
    ) -> Result<Vec<i32>, AlarmError> {
        Ok(Vec::new())
    }
    async fn open_projects(&self, _: AlarmType, _: u64) -> Result<Vec<Option<i32>>, AlarmError> {
        Ok(Vec::new())
    }
    async fn close(&self, _: i32, _: Option<i32>) -> Result<(), AlarmError> {
        Ok(())
    }
}

#[tokio::test]
async fn a_raise_the_cooldown_suppressed_is_tried_again_later() {
    let key = (VaultAlarm::AccessDenied, Some(7));
    let suppressed = apply_alarm(&CooldownAlarms, fire(key.0, key.1), Utc::now()).await;
    assert_eq!(suppressed, Some(AlarmFeedback::FireFailed(key, 1)));
}

#[tokio::test(start_paused = true)]
async fn a_read_that_finished_is_applied_before_overdue_alarms_are_released() {
    let key = (VaultAlarm::AccessDenied, Some(7));
    let (mut writer, _, mut alarm_rx, _feedback) = writer_with_queue(mock_db(), 4);
    // Lists project 7 as open after 5 seconds.
    writer.alarms = Arc::new(SlowReadAlarms);
    writer.start_open_alarms_read();
    writer.queue_alarms(vec![fire(key.0, key.1)]);
    // The read finishes before the hold runs out, but the writer only gets
    // to it after.
    tokio::time::sleep(std::time::Duration::from_secs(11)).await;
    assert!(writer.open_alarms.running.as_ref().unwrap().is_finished());
    tokio::time::advance(super::writer::OPEN_ALARMS_HOLD).await;
    writer.retry_open_alarms().await;
    assert!(
        alarm_rx.try_recv().is_err(),
        "already open: not raised again"
    );
    assert!(writer.window.is_firing(key));
}

#[tokio::test(start_paused = true)]
async fn a_resolution_waits_for_a_slow_raise_of_the_same_alarm() {
    let alarms = Arc::new(SlowAlarms::default());
    let (tx, rx) = mpsc::channel(4);
    let key = (VaultAlarm::CredentialRejected, Some(7));
    tx.send(fire(key.0, key.1)).await.unwrap();
    tx.send(AlertAction::Resolve {
        alarm: key.0,
        project_id: key.1,
    })
    .await
    .unwrap();
    drop(tx);
    run_alarms(rx, alarms.clone(), mock_db(), Arc::default()).await;
    tokio::time::sleep(std::time::Duration::from_secs(120)).await;
    assert_eq!(*alarms.finished.lock().unwrap(), ["fire", "resolve"]);
}

/// A raise that never finishes (a notification channel gone silent); records
/// resolutions.
#[derive(Default)]
struct HungAlarms {
    resolved: Mutex<u32>,
}

#[async_trait::async_trait]
impl AlarmSink for HungAlarms {
    async fn fire(&self, _: FireAlarmRequest) -> Result<Option<i32>, AlarmError> {
        std::future::pending().await
    }
    async fn resolve(
        &self,
        _: Option<i32>,
        _: AlarmType,
        _: chrono::DateTime<Utc>,
    ) -> Result<Vec<i32>, AlarmError> {
        *self.resolved.lock().unwrap() += 1;
        Ok(vec![1])
    }
    async fn open_projects(&self, _: AlarmType, _: u64) -> Result<Vec<Option<i32>>, AlarmError> {
        Ok(Vec::new())
    }
    async fn close(&self, _: i32, _: Option<i32>) -> Result<(), AlarmError> {
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn a_hung_change_holds_later_changes_to_its_alarm_only_for_a_while() {
    let alarms = Arc::new(HungAlarms::default());
    let (tx, rx) = mpsc::channel(4);
    let key = (VaultAlarm::CredentialRejected, Some(7));
    tx.send(fire(key.0, key.1)).await.unwrap();
    tx.send(AlertAction::Resolve {
        alarm: key.0,
        project_id: key.1,
    })
    .await
    .unwrap();
    drop(tx);
    run_alarms(rx, alarms.clone(), mock_db(), Arc::default()).await;
    tokio::time::sleep(super::writer::EARLIER_CHANGE_DEADLINE / 2).await;
    assert_eq!(*alarms.resolved.lock().unwrap(), 0, "waits for the raise");
    tokio::time::sleep(super::writer::EARLIER_CHANGE_DEADLINE).await;
    assert_eq!(*alarms.resolved.lock().unwrap(), 1, "then goes ahead");
}

/// A raise that returns alarm 1 only after `delay` (storing it then, or
/// before, as the real service does before it notifies); a resolution
/// closes `closes`, or fails with `resolve_fails`. Records the alarms closed
/// by ID; `close_fails` makes that fail. `open` is what is still open; the
/// first `open_fails` reads of it fail.
#[derive(Default)]
struct LateAlarms {
    delay: std::time::Duration,
    closes: Vec<i32>,
    resolve_fails: bool,
    close_fails: bool,
    open: Vec<Option<i32>>,
    open_fails: u32,
    open_reads: Mutex<u32>,
    resolved: Mutex<u32>,
    closed_by_id: Mutex<Vec<i32>>,
    close_tries: Mutex<u32>,
}

#[async_trait::async_trait]
impl AlarmSink for LateAlarms {
    async fn fire(&self, _: FireAlarmRequest) -> Result<Option<i32>, AlarmError> {
        tokio::time::sleep(self.delay).await;
        Ok(Some(1))
    }
    async fn resolve(
        &self,
        _: Option<i32>,
        _: AlarmType,
        _: chrono::DateTime<Utc>,
    ) -> Result<Vec<i32>, AlarmError> {
        *self.resolved.lock().unwrap() += 1;
        if self.resolve_fails {
            return Err(unavailable());
        }
        Ok(self.closes.clone())
    }
    async fn open_projects(&self, _: AlarmType, _: u64) -> Result<Vec<Option<i32>>, AlarmError> {
        let mut reads = self.open_reads.lock().unwrap();
        *reads += 1;
        if *reads <= self.open_fails {
            return Err(unavailable());
        }
        Ok(self.open.clone())
    }
    async fn close(&self, alarm_id: i32, _: Option<i32>) -> Result<(), AlarmError> {
        *self.close_tries.lock().unwrap() += 1;
        if self.close_fails {
            return Err(unavailable());
        }
        self.closed_by_id.lock().unwrap().push(alarm_id);
        Ok(())
    }
}

const LATE_KEY: (VaultAlarm, Option<i32>) = (VaultAlarm::CredentialRejected, Some(7));

/// Sends a raise and its resolution through the alarm loop.
async fn raise_then_resolve(alarms: Arc<LateAlarms>, feedback: Arc<AlarmFeedbackBox>) {
    let (tx, rx) = mpsc::channel(4);
    tx.send(fire(LATE_KEY.0, LATE_KEY.1)).await.unwrap();
    tx.send(AlertAction::Resolve {
        alarm: LATE_KEY.0,
        project_id: LATE_KEY.1,
    })
    .await
    .unwrap();
    drop(tx);
    run_alarms(rx, alarms, mock_db(), feedback).await;
}

#[tokio::test(start_paused = true)]
async fn an_alarm_a_slow_raise_stores_after_its_resolution_is_closed_by_its_id() {
    let key = LATE_KEY;
    let untracked = AlarmFeedback::FireFailed(key, 0);
    let run = |alarms: LateAlarms| async move {
        let delay = alarms.delay;
        let close_fails = alarms.close_fails;
        let alarms = Arc::new(alarms);
        let feedback = Arc::new(AlarmFeedbackBox::default());
        raise_then_resolve(alarms.clone(), feedback.clone()).await;
        // Long enough for every try at closing the late alarm.
        tokio::time::sleep(delay * 2 + std::time::Duration::from_secs(3600)).await;
        assert_eq!(*alarms.resolved.lock().unwrap(), 1);
        if close_fails {
            assert_eq!(
                *alarms.close_tries.lock().unwrap(),
                super::writer::LATE_CLOSE_ATTEMPTS
            );
        }
        let closed = alarms.closed_by_id.lock().unwrap().clone();
        (closed, feedback.take())
    };
    let late = super::writer::EARLIER_CHANGE_DEADLINE * 2;

    assert_eq!(
        run(LateAlarms {
            delay: late,
            ..Default::default()
        })
        .await,
        (vec![1], vec![untracked]),
        "the raise stored its alarm after the resolution ran: closed by its ID, and \
         untracked once none of it is open"
    );
    assert_eq!(
        run(LateAlarms {
            delay: late,
            open: vec![key.1],
            ..Default::default()
        })
        .await,
        (vec![1], vec![]),
        "another alarm of it is still open: its tracking stays"
    );
    assert_eq!(
        run(LateAlarms {
            delay: late,
            open: vec![key.1],
            open_fails: 2,
            ..Default::default()
        })
        .await,
        (vec![1], vec![]),
        "reading what is open failed, then showed another alarm of it open"
    );
    assert_eq!(
        run(LateAlarms {
            delay: late,
            open_fails: u32::MAX,
            ..Default::default()
        })
        .await,
        (vec![1], vec![untracked]),
        "what is open could never be read: untracked, so a new breach is not hidden"
    );
    assert_eq!(
        run(LateAlarms {
            delay: late,
            closes: vec![2],
            ..Default::default()
        })
        .await,
        (vec![1], vec![untracked]),
        "the resolution closed another alarm, not the raise's"
    );
    assert_eq!(
        run(LateAlarms {
            delay: late,
            closes: vec![1],
            ..Default::default()
        })
        .await,
        (vec![], vec![]),
        "the raise had stored its alarm and was still notifying: the resolution closed it"
    );
    assert_eq!(
        run(LateAlarms {
            delay: late,
            close_fails: true,
            ..Default::default()
        })
        .await,
        (vec![], vec![]),
        "failing to close it (an operator may have) never marks it open, which would hide a new breach"
    );
    assert_eq!(
        run(LateAlarms {
            delay: super::writer::EARLIER_CHANGE_DEADLINE / 2,
            closes: vec![1],
            ..Default::default()
        })
        .await,
        (vec![], vec![]),
        "the resolution waited for the raise"
    );
}

#[tokio::test(start_paused = true)]
async fn a_failed_resolution_does_not_keep_an_alarm_tracked_once_its_late_alarm_is_closed() {
    let alarms = Arc::new(LateAlarms {
        delay: super::writer::EARLIER_CHANGE_DEADLINE * 2,
        resolve_fails: true,
        ..Default::default()
    });
    let feedback = Arc::new(AlarmFeedbackBox::default());
    raise_then_resolve(alarms.clone(), feedback.clone()).await;

    // The resolution gives up waiting for the raise, and fails: the writer
    // tracks the alarm as open.
    tokio::time::sleep(super::writer::EARLIER_CHANGE_DEADLINE + std::time::Duration::from_secs(5))
        .await;
    let mut window = AlertWindow::new(Utc::now());
    for failed in feedback.take() {
        assert_eq!(failed, AlarmFeedback::ResolveFailed(LATE_KEY));
        window.reopen(LATE_KEY);
    }
    assert!(window.is_firing(LATE_KEY));

    // The raise stores its alarm; it is closed by its ID, and nothing of it
    // is open, so the window stops tracking it and a new breach raises one.
    tokio::time::sleep(super::writer::EARLIER_CHANGE_DEADLINE * 2).await;
    assert_eq!(*alarms.closed_by_id.lock().unwrap(), [1]);
    for feedback in feedback.take() {
        let AlarmFeedback::FireFailed(key, attempt) = feedback else {
            panic!("unexpected {feedback:?}");
        };
        window.forget(key, attempt);
    }
    assert!(!window.is_firing(LATE_KEY));
}

fn grant_row() -> std::collections::BTreeMap<&'static str, sea_orm::Value> {
    std::collections::BTreeMap::from([
        ("grant_id", sea_orm::Value::from(grant_of_rule())),
        ("consumer_id", Some("consumer_sandbox_42".to_owned()).into()),
        ("sandbox_id", Some(42i32).into()),
        ("project_id", Some(7i32).into()),
        ("service_id", "svc_model".into()),
        ("service_name", Some("Model API".to_owned()).into()),
        ("session_id", Some("session_1".to_owned()).into()),
        ("vault_id", Some("vault_1".to_owned()).into()),
        ("sandbox_link", false.into()),
    ])
}

fn no_rows() -> Vec<std::collections::BTreeMap<&'static str, sea_orm::Value>> {
    Vec::new()
}

fn linked_sandbox(id: i32) -> Vec<std::collections::BTreeMap<&'static str, sea_orm::Value>> {
    vec![std::collections::BTreeMap::from([(
        "sandbox_id",
        sea_orm::Value::from(id),
    )])]
}

fn inserted(rows: u64) -> sea_orm::MockExecResult {
    sea_orm::MockExecResult {
        last_insert_id: 0,
        rows_affected: rows,
    }
}

fn rejections(at: chrono::DateTime<Utc>) -> Vec<AccessEvent> {
    (0..REJECTED_THRESHOLD)
        .map(|_| {
            let mut event =
                AccessEvent::from_audit(&brokered("proxy.response").detail("status", "401"));
            event.at = at;
            event
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn rejections_stored_while_grants_cannot_be_looked_up_still_raise_their_alarm() {
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            // The batch's lookup fails, then the first retry; the next works.
            // The later refusal's sandbox has no vault linked to it.
            .append_query_errors([sea_orm::DbErr::Custom("database unavailable".into())])
            .append_query_results([no_rows()])
            .append_query_errors([sea_orm::DbErr::Custom("database unavailable".into())])
            .append_query_results([vec![grant_row()]])
            .append_exec_results([inserted(REJECTED_THRESHOLD as u64), inserted(1)])
            .into_connection(),
    );
    let (mut writer, _, mut alarm_rx) = writer(db);
    let first = super::writer::UNRESOLVED_FIRST_RETRY;

    writer.flush(&mut rejections(Utc::now())).await;
    assert!(
        alarm_rx.try_recv().is_err(),
        "no service to count them against yet"
    );
    assert_eq!(
        writer.unresolved_rejections.events.len(),
        REJECTED_THRESHOLD as usize
    );
    assert!(
        writer
            .unresolved_rejections
            .events
            .iter()
            .all(|e| e.path.is_none() && e.detail.is_empty()),
        "kept without what counting does not need"
    );

    // A later batch is looked up on its own, and the retry waits its delay.
    let refused = AccessEvent::from_audit(&proxy_event("proxy.deny", AuditOutcome::Denied));
    writer.flush(&mut vec![refused]).await;
    writer.retry_unresolved_rejections().await;
    assert!(alarm_rx.try_recv().is_err(), "not looked up again yet");

    tokio::time::advance(first).await;
    writer.retry_unresolved_rejections().await;
    assert!(alarm_rx.try_recv().is_err(), "the retry failed too");
    tokio::time::advance(first).await;
    writer.retry_unresolved_rejections().await;
    assert!(alarm_rx.try_recv().is_err(), "the delay doubled");

    tokio::time::advance(first).await;
    writer.retry_unresolved_rejections().await;
    let Ok(AlertAction::Fire(fire)) = alarm_rx.try_recv() else {
        panic!("the rejections are counted once their grant is looked up");
    };
    assert_eq!(fire.alarm, VaultAlarm::CredentialRejected);
    assert_eq!(fire.project_id, Some(7));
    assert_eq!(fire.subject, "svc_model");
    assert!(writer.unresolved_rejections.events.is_empty());
}

#[tokio::test(start_paused = true)]
async fn rejections_kept_longer_than_a_window_are_not_counted() {
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("database unavailable".into())])
            .append_query_results([vec![grant_row()]])
            .append_exec_results([inserted(REJECTED_THRESHOLD as u64)])
            .into_connection(),
    );
    let (mut writer, _, mut alarm_rx) = writer(db);
    let long_ago = Utc::now() - Duration::seconds(ALERT_WINDOW_SECS + 60);

    writer.flush(&mut rejections(long_ago)).await;
    tokio::time::advance(super::writer::UNRESOLVED_FIRST_RETRY).await;
    writer.retry_unresolved_rejections().await;
    assert!(
        alarm_rx.try_recv().is_err(),
        "ten rejections spread over more than a window raise nothing"
    );
    assert!(writer.unresolved_rejections.events.is_empty());
}

#[tokio::test]
async fn expired_rejections_do_not_take_the_room_of_new_ones() {
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("database unavailable".into())])
            .append_exec_results([inserted(REJECTED_THRESHOLD as u64)])
            .into_connection(),
    );
    let (mut writer, _, _alarms) = writer(db);
    let long_ago = Utc::now() - Duration::seconds(ALERT_WINDOW_SECS + 60);
    writer.unresolved_rejections.events = (0..super::writer::MAX_UNRESOLVED_REJECTIONS)
        .map(|_| rejections(long_ago).remove(0))
        .collect();

    writer.flush(&mut rejections(Utc::now())).await;
    assert_eq!(
        writer.unresolved_rejections.events.len(),
        REJECTED_THRESHOLD as usize,
        "the expired ones are dropped and the new ones kept"
    );
    assert!(writer
        .unresolved_rejections
        .events
        .iter()
        .all(|e| e.at > long_ago));
}

/// Replays, after a failed grant lookup, rejections from the window before
/// the one counting now (`before`) and from this one (`now`); returns the
/// alarm raised, if any.
async fn replay_across_windows(before: u32, now: u32) -> Option<AlertAction> {
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("database unavailable".into())])
            .append_query_results([vec![grant_row()]])
            .append_exec_results([inserted((before + now) as u64)])
            .into_connection(),
    );
    let (mut writer, _, mut alarm_rx) = writer(db);
    let previous_window = writer.window.started() - Duration::seconds(10);
    let mut batch: Vec<AccessEvent> = rejections(previous_window)
        .into_iter()
        .cycle()
        .take(before as usize)
        .collect();
    batch.extend(rejections(Utc::now()).into_iter().take(now as usize));

    writer.flush(&mut batch).await;
    tokio::time::advance(super::writer::UNRESOLVED_FIRST_RETRY).await;
    writer.retry_unresolved_rejections().await;
    assert!(writer.unresolved_rejections.events.is_empty());
    alarm_rx.try_recv().ok()
}

#[tokio::test(start_paused = true)]
async fn a_late_burst_from_the_window_before_raises_its_alarm_on_its_own() {
    let Some(AlertAction::Fire(fire)) = replay_across_windows(REJECTED_THRESHOLD, 0).await else {
        panic!("a burst over the threshold within the window before is not lost");
    };
    assert_eq!(fire.alarm, VaultAlarm::CredentialRejected);
    assert_eq!(fire.count, REJECTED_THRESHOLD);
}

#[tokio::test(start_paused = true)]
async fn late_rejections_from_the_window_before_never_count_with_this_one() {
    assert!(
        replay_across_windows(REJECTED_THRESHOLD - 1, 1)
            .await
            .is_none(),
        "together they could span more than five minutes"
    );
}

#[test]
fn rejections_too_old_to_count_are_dropped_and_counted_for_the_log() {
    let now = Utc::now();
    let mut kept = super::writer::UnresolvedRejections::default();
    kept.events = rejections(now - Duration::seconds(700));
    kept.events.extend(rejections(now).into_iter().take(3));
    assert_eq!(
        kept.drop_older_than(now - Duration::seconds(600)),
        REJECTED_THRESHOLD as usize
    );
    assert_eq!(kept.events.len(), 3);
}

#[test]
fn late_rejections_add_to_the_counts_of_the_window_they_happened_in() {
    let start = Utc::now();
    let mut window = AlertWindow::new(start);
    let rejected = stored(brokered("proxy.response").detail("status", "401"));
    for _ in 0..4 {
        assert!(window.observe(&rejected, start).is_empty());
    }
    window.rotate(start + Duration::seconds(ALERT_WINDOW_SECS));
    for _ in 0..REJECTED_THRESHOLD - 1 {
        assert!(
            fires(&window.observe(&rejected, start + Duration::seconds(ALERT_WINDOW_SECS)))
                .is_empty(),
            "the window open now counts on its own"
        );
    }

    // Two late groups from the closed window, looked up apart: with its four
    // live ones they reach the threshold.
    assert!(fires(&window.observe_previous_window([&rejected, &rejected, &rejected])).is_empty());
    assert_eq!(
        fires(&window.observe_previous_window([&rejected, &rejected, &rejected])),
        [(VaultAlarm::CredentialRejected, REJECTED_THRESHOLD)]
    );
}

#[tokio::test]
async fn rejections_are_kept_by_the_window_counting_now_even_before_it_rotates() {
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("database unavailable".into())])
            .append_exec_results([inserted(REJECTED_THRESHOLD as u64)])
            .into_connection(),
    );
    let (mut writer, _, _alarms) = writer(db);
    let now = Utc::now();
    // Not rotated yet: the window counting now began 10 s ago, so the window
    // before it began 310 s ago, and nothing earlier can count.
    writer.window = AlertWindow::new(now - Duration::seconds(ALERT_WINDOW_SECS + 10));
    let too_old = now - Duration::seconds(ALERT_WINDOW_SECS + 15);
    writer.unresolved_rejections.events = (0..super::writer::MAX_UNRESOLVED_REJECTIONS)
        .map(|_| rejections(too_old).remove(0))
        .collect();

    writer.flush(&mut rejections(now)).await;
    assert_eq!(
        writer.unresolved_rejections.events.len(),
        REJECTED_THRESHOLD as usize,
        "the ones too old for it make room for new ones"
    );
}

/// Flushes rejections that happened `ago` and reach the writer only now,
/// with their grant looked up, to a window that began `window_age` ago and
/// has not closed; returns the alarm raised, if any.
async fn flush_backlog(window_age: Duration, ago: Duration) -> Option<AlertAction> {
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![grant_row()]])
            .append_exec_results([inserted(REJECTED_THRESHOLD as u64)])
            .into_connection(),
    );
    let (mut writer, _, mut alarm_rx) = writer(db);
    let now = Utc::now();
    writer.window = AlertWindow::new(now - window_age);
    writer.flush(&mut rejections(now - ago)).await;
    alarm_rx.try_recv().ok()
}

#[tokio::test]
async fn a_backlog_counts_by_when_its_events_happened() {
    // The window counting now began 10 s ago; the one before it, 310 s ago.
    let current = Duration::seconds(10);
    assert!(
        matches!(
            flush_backlog(current, Duration::seconds(100)).await,
            Some(AlertAction::Fire(_))
        ),
        "a burst from the window just closed still raises its alarm"
    );
    assert!(
        flush_backlog(current, Duration::seconds(ALERT_WINDOW_SECS + 60))
            .await
            .is_none(),
        "one older than that cannot be counted with any window"
    );
}

#[tokio::test]
async fn a_window_left_open_past_its_end_does_not_count_the_one_before_it() {
    // The window began 310 s ago and has not closed: the window counting now
    // began 10 s ago, so a burst from 320 s ago is two windows back.
    let overdue = Duration::seconds(ALERT_WINDOW_SECS + 10);
    assert!(
        flush_backlog(overdue, Duration::seconds(ALERT_WINDOW_SECS + 20))
            .await
            .is_none(),
        "it cannot raise an alarm, counted against the window before the open one"
    );
    assert!(
        matches!(
            flush_backlog(overdue, Duration::seconds(ALERT_WINDOW_SECS)).await,
            Some(AlertAction::Fire(_))
        ),
        "the open window's own burst still raises its alarm"
    );
}

#[test]
fn a_breach_found_late_keeps_its_alarm_open_through_the_next_window() {
    let start = Utc::now();
    let mut window = AlertWindow::new(start);
    let rejected = stored(brokered("proxy.response").detail("status", "401"));
    let key = (VaultAlarm::CredentialRejected, rejected.project_id);
    window.reopen(key);

    // A lagging writer: the window before's rejections arrive only now and
    // reach the threshold. The alarm is open, so nothing is raised.
    let late = vec![&rejected; REJECTED_THRESHOLD as usize];
    assert!(fires(&window.observe_previous_window(late)).is_empty());
    assert!(
        window
            .rotate(start + Duration::seconds(ALERT_WINDOW_SECS))
            .is_empty(),
        "the problem was still on: not resolved"
    );
    assert!(window.is_firing(key));
    assert_eq!(
        window.rotate(start + Duration::seconds(2 * ALERT_WINDOW_SECS)),
        [AlertAction::Resolve {
            alarm: key.0,
            project_id: key.1
        }],
        "a quiet window after it resolves it"
    );
}

#[tokio::test]
async fn the_event_that_brings_a_window_to_the_threshold_counts_before_it_closes() {
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![grant_row()]])
            .append_exec_results([inserted(1)])
            .into_connection(),
    );
    let (mut writer, _, mut alarm_rx) = writer(db);
    let now = Utc::now();
    // The window ended 5 s ago and has not closed yet; its alarm is open and
    // it counted one rejection short of the threshold.
    writer.window = AlertWindow::new(now - Duration::seconds(ALERT_WINDOW_SECS + 5));
    let rejected = stored(brokered("proxy.response").detail("status", "401"));
    let key = (VaultAlarm::CredentialRejected, rejected.project_id);
    writer.window.reopen(key);
    for _ in 0..REJECTED_THRESHOLD - 1 {
        assert!(writer.window.count(&rejected).is_empty());
    }

    // The last one happened in it, but reaches the writer after it ended.
    writer
        .flush(
            &mut rejections(now - Duration::seconds(10))
                .into_iter()
                .take(1)
                .collect(),
        )
        .await;
    assert!(matches!(alarm_rx.try_recv(), Ok(AlertAction::Recheck(_))));
    assert!(
        alarm_rx.try_recv().is_err(),
        "the window was over the threshold: its alarm is not resolved"
    );
    assert!(writer.window.is_firing(key));
}

/// An agent key's events keep its name and issuer after the key, and with it
/// its consumer, is deleted (ADR-132 §4).
#[tokio::test]
async fn a_deleted_agent_key_is_still_named_in_the_log() {
    let Some(mut test) = database().await else {
        return;
    };
    let db = test.connection_arc();
    seed(db.as_ref()).await;
    // What the key's trigger recorded when it was issued; the key is gone.
    db.execute_unprepared(
        "INSERT INTO access_consumer_attributions(consumer_id,name,issued_by) \
           VALUES('consumer_api_key_77','laptop agent',9701); \
         INSERT INTO vault_access_events(at,event_id,action,outcome,consumer_id,vault_id,detail) \
           VALUES(now(),'evt_agent','proxy.inject','success','consumer_api_key_77','vault_1','{}')",
    )
    .await
    .unwrap();
    let page = AccessLogService::new(db.clone())
        .list(VaultAccessEventQuery {
            vault_id: Some("vault_1".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let event = page
        .items
        .iter()
        .find(|item| item.event_id == "evt_agent")
        .unwrap();
    assert_eq!(event.consumer_id.as_deref(), Some("consumer_api_key_77"));
    assert_eq!(event.api_key_name.as_deref(), Some("laptop agent"));
    assert_eq!(event.api_key_issuer_name.as_deref(), Some("Log user"));
    test.cleanup().await;
}

#[test]
fn alarms_about_a_vault_linked_to_the_sandbox_itself_are_system_alarms() {
    let raised = |sandbox_link: bool| {
        let grants = HashMap::from([(
            grant_of_rule(),
            GrantResolution {
                sandbox_link,
                ..resolution()
            },
        )]);
        let resolve =
            |event: AuditEvent| StoredEvent::resolve(AccessEvent::from_audit(&event), &grants);
        let refused =
            resolve(proxy_event("proxy.deny", AuditOutcome::Denied).target(format!("rule:{RULE}")));
        let rejected = resolve(brokered("proxy.response").detail("status", "401"));
        let mut window = AlertWindow::new(Utc::now());
        let mut requests = Vec::new();
        for (event, threshold) in [
            (&refused, DENIED_THRESHOLD),
            (&rejected, REJECTED_THRESHOLD),
        ] {
            for _ in 0..threshold {
                for action in window.count(event) {
                    let AlertAction::Fire(fire) = action else {
                        panic!("unexpected {action:?}");
                    };
                    requests.push(fire.request());
                }
            }
        }
        // The access log rows keep the sandbox's project either way.
        assert_eq!(
            (refused.project_id, rejected.project_id),
            (Some(7), Some(7))
        );
        requests
    };

    let linked = raised(true);
    assert_eq!(linked.len(), 2);
    assert!(
        linked.iter().all(|request| request.project_id.is_none()),
        "only an administrator can read them: {linked:?}"
    );
    let shared = raised(false);
    assert_eq!(shared.len(), 2);
    assert!(
        shared.iter().all(|request| request.project_id == Some(7)),
        "a vault linked to the project alarms the project: {shared:?}"
    );
}

#[tokio::test]
async fn a_grant_through_a_vault_linked_to_its_sandbox_is_resolved_as_such() {
    let Some(mut test) = database().await else {
        return;
    };
    let db = test.connection_arc();
    // `seed` links the vault to sandbox 42 itself.
    seed(db.as_ref()).await;
    db.execute_unprepared(
        "INSERT INTO sandbox_service_grants(id,service_id,sandbox_id,service_version,policy_snapshot,created_by,expires_at) \
         VALUES('grant_unsessioned','svc_model',42,1,'{}',9701,now()+interval '60 seconds')",
    )
    .await
    .unwrap();
    let grants = GrantCache::default()
        .resolve(
            db.as_ref(),
            [grant_of_rule(), "grant_unsessioned".to_owned()],
        )
        .await
        .unwrap();
    assert!(grants[&grant_of_rule()].sandbox_link);
    assert!(
        !grants["grant_unsessioned"].sandbox_link,
        "a grant held by no session came through no vault link"
    );
    test.cleanup().await;
}

/// A scoped view reads its gap rows through their partial index, and its
/// own rows through the scope's index, never by scanning the history.
#[tokio::test]
async fn scoped_access_log_views_read_through_indexes() {
    use sea_orm::TransactionTrait;
    let Some(mut test) = database().await else {
        return;
    };
    let db = test.connection_arc();
    seed(db.as_ref()).await;
    let (mut writer, dropped, _alarms) = writer(db.clone());
    let mut events: Vec<AccessEvent> = (0..50)
        .map(|_| AccessEvent::from_audit(&brokered("proxy.inject")))
        .collect();
    writer.flush(&mut events).await;
    dropped.add_for_tests(3);
    writer.flush(&mut Vec::new()).await;

    let service = AccessLogService::new(db.clone());
    for query in [
        VaultAccessEventQuery {
            sandbox_id: Some("sbx_log".into()),
            ..Default::default()
        },
        VaultAccessEventQuery {
            vault_id: Some("vault_1".into()),
            outcome: Some("success".into()),
            ..Default::default()
        },
        VaultAccessEventQuery {
            consumer_id: Some("consumer_sandbox_42".into()),
            ..Default::default()
        },
    ] {
        let listed = service.list(query.clone()).await.unwrap();
        let gaps = listed
            .items
            .iter()
            .filter(|item| item.action == DROPPED_ACTION)
            .count();
        if query.outcome.is_none() {
            assert_eq!((listed.total, gaps), (51, 1), "{query:?}");
        } else {
            assert_eq!((listed.total, gaps), (50, 0), "{query:?}");
        }

        let (events, values) = super::query::events_sql(&query);
        let txn = db.begin().await.unwrap();
        txn.execute_unprepared("SET LOCAL enable_seqscan = off")
            .await
            .unwrap();
        let plan: Vec<String> = txn
            .query_all(sea_orm::Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                format!("EXPLAIN SELECT e.at FROM {events} ORDER BY e.at DESC LIMIT 20"),
                values,
            ))
            .await
            .unwrap()
            .iter()
            .map(|row| row.try_get_by_index::<String>(0).unwrap())
            .collect();
        let plan = plan.join("\n");
        assert!(!plan.contains("Seq Scan"), "{query:?}\n{plan}");
        if query.outcome.is_none() {
            assert!(plan.contains("gaps_at"), "{query:?}\n{plan}");
        }
        txn.rollback().await.unwrap();
    }
    test.cleanup().await;
}

#[tokio::test]
async fn a_failed_grant_lookup_still_resolves_the_grants_already_cached() {
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![grant_row()]])
            .append_query_errors([sea_orm::DbErr::Custom("database unavailable".into())])
            .append_exec_results([inserted(1), inserted(REJECTED_THRESHOLD as u64 + 1)])
            .into_connection(),
    );
    let (mut writer, _, mut alarm_rx) = writer(db);
    // The grant is looked up, and cached.
    writer
        .flush(&mut vec![AccessEvent::from_audit(&brokered(
            "proxy.inject",
        ))])
        .await;

    // The next lookup fails: the cached grant still resolves its
    // rejections, and only the one of a grant never looked up waits.
    let mut batch = rejections(Utc::now());
    let other = Uuid::new_v4();
    batch.push(AccessEvent::from_audit(
        &brokered("proxy.response")
            .target(format!("rule:{other}"))
            .detail("status", "401"),
    ));
    writer.flush(&mut batch).await;
    let Ok(AlertAction::Fire(fire)) = alarm_rx.try_recv() else {
        panic!("the cached grant's rejections raise their alarm");
    };
    assert_eq!(fire.subject, "svc_model");
    assert_eq!(writer.unresolved_rejections.events.len(), 1);
    assert_eq!(
        writer.unresolved_rejections.events[0].grant_id,
        event::grant_id_of_target(&format!("rule:{other}"))
    );
}

/// Raises that never finish, counting how many are in flight at once.
#[derive(Default)]
struct PilingAlarms {
    started: std::sync::atomic::AtomicUsize,
    in_flight: Arc<std::sync::atomic::AtomicUsize>,
    peak: std::sync::atomic::AtomicUsize,
}

struct InFlight(Arc<std::sync::atomic::AtomicUsize>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl AlarmSink for PilingAlarms {
    async fn fire(&self, _: FireAlarmRequest) -> Result<Option<i32>, AlarmError> {
        use std::sync::atomic::Ordering::SeqCst;
        self.started.fetch_add(1, SeqCst);
        let now = self.in_flight.fetch_add(1, SeqCst) + 1;
        self.peak.fetch_max(now, SeqCst);
        let _in_flight = InFlight(Arc::clone(&self.in_flight));
        std::future::pending().await
    }
    async fn resolve(
        &self,
        _: Option<i32>,
        _: AlarmType,
        _: chrono::DateTime<Utc>,
    ) -> Result<Vec<i32>, AlarmError> {
        Ok(Vec::new())
    }
    async fn open_projects(&self, _: AlarmType, _: u64) -> Result<Vec<Option<i32>>, AlarmError> {
        Ok(Vec::new())
    }
    async fn close(&self, _: i32, _: Option<i32>) -> Result<(), AlarmError> {
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn hung_alarm_changes_are_capped_and_given_up_after_a_deadline() {
    use super::writer::{ALARM_WORK_DEADLINE, MAX_ALARM_CHANGES};
    use std::sync::atomic::Ordering::SeqCst;
    let alarms = Arc::new(PilingAlarms::default());
    let changes = MAX_ALARM_CHANGES * 2 + 1;
    let (tx, rx) = mpsc::channel(changes);
    for project in 0..changes {
        tx.send(fire(VaultAlarm::AccessDenied, Some(project as i32)))
            .await
            .unwrap();
    }
    drop(tx);
    let loop_task = tokio::spawn(run_alarms(rx, alarms.clone(), mock_db(), Arc::default()));

    tokio::time::sleep(ALARM_WORK_DEADLINE / 2).await;
    assert_eq!(
        alarms.started.load(SeqCst),
        MAX_ALARM_CHANGES,
        "the rest wait"
    );
    assert_eq!(alarms.in_flight.load(SeqCst), MAX_ALARM_CHANGES);

    // Each round is given up at the deadline, making room for the next.
    tokio::time::sleep(ALARM_WORK_DEADLINE * 3).await;
    assert_eq!(alarms.started.load(SeqCst), changes);
    assert_eq!(alarms.in_flight.load(SeqCst), 0, "none left hanging");
    assert_eq!(alarms.peak.load(SeqCst), MAX_ALARM_CHANGES);
    loop_task.await.unwrap();
}

/// Most refusals name no grant (no rule matched, a grant expired or was
/// removed), so whether the sandbox has a vault linked to it directly is
/// looked up by sandbox. Then every refusal of it, with or without a grant,
/// counts toward one system alarm.
#[tokio::test]
async fn refusals_of_a_sandbox_with_its_own_vault_raise_a_system_alarm() {
    let raised = |links: Result<Vec<_>, ()>, with_grant: bool| async move {
        let mut db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres);
        if with_grant {
            db = db.append_query_results([vec![grant_row()]]);
        }
        db = match links {
            Ok(rows) => db.append_query_results([rows]),
            Err(()) => {
                db.append_query_errors([sea_orm::DbErr::Custom("database unavailable".into())])
            }
        };
        let db = Arc::new(
            db.append_exec_results([inserted(DENIED_THRESHOLD as u64)])
                .into_connection(),
        );
        let (mut writer, _, mut alarm_rx) = writer(db);
        // Half name the grant they were refused under, half name none.
        let mut batch: Vec<AccessEvent> = (0..DENIED_THRESHOLD)
            .map(|n| {
                let refused = proxy_event("proxy.deny", AuditOutcome::Denied);
                let refused = if with_grant && n % 2 == 0 {
                    refused.target(format!("rule:{RULE}"))
                } else {
                    refused
                };
                AccessEvent::from_audit(&refused)
            })
            .collect();
        writer.flush(&mut batch).await;
        let Ok(AlertAction::Fire(fire)) = alarm_rx.try_recv() else {
            panic!("all {DENIED_THRESHOLD} refusals count toward one alarm");
        };
        assert!(alarm_rx.try_recv().is_err());
        fire.request().project_id
    };

    assert_eq!(
        raised(Ok(linked_sandbox(42)), false).await,
        None,
        "refusals naming no grant, from a sandbox with its own vault"
    );
    assert_eq!(raised(Ok(linked_sandbox(42)), true).await, None);
    assert_eq!(
        raised(Err(()), false).await,
        None,
        "links unknown: only an administrator sees the alarm"
    );
    assert_eq!(
        raised(Ok(no_rows()), false).await,
        Some(7),
        "a sandbox whose vaults are linked to its project alarms the project"
    );
}

#[tokio::test]
async fn a_sandbox_with_a_live_vault_link_of_its_own_is_found() {
    let Some(mut test) = database().await else {
        return;
    };
    let db = test.connection_arc();
    // `seed` links the vault to sandbox 42, not 43.
    seed(db.as_ref()).await;
    let linked = super::resolve::sandboxes_with_own_vault(db.as_ref(), vec![42, 43])
        .await
        .unwrap();
    assert_eq!(linked, std::collections::HashSet::from([42]));
    db.execute_unprepared("UPDATE access_vault_links SET revoked_at = now() WHERE id = 'link_1'")
        .await
        .unwrap();
    let linked = super::resolve::sandboxes_with_own_vault(db.as_ref(), vec![42, 43])
        .await
        .unwrap();
    assert!(linked.is_empty(), "a revoked link no longer counts");
    test.cleanup().await;
}
