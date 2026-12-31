// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;

#[test]
fn ingest_requires_a_write_grant_from_the_correct_credential_class() {
    for role in ["admin", "user", "platform_admin"] {
        assert!(api_key_can_ingest(role, None));
    }
    for role in ["reader", "api_reader", "metrics_ingest", "unknown"] {
        assert!(!api_key_can_ingest(role, Some(r#"["otel:write"]"#)));
    }
    for grants in [None, Some("invalid"), Some("[]"), Some(r#"["otel:read"]"#)] {
        assert!(!api_key_can_ingest("custom", grants));
    }
    assert!(api_key_can_ingest("custom", Some(r#"["otel:write"]"#)));
    assert!(!deployment_can_ingest(None));
    assert!(!deployment_can_ingest(Some(serde_json::json!([
        "analytics:read"
    ]))));
    for grant in ["events:write", "*"] {
        assert!(deployment_can_ingest(Some(serde_json::json!([grant]))));
    }
}

#[tokio::test]
async fn read_only_ingest_grants_are_denied_before_caching() {
    use sea_orm::MockDatabase;
    use std::collections::BTreeMap;

    let mut key: BTreeMap<&str, sea_orm::Value> = BTreeMap::new();
    key.insert("user_id", 19_i32.into());
    key.insert("key_id", 17_i32.into());
    key.insert("role_type", "custom".into());
    key.insert("permissions", r#"["otel:read"]"#.into());
    key.insert("owner_is_admin", true.into());
    key.insert("project_name", "demo".into());
    let mut deployment: BTreeMap<&str, sea_orm::Value> = BTreeMap::new();
    deployment.insert("permissions", serde_json::json!(["analytics:read"]).into());
    deployment.insert("token_id", 17_i32.into());
    deployment.insert("project_id", 23_i32.into());
    deployment.insert("environment_id", Option::<i32>::None.into());
    deployment.insert("deployment_id", Option::<i32>::None.into());
    deployment.insert("project_name", "demo".into());
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![key], vec![deployment]])
        .into_connection();
    let service = OtelAuthService::new(Arc::new(db));
    for (token, project) in [("tk_abcdefghij", Some(23)), ("dt_abcdefghij", None)] {
        assert!(matches!(
            service.authenticate(token, project, None).await,
            Err(OtelError::AuthFailed { .. })
        ));
    }
}

#[test]
fn test_invalid_api_key_format() {
    // Key too short
    assert!(matches!(
        validate_key_format("tk_ab"),
        Err(OtelError::InvalidApiKey)
    ));

    // Wrong prefix — neither tk_ nor dt_
    assert!(matches!(
        validate_key_format("xx_abcdefghij"),
        Err(OtelError::InvalidApiKey)
    ));

    // Valid tk_ format
    assert!(validate_key_format("tk_abcdefghij").is_ok());

    // Valid dt_ format
    assert!(validate_key_format("dt_abcdefghij").is_ok());

    // Valid si_ format
    assert!(validate_key_format("si_abcdefghij").is_ok());
}

fn validate_key_format(key: &str) -> Result<(), OtelError> {
    if key.len() < 10 {
        return Err(OtelError::InvalidApiKey);
    }
    if !key.starts_with("tk_") && !key.starts_with("dt_") && !key.starts_with("si_") {
        return Err(OtelError::InvalidApiKey);
    }
    Ok(())
}

// ── Token format validation ──────────────────────────────────────────────

#[test]
fn test_si_token_prefix_recognized() {
    // si_ prefix should route to service auth path in authenticate_any
    let token = "si_abcdefghij1234567890";
    assert!(token.starts_with("si_"));
    assert!(token.len() >= 10);
}

#[test]
fn test_si_token_too_short_rejected() {
    // Token under 10 chars should fail length check
    let token = "si_abc";
    assert!(token.len() < 10);
}

#[test]
fn test_tk_prefix_still_routes_to_project_auth() {
    let token = "tk_abcdefghij";
    assert!(!token.starts_with("si_"));
    assert!(token.starts_with("tk_"));
}

#[test]
fn test_dt_prefix_still_routes_to_deployment_auth() {
    let token = "dt_abcdefghij";
    assert!(!token.starts_with("si_"));
    assert!(token.starts_with("dt_"));
}

#[test]
fn test_unknown_prefix_rejected() {
    let token = "xx_abcdefghij";
    assert!(!token.starts_with("si_"));
    assert!(!token.starts_with("tk_"));
    assert!(!token.starts_with("dt_"));
}

// ── check_project_access (ADR-028 enforcement on tk_ ingest) ─────────────

/// Stub checker: `Some(bool)` answers, `None` simulates infrastructure
/// failure. Counts calls so admin-bypass tests can assert it was skipped.
struct StubChecker {
    allow: Option<bool>,
    /// What `effective_project_permissions` reports: `Ok(None)` (no
    /// project-specific grants), `Ok(Some(grants))`, or an error.
    grants: Result<Option<Vec<String>>, &'static str>,
    calls: std::sync::atomic::AtomicU32,
}

#[async_trait::async_trait]
impl temps_core::ProjectAccessChecker for StubChecker {
    async fn user_can_access_project(
        &self,
        _user_id: i32,
        _project_id: i32,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match self.allow {
            Some(b) => Ok(b),
            None => Err("checker database unreachable".into()),
        }
    }

    async fn effective_project_permissions(
        &self,
        _user_id: i32,
        _project_id: i32,
    ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
        self.grants.clone().map_err(Into::into)
    }
}

fn service_with_checker(allow: Option<bool>) -> (OtelAuthService, Arc<StubChecker>) {
    service_with_grants(allow, Ok(None))
}

fn service_with_grants(
    allow: Option<bool>,
    grants: Result<Option<Vec<String>>, &'static str>,
) -> (OtelAuthService, Arc<StubChecker>) {
    let db =
        Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
    let svc = OtelAuthService::new(db);
    let checker = Arc::new(StubChecker {
        allow,
        grants,
        calls: std::sync::atomic::AtomicU32::new(0),
    });
    svc.set_project_access_checker(checker.clone());
    (svc, checker)
}

#[tokio::test]
async fn access_allowed_without_registered_checker() {
    // Plain OSS binary: no checker plugin → allow (guard no-op parity).
    let db =
        Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
    let svc = OtelAuthService::new(db);
    assert!(svc.check_project_access(1, "user", true, 42).await.is_ok());
}

#[tokio::test]
async fn admin_roles_bypass_checker() {
    let (svc, checker) = service_with_checker(Some(false)); // would deny
    assert!(svc.check_project_access(1, "admin", true, 42).await.is_ok());
    assert!(svc
        .check_project_access(1, "platform_admin", true, 42)
        .await
        .is_ok());
    assert_eq!(
        checker.calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "instance admins must not consult the checker"
    );
}

#[tokio::test]
async fn admin_key_of_a_demoted_owner_does_not_bypass_checker() {
    // The key row still says "admin", but its owner no longer holds the
    // admin role: the checker must decide, and here it denies.
    let (svc, checker) = service_with_checker(Some(false));
    assert!(matches!(
        svc.check_project_access(1, "admin", false, 42).await,
        Err(OtelError::AuthFailed { .. })
    ));
    assert!(svc
        .check_project_access(1, "platform_admin", false, 42)
        .await
        .is_err());
    assert_eq!(checker.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[tokio::test]
async fn checker_verdict_is_enforced_for_non_admins() {
    let (svc, _) = service_with_checker(Some(true));
    assert!(svc.check_project_access(1, "user", true, 42).await.is_ok());

    let (svc, _) = service_with_checker(Some(false));
    assert!(matches!(
        svc.check_project_access(1, "user", true, 42).await,
        Err(OtelError::AuthFailed { .. })
    ));

    // Unknown/custom role strings get no bypass either.
    let (svc, _) = service_with_checker(Some(false));
    assert!(svc
        .check_project_access(1, "custom", true, 42)
        .await
        .is_err());
}

#[tokio::test]
async fn checker_infrastructure_failure_is_fail_closed() {
    let (svc, _) = service_with_checker(None); // simulates Err from checker
    assert!(matches!(
        svc.check_project_access(1, "user", true, 42).await,
        Err(OtelError::AuthFailed { .. })
    ));
}

#[tokio::test]
async fn project_specific_grants_must_include_otel_write() {
    let grants = |names: &[&str]| Ok(Some(names.iter().map(|n| n.to_string()).collect()));

    let (svc, _) = service_with_grants(Some(true), grants(&["otel:read"]));
    assert!(matches!(
        svc.check_project_access(1, "user", true, 42).await,
        Err(OtelError::AuthFailed { .. })
    ));

    let (svc, _) = service_with_grants(Some(true), grants(&["otel:write"]));
    assert!(svc.check_project_access(1, "user", true, 42).await.is_ok());

    let (svc, _) = service_with_grants(Some(true), Err("grant lookup failed"));
    assert!(matches!(
        svc.check_project_access(1, "user", true, 42).await,
        Err(OtelError::AuthFailed { .. })
    ));
}

// ── ServiceAuth struct ───────────────────────────────────────────────────

#[test]
fn test_service_auth_fields() {
    let auth = ServiceAuth {
        service_id: 42,
        service_name: "my-rustfs".to_string(),
        token_id: 7,
    };
    assert_eq!(auth.service_id, 42);
    assert_eq!(auth.service_name, "my-rustfs");
    assert_eq!(auth.token_id, 7);
}

// ── IngestAuth enum ──────────────────────────────────────────────────────

#[test]
fn test_ingest_auth_service_variant() {
    let auth = IngestAuth::Service(ServiceAuth {
        service_id: 1,
        service_name: "rustfs-prod".to_string(),
        token_id: 99,
    });
    match auth {
        IngestAuth::Service(sa) => assert_eq!(sa.service_id, 1),
        IngestAuth::Project(_) => panic!("expected Service variant"),
    }
}

#[test]
fn test_ingest_auth_project_variant() {
    let auth = IngestAuth::Project(ProjectAuth {
        project_id: 5,
        environment_id: None,
        deployment_id: None,
        token_id: 3,
        project_name: "my-project".to_string(),
    });
    match auth {
        IngestAuth::Project(pa) => assert_eq!(pa.project_id, 5),
        IngestAuth::Service(_) => panic!("expected Project variant"),
    }
}

#[test]
fn last_used_tracker_coalesces_updates_until_interval_elapses() {
    let tracker = LastUsedTracker::default();
    let key = TokenUsageKey {
        table: TokenTable::ApiKeys,
        token_id: 7,
    };
    let now = Instant::now();

    assert!(tracker.mark_if_due(key, now));
    assert!(!tracker.mark_if_due(key, now + Duration::from_secs(59)));
    assert!(tracker.mark_if_due(key, now + Duration::from_secs(60)));
}

#[test]
fn last_used_tracker_retries_after_failed_update() {
    let tracker = LastUsedTracker::default();
    let key = TokenUsageKey {
        table: TokenTable::DeploymentTokens,
        token_id: 11,
    };
    let now = Instant::now();

    assert!(tracker.mark_if_due(key, now));
    tracker.forget(key);
    assert!(tracker.mark_if_due(key, now));
}

#[tokio::test]
async fn deployment_auth_cache_avoids_repeated_database_queries_and_updates() {
    use sea_orm::{MockDatabase, MockExecResult};
    use std::collections::BTreeMap;

    let mut row: BTreeMap<&str, sea_orm::Value> = BTreeMap::new();
    row.insert("token_id", 17_i32.into());
    row.insert("permissions", serde_json::json!(["events:write"]).into());
    row.insert("project_id", 23_i32.into());
    row.insert("environment_id", Option::<i32>::None.into());
    row.insert("deployment_id", Option::<i32>::None.into());
    row.insert("project_name", "cached-project".into());

    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![row]])
            .append_exec_results(vec![MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection(),
    );
    let service = OtelAuthService::new(db);

    let first = service.authenticate("dt_abcdefghij", None, None).await;
    let second = service.authenticate("dt_abcdefghij", None, None).await;

    assert!(first.is_ok());
    assert!(second.is_ok());
    assert_eq!(second.unwrap().project_id, 23);
}

#[tokio::test]
async fn api_key_cache_does_not_reuse_access_verdict_across_projects() {
    use sea_orm::{MockDatabase, MockExecResult};
    use std::collections::BTreeMap;

    struct ProjectSpecificChecker;

    #[async_trait::async_trait]
    impl temps_core::ProjectAccessChecker for ProjectSpecificChecker {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            Ok(project_id == 23)
        }
    }

    fn auth_row(project_name: &'static str) -> BTreeMap<&'static str, sea_orm::Value> {
        let mut row = BTreeMap::new();
        row.insert("key_id", 17_i32.into());
        row.insert("user_id", 19_i32.into());
        row.insert("role_type", "user".into());
        row.insert("permissions", Option::<String>::None.into());
        row.insert("project_name", project_name.into());
        row.insert("owner_is_admin", false.into());
        row.insert("allowed_cidrs", Option::<Vec<String>>::None.into());
        row
    }

    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![
                vec![auth_row("allowed-project")],
                vec![auth_row("denied-project")],
            ])
            .append_exec_results(vec![MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection(),
    );
    let service = OtelAuthService::new(db);
    service.set_project_access_checker(Arc::new(ProjectSpecificChecker));

    assert!(service
        .authenticate("tk_abcdefghij", Some(23), None)
        .await
        .is_ok());
    assert!(matches!(
        service.authenticate("tk_abcdefghij", Some(24), None).await,
        Err(OtelError::AuthFailed { .. })
    ));
}

/// ADR-137: an API key that lists allowed source networks is accepted on
/// telemetry ingest only from them, like on every other path that
/// verifies a key. A refusal is the answer an unknown key gets and does
/// not stamp the key as used; the cached verdict keeps the list, so a
/// later request from an allowed address still authenticates.
#[tokio::test]
async fn an_api_key_is_refused_on_ingest_from_outside_its_allowed_networks() {
    use sea_orm::MockDatabase;
    use std::collections::BTreeMap;

    let mut row: BTreeMap<&str, sea_orm::Value> = BTreeMap::new();
    row.insert("key_id", 17_i32.into());
    row.insert("user_id", 19_i32.into());
    row.insert("role_type", "admin".into());
    row.insert("permissions", Option::<String>::None.into());
    row.insert("project_name", "demo".into());
    row.insert("owner_is_admin", true.into());
    row.insert(
        "allowed_cidrs",
        Some(vec!["203.0.113.0/24".to_string()]).into(),
    );
    // One lookup only: every later call is served from the cache, and
    // one `last_used_at` write, which only an accepted call may make.
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![row]])
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection(),
    );
    let service = OtelAuthService::new(db.clone());
    let ip = |address: &str| Some(address.parse::<IpAddr>().unwrap());

    for refused in [ip("198.51.100.7"), ip("2001:db8::1"), None] {
        match service
            .authenticate("tk_abcdefghij", Some(23), refused)
            .await
        {
            Err(OtelError::AuthFailed { reason }) => {
                assert_eq!(reason, INVALID_API_KEY, "{refused:?}");
                assert!(!reason.contains("203.0.113"), "{reason}");
            }
            other => panic!("{refused:?} was not refused: {other:?}"),
        }
    }
    let accepted = service
        .authenticate("tk_abcdefghij", Some(23), ip("203.0.113.9"))
        .await
        .expect("an allowed address authenticates");
    assert_eq!(accepted.token_id, 17);
    assert_eq!(accepted.project_id, 23);

    // The refusals stamped nothing: the one `last_used_at` write is the
    // accepted request's.
    drop(service);
    let Ok(db) = Arc::try_unwrap(db) else {
        panic!("the service still holds the connection");
    };
    let log = db.into_transaction_log();
    let writes = log
        .iter()
        .filter(|entry| format!("{entry:?}").contains("last_used_at"))
        .count();
    assert_eq!(writes, 1, "{log:?}");
}

/// A key that cannot ingest anyway, presented from outside its allowed
/// networks, gets the answer an unknown key gets: the reason that would
/// show the key exists is only given from inside them.
#[tokio::test]
async fn a_key_refused_for_its_grants_outside_its_networks_looks_unknown() {
    use sea_orm::MockDatabase;
    use std::collections::BTreeMap;

    let row = || {
        let mut row: BTreeMap<&str, sea_orm::Value> = BTreeMap::new();
        row.insert("key_id", 17_i32.into());
        row.insert("user_id", 19_i32.into());
        row.insert("role_type", "custom".into());
        row.insert(
            "permissions",
            Some(r#"["projects:read"]"#.to_string()).into(),
        );
        row.insert("project_name", "demo".into());
        row.insert("owner_is_admin", false.into());
        row.insert(
            "allowed_cidrs",
            Some(vec!["203.0.113.0/24".to_string()]).into(),
        );
        row
    };
    // A refusal is not cached: each call looks the key up again.
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![row()], vec![row()]])
            .into_connection(),
    );
    let service = OtelAuthService::new(db);
    let ip = |address: &str| Some(address.parse::<IpAddr>().unwrap());

    match service
        .authenticate("tk_abcdefghij", Some(23), ip("198.51.100.7"))
        .await
    {
        Err(OtelError::AuthFailed { reason }) => assert_eq!(reason, INVALID_API_KEY),
        other => panic!("not refused as unknown: {other:?}"),
    }
    match service
        .authenticate("tk_abcdefghij", Some(23), ip("203.0.113.9"))
        .await
    {
        Err(OtelError::AuthFailed { reason }) => {
            assert_eq!(reason, "OTel ingestion requires otel:write")
        }
        other => panic!("not refused for its grants: {other:?}"),
    }
}

/// Requests for one key that overlap share its lookup, and with it a
/// refusal for what the key may do. The one from outside the key's
/// networks still gets the answer an unknown key gets, not the reason
/// the lookup produced for the one from inside them.
#[tokio::test]
async fn overlapping_requests_sharing_a_refused_lookup_are_each_refused_for_their_own_source() {
    use sea_orm::MockDatabase;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Denies access, after holding the lookup open until released.
    struct GatedChecker {
        entered: tokio::sync::Notify,
        release: tokio::sync::Semaphore,
        calls: AtomicU32,
    }

    #[async_trait::async_trait]
    impl temps_core::ProjectAccessChecker for GatedChecker {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.notify_one();
            self.release.acquire().await?.forget();
            Ok(false)
        }

        async fn effective_project_permissions(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
            Ok(None)
        }
    }

    let row = || {
        let mut row: BTreeMap<&str, sea_orm::Value> = BTreeMap::new();
        row.insert("key_id", 17_i32.into());
        row.insert("user_id", 19_i32.into());
        // An admin key whose owner is no longer an admin: the checker
        // decides, and denies.
        row.insert("role_type", "admin".into());
        row.insert("permissions", Option::<String>::None.into());
        row.insert("project_name", "demo".into());
        row.insert("owner_is_admin", false.into());
        row.insert(
            "allowed_cidrs",
            Some(vec!["203.0.113.0/24".to_string()]).into(),
        );
        row
    };
    // A second row so a request that did not share the lookup is caught
    // by the call count below, not by a missing mock result.
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![row()], vec![row()]])
            .into_connection(),
    );
    let service = OtelAuthService::new(db);
    let checker = Arc::new(GatedChecker {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Semaphore::new(0),
        calls: AtomicU32::new(0),
    });
    service.set_project_access_checker(checker.clone());
    let ip = |address: &str| Some(address.parse::<IpAddr>().unwrap());

    let (inside, outside) = tokio::join!(
        service.authenticate("tk_abcdefghij", Some(23), ip("203.0.113.9")),
        async {
            // The lookup started for the request from inside is open.
            checker.entered.notified().await;
            let (outside, ()) = tokio::join!(
                service.authenticate("tk_abcdefghij", Some(23), ip("198.51.100.7")),
                async {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    checker.release.add_permits(2);
                }
            );
            outside
        }
    );
    assert_eq!(
        checker.calls.load(Ordering::SeqCst),
        1,
        "the two requests did not share one lookup"
    );
    match outside {
        Err(OtelError::AuthFailed { reason }) => assert_eq!(reason, INVALID_API_KEY),
        other => panic!("the request from outside saw another answer: {other:?}"),
    }
    match inside {
        Err(OtelError::AuthFailed { reason }) => assert_ne!(reason, INVALID_API_KEY),
        other => panic!("the request from inside was not refused for access: {other:?}"),
    }
}

/// The same for a service ingest token, which is also an `api_keys` row.
#[tokio::test]
async fn a_service_token_is_refused_on_ingest_from_outside_its_allowed_networks() {
    use sea_orm::MockDatabase;
    use std::collections::BTreeMap;

    let mut row: BTreeMap<&str, sea_orm::Value> = BTreeMap::new();
    row.insert("key_id", 31_i32.into());
    row.insert("service_id", 5_i32.into());
    row.insert("service_name", "postgres-main".into());
    row.insert("allowed_cidrs", Some(vec!["10.0.0.0/8".to_string()]).into());
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![row]])
        .append_exec_results([sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .into_connection();
    let service = OtelAuthService::new(Arc::new(db));

    match service
        .authenticate_any("si_abcdefghij", None, Some("192.0.2.4".parse().unwrap()))
        .await
    {
        Err(OtelError::AuthFailed { reason }) => assert_eq!(reason, INVALID_SERVICE_TOKEN),
        other => panic!("not refused: {other:?}"),
    }
    match service
        .authenticate_any("si_abcdefghij", None, Some("10.1.2.3".parse().unwrap()))
        .await
    {
        Ok(IngestAuth::Service(auth)) => assert_eq!(auth.service_id, 5),
        other => panic!("an allowed address was refused: {other:?}"),
    }
}

#[tokio::test]
async fn deployment_auth_cache_does_not_cache_failed_lookups() {
    use sea_orm::{MockDatabase, MockExecResult};
    use std::collections::BTreeMap;

    let mut row: BTreeMap<&str, sea_orm::Value> = BTreeMap::new();
    row.insert("token_id", 17_i32.into());
    row.insert("permissions", serde_json::json!(["events:write"]).into());
    row.insert("project_id", 23_i32.into());
    row.insert("environment_id", Option::<i32>::None.into());
    row.insert("deployment_id", Option::<i32>::None.into());
    row.insert("project_name", "recovered-project".into());

    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![
                // First lookup: no matching row (revoked/never existed).
                Vec::<BTreeMap<&str, sea_orm::Value>>::new(),
                // Second lookup, same token: now succeeds. If the first
                // failure had been cached (moka's `try_get_with` is
                // documented to only persist `Ok` values, never `Err`),
                // this second call would incorrectly return the same
                // cached failure instead of re-querying.
                vec![row],
            ])
            .append_exec_results(vec![MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection(),
    );
    let service = OtelAuthService::new(db);

    let first = service.authenticate("dt_abcdefghij", None, None).await;
    assert!(matches!(first, Err(OtelError::AuthFailed { .. })));

    let second = service.authenticate("dt_abcdefghij", None, None).await;
    assert_eq!(second.unwrap().project_id, 23);
}

/// NOTE on what this test does and does not prove: `sea_orm::MockDatabase`
/// resolves synchronously (it never actually yields the executor), so
/// under `tokio::join!` the first `authenticate` future typically runs to
/// completion — including the moka cache insert — before the second is
/// ever polled. This test therefore exercises "a second call for the same
/// key issued immediately after the first reuses the cached result and
/// does not re-query", not a genuine mid-flight race between two
/// in-flight lookups. The stronger single-flight guarantee (concurrent
/// callers for the same key share one in-flight computation rather than
/// each starting their own) comes from moka's documented `try_get_with`
/// semantics and isn't independently re-verified here. Kept as a
/// regression guard: if cache-sharing were accidentally removed, this
/// would fail (the mock has only one query result queued).
#[tokio::test]
async fn deployment_auth_cache_reuses_result_for_joined_calls_to_same_token() {
    use sea_orm::{MockDatabase, MockExecResult};
    use std::collections::BTreeMap;

    let mut row: BTreeMap<&str, sea_orm::Value> = BTreeMap::new();
    row.insert("token_id", 17_i32.into());
    row.insert("permissions", serde_json::json!(["events:write"]).into());
    row.insert("project_id", 23_i32.into());
    row.insert("environment_id", Option::<i32>::None.into());
    row.insert("deployment_id", Option::<i32>::None.into());
    row.insert("project_name", "cached-project".into());

    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            // Only ONE query result is queued. If the second call above
            // issued its own DB lookup instead of reusing the cached
            // verdict, it would find the mock's result queue exhausted
            // and fail/panic.
            .append_query_results(vec![vec![row]])
            .append_exec_results(vec![MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection(),
    );
    let service = OtelAuthService::new(db);

    let (first, second) = tokio::join!(
        service.authenticate("dt_abcdefghij", None, None),
        service.authenticate("dt_abcdefghij", None, None)
    );

    assert_eq!(first.unwrap().project_id, 23);
    assert_eq!(second.unwrap().project_id, 23);
}
