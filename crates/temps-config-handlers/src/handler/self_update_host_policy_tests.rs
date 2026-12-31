// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `POST /settings/update` on a server whose host policy file denies
//! `self_update` (ADR-135), driven through the router.

use super::tests::{guard_principal, settings_test_state, NoopAuditLogger};
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use temps_host_policy::{ComposePins, HostCapability, HostPolicy, LocalHostPolicy};
use tower::ServiceExt;

/// An updater that accepts every request and counts the starts, so a test
/// can tell whether the handler reached it.
#[derive(Default)]
struct CountingUpdater {
    starts: AtomicUsize,
}

fn capability() -> temps_core::SelfUpdateCapability {
    temps_core::SelfUpdateCapability {
        can_apply: true,
        blocker: None,
        reason: None,
        manual_command: "temps upgrade".to_string(),
        current_version: "v0.0.1".to_string(),
        worker_install: temps_core::worker_install::WorkerInstall::Latest,
        channel: "stable".to_string(),
        channel_is_pinned: false,
        supervisor: temps_core::SupervisorKind::Systemd,
        restart_mode: temps_core::SelfUpdateRestartMode::Automatic,
        update_path: temps_core::SelfUpdatePath::Install,
        update_path_reason: String::new(),
        handoff_blocker: None,
        binary_path: String::new(),
        caveat: None,
        phase: temps_core::SelfUpdatePhase::Idle,
        phase_error: None,
        last_attempt: None,
        migrations_applied: None,
        migrations_total: None,
        current_migration_name: None,
    }
}

#[temps_core::async_trait::async_trait]
impl temps_core::SelfUpdater for CountingUpdater {
    fn capability(
        &self,
        _policy: &temps_core::SelfUpdatePolicy,
    ) -> temps_core::SelfUpdateCapability {
        capability()
    }

    fn start(
        &self,
        _target_version: Option<String>,
        _triggered_by_user_id: Option<i32>,
        _policy: &temps_core::SelfUpdatePolicy,
    ) -> Result<temps_core::StartedSelfUpdate, temps_core::SelfUpdateError> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        Ok(temps_core::StartedSelfUpdate {
            current_version: "v0.0.1".to_string(),
            estimated_restart_secs: 10,
            restart_mode: temps_core::SelfUpdateRestartMode::Automatic,
        })
    }

    async fn check_now(
        &self,
        _channel: Option<String>,
    ) -> Result<temps_core::ReleaseCheckResult, String> {
        Err("not used".to_string())
    }

    fn available_update(&self) -> Option<temps_core::AvailableUpdate> {
        None
    }
}

fn router(updater: Arc<CountingUpdater>, host_policy: LocalHostPolicy) -> Router {
    let db =
        Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
    let mut state = Arc::try_unwrap(settings_test_state(db, Arc::new(NoopAuditLogger)))
        .ok()
        .expect("a fresh state has one owner");
    state.self_updater = Some(ConsoleSelfUpdater {
        updater,
        host_policy,
    });
    configure_routes().with_state(Arc::new(state))
}

async fn start(
    router: Router,
    auth: Option<temps_auth::AuthContext>,
) -> (StatusCode, serde_json::Value) {
    let mut request = axum::http::Request::builder()
        .method("POST")
        .uri("/settings/update")
        .header(header::CONTENT_TYPE, "application/json")
        .extension(RequestMetadata {
            ip_address: "127.0.0.1".to_string(),
            user_agent: "test".to_string(),
            headers: Default::default(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "http://localhost".to_string(),
            scheme: "http".to_string(),
            host: "localhost".to_string(),
            is_secure: false,
        })
        .body(axum::body::Body::from("{}"))
        .unwrap();
    if let Some(auth) = auth {
        request.extensions_mut().insert(auth);
    }
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

fn denying_self_update() -> LocalHostPolicy {
    LocalHostPolicy::control_plane(Arc::new(HostPolicy::from_denials(
        [HostCapability::SelfUpdate],
        ComposePins::default(),
    )))
}

#[tokio::test]
async fn an_update_starts_when_no_host_policy_denies_it() {
    let updater = Arc::new(CountingUpdater::default());
    let (status, body) = start(
        router(updater.clone(), LocalHostPolicy::unrestricted()),
        Some(guard_principal(temps_auth::Role::Admin)),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(updater.starts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_host_policy_that_denies_self_update_is_a_typed_403_and_the_updater_is_not_called() {
    let updater = Arc::new(CountingUpdater::default());
    let (status, body) = start(
        router(updater.clone(), denying_self_update()),
        Some(guard_principal(temps_auth::Role::Admin)),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "host_policy_denied");
    assert_eq!(
        body["type"],
        temps_host_policy::HOST_POLICY_DENIED_PROBLEM_TYPE
    );
    assert_eq!(body["capability"], "self_update");
    assert_eq!(body["node"], "control-plane");
    assert_eq!(updater.starts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_permission_checks_still_come_first() {
    // No credentials: 401, whatever the host policy says.
    let (status, _) = start(router(Arc::default(), denying_self_update()), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // A reader lacks `platform:update`: the ordinary 403, not the host policy's.
    let (status, body) = start(
        router(Arc::default(), denying_self_update()),
        Some(guard_principal(temps_auth::Role::Reader)),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_ne!(body["code"], "host_policy_denied", "{body}");
}
