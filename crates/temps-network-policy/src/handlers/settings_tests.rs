// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The instance settings endpoints and the enforcement a subject reports,
//! through the router: 401, 403, success bodies and Problem shapes.

use std::collections::BTreeMap;
use std::sync::Mutex;

use axum::body::{to_bytes, Body};
use axum::http::{HeaderMap, Request};
use sea_orm::{ConnectionTrait, DatabaseBackend, MockDatabase, Statement};
use temps_authz::permissions::Role;
use temps_entities::{
    control_plane_node_settings, network_policy_settings, node_network_policy_modes, users,
};
use temps_test_utils::TestDatabase;
use tower::ServiceExt;

use super::*;

#[derive(Default)]
struct RecordingAudit {
    entries: Mutex<Vec<(String, String)>>,
}

#[async_trait::async_trait]
impl AuditLogger for RecordingAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn AuditOperation,
    ) -> temps_core::AuditResult<()> {
        if let Ok(mut entries) = self.entries.lock() {
            entries.push((operation.operation_type(), operation.serialize()?));
        }
        Ok(())
    }
}

impl RecordingAudit {
    fn entries(&self) -> Vec<(String, String)> {
        self.entries.lock().map(|e| e.clone()).unwrap_or_default()
    }
}

fn auth(role: Role) -> AuthContext {
    let now = chrono::Utc::now();
    AuthContext::new_session(
        users::Model {
            id: 7,
            name: "Policy Tester".to_string(),
            email: "policy-tester@example.test".to_string(),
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
        },
        role,
    )
}

fn metadata() -> RequestMetadata {
    RequestMetadata {
        ip_address: "127.0.0.1".to_string(),
        user_agent: "test".to_string(),
        headers: HeaderMap::new(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "http://localhost".to_string(),
        scheme: "http".to_string(),
        host: "localhost".to_string(),
        is_secure: false,
    }
}

fn state_on(
    db: Arc<sea_orm::DatabaseConnection>,
) -> (Arc<NetworkPolicyAppState>, Arc<RecordingAudit>) {
    let audit = Arc::new(RecordingAudit::default());
    let state = Arc::new(NetworkPolicyAppState {
        service: Arc::new(NetworkPolicyService::new(db)),
        audit: audit.clone(),
        project_access_checker: None,
    });
    (state, audit)
}

fn mock_state(db: MockDatabase) -> (Arc<NetworkPolicyAppState>, Arc<RecordingAudit>) {
    state_on(Arc::new(db.into_connection()))
}

/// No query is expected: a guard must answer first.
fn untouched() -> MockDatabase {
    MockDatabase::new(DatabaseBackend::Postgres)
}

fn settings_row(egress: &str, updated_by: Option<i32>) -> network_policy_settings::Model {
    network_policy_settings::Model {
        id: 0,
        default_environment_egress: egress.to_string(),
        updated_by,
        updated_at: chrono::Utc::now(),
    }
}

fn control_plane(mode: &str) -> control_plane_node_settings::Model {
    control_plane_node_settings::Model {
        id: 0,
        network_policy_mode: mode.to_string(),
        updated_at: chrono::Utc::now(),
    }
}

fn worker(id: i32, name: &str, mode: &str) -> node_network_policy_modes::Model {
    node_network_policy_modes::Model {
        id,
        name: name.to_string(),
        role: "worker".to_string(),
        status: "active".to_string(),
        network_policy_mode: mode.to_string(),
        updated_at: chrono::Utc::now(),
    }
}

/// The revision environments' rules and profiles last changed at.
fn changed_at(revision: i64) -> BTreeMap<&'static str, sea_orm::Value> {
    BTreeMap::from([("revision", revision.into())])
}

/// Node 0's last pass put the current policy in force.
async fn control_plane_applied(state: &NetworkPolicyAppState) {
    let revision = state.service.revision().await.expect("revision");
    state
        .service
        .record_applied(0, Some(revision), revision, Default::default());
}

async fn send(
    state: Arc<NetworkPolicyAppState>,
    auth_context: Option<AuthContext>,
    method: &str,
    uri: &str,
    body: Option<&str>,
) -> (StatusCode, serde_json::Value) {
    let mut app = router(state).layer(Extension(metadata()));
    if let Some(auth_context) = auth_context {
        app = app.layer(Extension(auth_context));
    }
    let response = app
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(body.map(|b| Body::from(b.to_string())).unwrap_or_default())
                .expect("request"),
        )
        .await
        .expect("response");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.expect("body");
    let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, json)
}

#[tokio::test]
async fn the_settings_endpoints_require_authentication() {
    for (method, body) in [
        ("GET", None),
        (
            "PATCH",
            Some(r#"{"default_environment_egress":"restricted"}"#),
        ),
    ] {
        let (state, audit) = mock_state(untouched());
        let (status, problem) = send(state, None, method, "/network-policy/settings", body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method}");
        assert_eq!(problem["title"], "Authentication Required", "{method}");
        assert!(audit.entries().is_empty());
    }
}

#[tokio::test]
async fn only_an_instance_admin_changes_the_settings() {
    for role in [Role::User, Role::Reader] {
        let (state, audit) = mock_state(untouched());
        let (status, problem) = send(
            state,
            Some(auth(role.clone())),
            "PATCH",
            "/network-policy/settings",
            Some(r#"{"default_environment_egress":"restricted"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{role:?}");
        assert!(problem["detail"].is_string(), "{problem}");
        assert!(
            audit.entries().is_empty(),
            "a refused change is not audited as a change"
        );
    }
}

/// The settings name the instance's nodes and their modes, so a role
/// without `settings:read` is refused before anything is read.
#[tokio::test]
async fn reading_the_settings_needs_settings_read() {
    for role in [Role::User, Role::Reader, Role::MetricsIngest] {
        let (state, _) = mock_state(untouched());
        let (status, problem) = send(
            state,
            Some(auth(role.clone())),
            "GET",
            "/network-policy/settings",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{role:?}: {problem}");
        assert_eq!(problem["title"], "Insufficient Permissions", "{role:?}");
        assert!(problem.get("enforcement").is_none(), "{role:?}: {problem}");
    }
}

/// A node in `enforce` with a running enforcer that has not confirmed the
/// latest change is not reported as enforcing; once it confirms that change
/// (or a later one) it is.
#[tokio::test]
async fn a_node_counts_as_enforcing_only_once_it_confirmed_the_latest_policy() {
    for (confirmed, configured) in [(None, false), (Some(4), false), (Some(5), true)] {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![settings_row("restricted", None)]])
            .append_query_results([[changed_at(5)]])
            .append_query_results([vec![control_plane("enforce")]])
            .append_query_results([Vec::<node_network_policy_modes::Model>::new()]);
        let (state, _) = mock_state(db);
        state
            .service
            .record_applied(0, confirmed, 9, Default::default());
        let (status, body) = send(
            state,
            Some(auth(Role::Admin)),
            "GET",
            "/network-policy/settings",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let enforcement = &body["enforcement"];
        assert_eq!(enforcement["configured"], configured, "{confirmed:?}");
        assert_eq!(enforcement["applying"], !configured, "{confirmed:?}");
        let node = &enforcement["nodes"][0];
        assert_eq!(node["enforcing"], configured, "{confirmed:?}");
        assert_eq!(node["applying"], !configured, "{confirmed:?}");
        assert_eq!(node["mode"], "enforce");
        assert_eq!(
            enforcement["reason"]
                .as_str()
                .is_some_and(|r| r.contains("control-plane has not confirmed applying")),
            !configured,
            "{enforcement}"
        );
    }
}

#[tokio::test]
async fn reading_the_settings_reports_the_default_and_whether_nodes_enforce() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![settings_row("restricted", Some(3))]])
        .append_query_results([[changed_at(1)]])
        .append_query_results([vec![control_plane("enforce")]])
        .append_query_results([vec![worker(4, "worker-1", "off")]]);
    let (state, _) = mock_state(db);
    state
        .service
        .record_applied(0, Some(1), 1, Default::default());
    let (status, body) = send(
        state,
        Some(auth(Role::Admin)),
        "GET",
        "/network-policy/settings",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["default_environment_egress"], "restricted");
    assert_eq!(body["updated_by"], 3);
    assert!(
        body["updated_at"]
            .as_str()
            .is_some_and(|t| t.ends_with('Z')),
        "{body}"
    );
    let enforcement = &body["enforcement"];
    assert_eq!(enforcement["configured"], false);
    assert_eq!(enforcement["setup_path"], "/settings/network-policy");
    assert!(
        enforcement["reason"]
            .as_str()
            .is_some_and(|r| r.contains("1 of 2 nodes") && r.contains("worker-1 (off)")),
        "{enforcement}"
    );
    assert_eq!(enforcement["nodes"][0]["enforcing"], true);
    assert_eq!(enforcement["nodes"][1]["name"], "worker-1");
    assert_eq!(enforcement["nodes"][1]["enforcing"], false);
}

#[tokio::test]
async fn an_admin_changes_the_default_and_the_change_is_audited() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        // The row as it is, then the row the update returns.
        .append_query_results([vec![settings_row("open", None)]])
        .append_query_results([vec![settings_row("restricted", Some(7))]])
        .append_query_results([[changed_at(1)]])
        .append_query_results([vec![control_plane("enforce")]])
        .append_query_results([Vec::<node_network_policy_modes::Model>::new()]);
    let (state, audit) = mock_state(db);
    state
        .service
        .record_applied(0, Some(1), 1, Default::default());
    let (status, body) = send(
        state,
        Some(auth(Role::Admin)),
        "PATCH",
        "/network-policy/settings",
        Some(r#"{"default_environment_egress":"restricted"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["default_environment_egress"], "restricted");
    assert_eq!(body["updated_by"], 7);
    assert_eq!(body["enforcement"]["configured"], true);
    assert_eq!(body["enforcement"]["reason"], serde_json::Value::Null);
    assert_eq!(body["enforcement"]["setup_path"], serde_json::Value::Null);

    let entries = audit.entries();
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0].0, "NETWORK_POLICY_SETTINGS_UPDATED");
    let recorded: serde_json::Value = serde_json::from_str(&entries[0].1).expect("audit json");
    assert_eq!(recorded["previous_default_environment_egress"], "open");
    assert_eq!(recorded["default_environment_egress"], "restricted");
    assert_eq!(recorded["user_id"], 7);
}

/// The change is committed and audited before the nodes are read; a failure
/// there leaves the report out instead of answering 500 for a change that
/// stands (a client retrying it would write and audit it twice).
#[tokio::test]
async fn a_saved_default_is_answered_when_the_enforcement_read_fails() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![settings_row("open", None)]])
        .append_query_results([vec![settings_row("restricted", Some(7))]])
        .append_query_errors([sea_orm::DbErr::Custom("connection reset".into())]);
    let (state, audit) = mock_state(db);
    let (status, body) = send(
        state,
        Some(auth(Role::Admin)),
        "PATCH",
        "/network-policy/settings",
        Some(r#"{"default_environment_egress":"restricted"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["default_environment_egress"], "restricted");
    assert_eq!(body["enforcement"], serde_json::Value::Null, "{body}");
    assert_eq!(audit.entries().len(), 1);
}

#[tokio::test]
async fn an_invalid_default_is_a_problem_and_writes_nothing() {
    // `closed` is not a profile; `none` is one, but not an instance default.
    for value in ["closed", "none"] {
        let (state, audit) = mock_state(untouched());
        let (status, problem) = send(
            state,
            Some(auth(Role::Admin)),
            "PATCH",
            "/network-policy/settings",
            Some(&format!(r#"{{"default_environment_egress":"{value}"}}"#)),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{value}: {problem}");
        assert_eq!(problem["title"], "Invalid Network Policy", "{value}");
        assert!(
            problem["detail"]
                .as_str()
                .is_some_and(|d| d.contains("open") && d.contains("restricted")),
            "{value}: {problem}"
        );
        assert!(audit.entries().is_empty(), "{value}");
    }
}

#[tokio::test]
async fn a_stored_setting_the_server_cannot_read_is_a_500_problem() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![settings_row("closed", None)]]);
    let (state, _) = mock_state(db);
    let (status, problem) = send(
        state,
        Some(auth(Role::Admin)),
        "GET",
        "/network-policy/settings",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(problem["title"], "Stored Network Policy Invalid");
    assert!(
        problem["detail"]
            .as_str()
            .is_some_and(|d| d.contains("default_environment_egress")),
        "{problem}"
    );
}

/// A migrated database, or `None` when no container runtime answers. Any
/// other failure (a migration, the image) fails the test instead of
/// skipping it.
async fn test_database() -> Option<TestDatabase> {
    match TestDatabase::with_migrations().await {
        Ok(db) => Some(db),
        Err(e) if temps_test_utils::is_container_runtime_unavailable(&e.to_string()) => {
            eprintln!("Docker unavailable, skipping: {e}");
            None
        }
        Err(e) => panic!("could not set up the migrated test database: {e:#}"),
    }
}

async fn id(db: &sea_orm::DatabaseConnection, sql: &str) -> i32 {
    db.query_one(Statement::from_string(DatabaseBackend::Postgres, sql))
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .unwrap_or_else(|| panic!("{sql}: no row"))
        .try_get_by_index::<i32>(0)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
}

/// A restricted environment says, where its profile is read and where it is
/// set, whether the node it runs on enforces.
#[tokio::test]
async fn a_restricted_environment_on_a_node_that_is_not_enforcing_says_so() {
    let Some(db) = test_database().await else {
        return;
    };
    let conn = db.connection_arc();
    let c = conn.as_ref();
    let (state, audit) = state_on(conn.clone());
    // The user the requests below act as: a profile records who set it.
    c.execute_unprepared(
        "INSERT INTO users (id, name, email, email_verified, must_change_password, mfa_enabled, \
             created_at, updated_at) \
         VALUES (7, 'Policy Tester', 'policy-tester@example.test', TRUE, FALSE, FALSE, NOW(), \
             NOW())",
    )
    .await
    .expect("user row");
    let project = id(
        c,
        "INSERT INTO projects (name, repo_name, repo_owner, directory, main_branch, preset, \
             created_at, updated_at, slug, is_deleted, is_public_repo, attack_mode, \
             enable_preview_environments, source_type) \
         VALUES ('shop', 'r', 'o', '.', 'main', 'nextjs', NOW(), NOW(), 'shop', FALSE, TRUE, \
             FALSE, FALSE, 'git') RETURNING id",
    )
    .await;
    let environment = id(
        c,
        &format!(
            "INSERT INTO environments (name, slug, subdomain, host, upstreams, project_id, \
                 is_preview, created_at, updated_at) \
             VALUES ('production', 'production', 'shop-production', 'shop-production', \
                 '[]'::json, {project}, FALSE, NOW(), NOW()) RETURNING id"
        ),
    )
    .await;
    let subject = format!("/network-policy/subjects/deployment/{environment}");
    let admin = || Some(auth(Role::Admin));

    // Setting the profile answers with the truth: stored, not enforced.
    let (status, set) = send(
        state.clone(),
        admin(),
        "PUT",
        &format!("{subject}/profile"),
        Some(r#"{"egress":"restricted"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{set}");
    assert_eq!(set["egress"], "restricted");
    assert_eq!(set["egress_source"], "override");
    assert_eq!(set["enforcement"]["configured"], false);
    assert_eq!(set["enforcement"]["placed"], false);
    assert_eq!(set["enforcement"]["setup_path"], "/settings/network-policy");
    assert!(
        set["enforcement"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("control-plane (off)")),
        "{set}"
    );
    assert_eq!(audit.entries().len(), 1);

    // The control plane enforces, and the environment runs nowhere else.
    let (status, _) = send(
        state.clone(),
        admin(),
        "PATCH",
        "/network-policy/nodes/0",
        Some(r#"{"mode":"enforce"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // The mode alone is not protection: its enforcer has not said it put
    // the restricted profile in force.
    let (status, policy) = send(state.clone(), admin(), "GET", &subject, None).await;
    assert_eq!(status, StatusCode::OK, "{policy}");
    assert_eq!(policy["enforced"], false);
    assert_eq!(policy["enforcing_nodes"], serde_json::json!([]));
    assert_eq!(policy["enforcement"]["applying"], true, "{policy}");
    control_plane_applied(&state).await;
    let (status, policy) = send(state.clone(), admin(), "GET", &subject, None).await;
    assert_eq!(status, StatusCode::OK, "{policy}");
    assert_eq!(policy["enforced"], true);
    assert_eq!(policy["enforcing_nodes"], serde_json::json!([0]));
    assert_eq!(policy["enforcement"]["configured"], true);
    assert_eq!(policy["enforcement"]["applying"], false);
    assert_eq!(policy["enforcement"]["reason"], serde_json::Value::Null);
    // The next profile change waits for the next confirmation.
    let (status, set) = send(
        state.clone(),
        admin(),
        "PUT",
        &format!("{subject}/profile"),
        Some(r#"{"egress":"none"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{set}");
    assert_eq!(set["enforcement"]["configured"], false, "{set}");
    assert_eq!(set["enforcement"]["applying"], true, "{set}");
    let (status, _) = send(
        state.clone(),
        admin(),
        "PUT",
        &format!("{subject}/profile"),
        Some(r#"{"egress":"restricted"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    control_plane_applied(&state).await;

    // It is then placed on a worker that does not enforce: one node
    // enforcing somewhere no longer reads as "enforced" for it.
    let worker = id(
        c,
        "INSERT INTO nodes (name, token_hash, address, private_address) \
         VALUES ('worker-1', 'x', 'https://10.201.0.9:3100', '10.201.0.9') RETURNING id",
    )
    .await;
    let deployment = id(
        c,
        &format!(
            "INSERT INTO deployments (project_id, environment_id, slug, state, metadata, \
                 created_at, updated_at) \
             VALUES ({project}, {environment}, 'shop-1', 'completed', '{{}}'::json, NOW(), \
                 NOW()) RETURNING id"
        ),
    )
    .await;
    c.execute_unprepared(&format!(
        "INSERT INTO deployment_containers (deployment_id, container_id, container_name, \
             container_port, created_at, deployed_at, node_id) \
         VALUES ({deployment}, 'c1', 'shop-production-1', 3000, NOW(), NOW(), {worker})"
    ))
    .await
    .expect("container row");
    let (status, policy) = send(state.clone(), admin(), "GET", &subject, None).await;
    assert_eq!(status, StatusCode::OK, "{policy}");
    assert_eq!(policy["profile"]["egress"], "restricted");
    assert_eq!(
        policy["enforcing_nodes"],
        serde_json::json!([0]),
        "the control plane still enforces"
    );
    assert_eq!(
        policy["enforced"], false,
        "but not where this environment runs"
    );
    let enforcement = &policy["enforcement"];
    assert_eq!(enforcement["configured"], false);
    assert_eq!(enforcement["placed"], true);
    assert_eq!(enforcement["nodes"].as_array().map(Vec::len), Some(1));
    assert_eq!(enforcement["nodes"][0]["node_id"], worker);
    assert_eq!(enforcement["nodes"][0]["mode"], "off");
    assert!(
        enforcement["reason"]
            .as_str()
            .is_some_and(|r| r.contains("This environment runs on worker-1 (off)")),
        "{enforcement}"
    );

    // A stopped container is not where the environment runs: it is then
    // unplaced, so it is assessed against every node it could land on, and
    // worker-1 still does not enforce.
    c.execute_unprepared("UPDATE deployment_containers SET status = 'stopped'")
        .await
        .expect("stop");
    let (_, policy) = send(state.clone(), admin(), "GET", &subject, None).await;
    assert_eq!(policy["enforcement"]["placed"], false, "{policy}");
    assert_eq!(policy["enforcement"]["configured"], false, "{policy}");
    assert!(
        policy["enforcement"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("is not running yet") && r.contains("worker-1 (off)")),
        "{policy}"
    );
    // Pinned to the control plane, which enforces, it can never land on
    // worker-1, so worker-1 being off is no gap for it.
    c.execute_unprepared(&format!(
        "UPDATE environments SET deployment_config = '{{\"targetNodes\":[0]}}' \
         WHERE id = {environment}"
    ))
    .await
    .expect("pin");
    let (_, policy) = send(state.clone(), admin(), "GET", &subject, None).await;
    assert_eq!(policy["enforcement"]["placed"], false, "{policy}");
    assert_eq!(policy["enforcement"]["configured"], true, "{policy}");
    // A stored Compose home is ignored while the project is not a Compose
    // project: its deployments follow Target Nodes.
    c.execute_unprepared(&format!(
        "INSERT INTO compose_placements (environment_id, node_id) \
         VALUES ({environment}, {worker})"
    ))
    .await
    .expect("compose home");
    let (_, policy) = send(state.clone(), admin(), "GET", &subject, None).await;
    assert_eq!(policy["enforcement"]["configured"], true, "{policy}");
    // As a Compose project, its stack goes back to worker-1 on its next
    // deployment whatever Target Nodes say, so the pin to the control
    // plane does not protect it.
    c.execute_unprepared(&format!(
        "UPDATE projects SET preset = 'docker-compose' WHERE id = {project}"
    ))
    .await
    .expect("compose preset");
    let (_, policy) = send(state.clone(), admin(), "GET", &subject, None).await;
    assert_eq!(policy["enforcement"]["placed"], false, "{policy}");
    assert_eq!(policy["enforcement"]["configured"], false, "{policy}");
    assert!(
        policy["enforcement"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("worker-1 (off)") && !r.contains("control-plane")),
        "{policy}"
    );
    c.execute_unprepared(&format!(
        "UPDATE projects SET preset = 'nextjs' WHERE id = {project}"
    ))
    .await
    .expect("restore preset");
    c.execute_unprepared("DELETE FROM compose_placements")
        .await
        .expect("drop compose home");
    c.execute_unprepared(&format!(
        "UPDATE environments SET deployment_config = NULL WHERE id = {environment}"
    ))
    .await
    .expect("unpin");
    // Running again, it is.
    c.execute_unprepared("UPDATE deployment_containers SET status = 'running'")
        .await
        .expect("start");
    let (_, policy) = send(state.clone(), admin(), "GET", &subject, None).await;
    assert_eq!(policy["enforcement"]["placed"], true, "{policy}");

    // Moved to the control plane, which enforces, it is protected where it
    // runs. A deployment in progress can start its new containers on
    // worker-1 before they are recorded, so until it finishes it is not.
    c.execute_unprepared("UPDATE deployment_containers SET node_id = NULL")
        .await
        .expect("move to the control plane");
    let (_, policy) = send(state.clone(), admin(), "GET", &subject, None).await;
    assert_eq!(policy["enforcement"]["configured"], true, "{policy}");
    let in_flight = id(
        c,
        &format!(
            "INSERT INTO deployments (project_id, environment_id, slug, state, metadata, \
                 created_at, updated_at) \
             VALUES ({project}, {environment}, 'shop-2', 'deploying', '{{}}'::json, NOW(), \
                 NOW()) RETURNING id"
        ),
    )
    .await;
    let (_, policy) = send(state.clone(), admin(), "GET", &subject, None).await;
    assert_eq!(policy["enforcement"]["configured"], false, "{policy}");
    assert_eq!(policy["enforcement"]["placed"], false, "{policy}");
    assert!(
        policy["enforcement"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("in progress") && r.contains("worker-1 (off)")),
        "{policy}"
    );
    // Pinning it to the control plane now does not bind the deployment
    // already running, which kept the targets it started with.
    c.execute_unprepared(&format!(
        "UPDATE environments SET deployment_config = '{{\"targetNodes\":[0]}}' \
         WHERE id = {environment}"
    ))
    .await
    .expect("pin mid-deployment");
    let (_, policy) = send(state.clone(), admin(), "GET", &subject, None).await;
    assert_eq!(policy["enforcement"]["configured"], false, "{policy}");
    // Stopped as well, the deployment in progress can still land on worker-1.
    c.execute_unprepared("UPDATE deployment_containers SET status = 'stopped'")
        .await
        .expect("stop mid-deployment");
    let (_, policy) = send(state.clone(), admin(), "GET", &subject, None).await;
    assert_eq!(policy["enforcement"]["placed"], false, "{policy}");
    assert_eq!(policy["enforcement"]["configured"], false, "{policy}");
    c.execute_unprepared("UPDATE deployment_containers SET status = 'running'")
        .await
        .expect("start again");
    c.execute_unprepared(&format!(
        "UPDATE deployments SET state = 'completed' WHERE id = {in_flight}"
    ))
    .await
    .expect("finish the deployment");
    let (_, policy) = send(state.clone(), admin(), "GET", &subject, None).await;
    assert_eq!(policy["enforcement"]["configured"], true, "{policy}");
    c.execute_unprepared(&format!(
        "UPDATE environments SET deployment_config = NULL WHERE id = {environment}"
    ))
    .await
    .expect("unpin");
    c.execute_unprepared(&format!(
        "UPDATE deployment_containers SET node_id = {worker}"
    ))
    .await
    .expect("back on worker-1");

    // A removed container no longer counts as a placement.
    c.execute_unprepared("UPDATE deployment_containers SET deleted_at = NOW()")
        .await
        .expect("soft delete");
    let (_, policy) = send(state.clone(), admin(), "GET", &subject, None).await;
    assert_eq!(policy["enforcement"]["placed"], false);

    // Neither surface is for a role without instance settings access.
    let (status, _) = send(
        state.clone(),
        Some(auth(Role::Reader)),
        "GET",
        &subject,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(
        state,
        Some(auth(Role::Reader)),
        "PUT",
        &format!("{subject}/profile"),
        Some(r#"{"egress":"open"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// Grants the projects it lists and no other.
struct Members(Vec<i32>);

#[async_trait::async_trait]
impl temps_core::ProjectAccessChecker for Members {
    async fn user_can_access_project(
        &self,
        _user_id: i32,
        project_id: i32,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        Ok(self.0.contains(&project_id))
    }
}

fn state_for_members(
    db: Arc<sea_orm::DatabaseConnection>,
    projects: Vec<i32>,
) -> Arc<NetworkPolicyAppState> {
    Arc::new(NetworkPolicyAppState {
        service: Arc::new(NetworkPolicyService::new(db)),
        audit: Arc::new(RecordingAudit::default()),
        project_access_checker: Some(Arc::new(Members(projects))),
    })
}

#[tokio::test]
async fn the_environment_policy_requires_authentication() {
    let (state, _) = mock_state(untouched());
    let (status, problem) = send(
        state,
        None,
        "GET",
        "/projects/1/environments/2/network-policy",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(problem["title"], "Authentication Required");
}

#[tokio::test]
async fn the_environment_policy_is_refused_outside_the_callers_projects() {
    // A role without `environments:read`: refused before any lookup.
    let (state, _) = mock_state(untouched());
    let (status, problem) = send(
        state,
        Some(auth(Role::MetricsIngest)),
        "GET",
        "/projects/1/environments/2/network-policy",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
    assert_eq!(problem["title"], "Insufficient Permissions");

    // A member of project 9 asking about project 1: refused, and the
    // environment is never looked up.
    let state = state_for_members(Arc::new(untouched().into_connection()), vec![9]);
    let (status, problem) = send(
        state,
        Some(auth(Role::User)),
        "GET",
        "/projects/1/environments/2/network-policy",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
}

#[tokio::test]
async fn a_project_member_reads_their_environments_policy_and_no_other() {
    let Some(test_db) = test_database().await else {
        return;
    };
    let conn = test_db.connection_arc();
    let c = conn.as_ref();
    let project = |slug: &'static str| async move {
        id(
            c,
            &format!(
                "INSERT INTO projects (name, repo_name, repo_owner, directory, main_branch, \
                     preset, created_at, updated_at, slug, is_deleted, is_public_repo, \
                     attack_mode, enable_preview_environments, source_type) \
                 VALUES ('{slug}', 'r', 'o', '.', 'main', 'nextjs', NOW(), NOW(), '{slug}', \
                     FALSE, TRUE, FALSE, FALSE, 'git') RETURNING id"
            ),
        )
        .await
    };
    let environment = |project: i32, slug: &'static str| async move {
        id(
            c,
            &format!(
                "INSERT INTO environments (name, slug, subdomain, host, upstreams, project_id, \
                     is_preview, created_at, updated_at) \
                 VALUES ('production', '{slug}', '{slug}', '{slug}', '[]'::json, {project}, \
                     FALSE, NOW(), NOW()) RETURNING id"
            ),
        )
        .await
    };
    let shop = project("shop").await;
    let blog = project("blog").await;
    let shop_env = environment(shop, "shop-production").await;
    let blog_env = environment(blog, "blog-production").await;
    c.execute_unprepared(&format!(
        "INSERT INTO network_policy_profiles (subject_kind, subject_id, egress) \
         VALUES ('deployment', {shop_env}, 'restricted')"
    ))
    .await
    .expect("profile row");

    // A member of `shop` only.
    let state = state_for_members(conn.clone(), vec![shop]);
    let member = || Some(auth(Role::User));

    let (status, policy) = send(
        state.clone(),
        member(),
        "GET",
        &format!("/projects/{shop}/environments/{shop_env}/network-policy"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{policy}");
    assert_eq!(policy["profile"]["egress"], "restricted");
    assert_eq!(policy["profile"]["egress_source"], "override");
    assert_eq!(policy["enforced"], false);
    assert_eq!(policy["enforcement"]["configured"], false);
    // Whether it is protected is theirs to know; which nodes the instance
    // has, their names and modes, and the page that changes them are not.
    assert_eq!(policy["enforcing_nodes"], serde_json::json!([]));
    assert_eq!(policy["enforcement"]["nodes"], serde_json::json!([]));
    assert_eq!(policy["enforcement"]["nodes_withheld"], true);
    assert_eq!(policy["enforcement"]["setup_path"], serde_json::Value::Null);
    let reason = policy["enforcement"]["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("not every node it can run on enforces"),
        "{policy}"
    );
    assert!(!policy.to_string().contains("control-plane"), "{policy}");

    // The same endpoint for someone who may read instance settings.
    let (status, policy) = send(
        state.clone(),
        Some(auth(Role::Admin)),
        "GET",
        &format!("/projects/{shop}/environments/{shop_env}/network-policy"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{policy}");
    assert_eq!(policy["enforcement"]["nodes_withheld"], false);
    assert_eq!(
        policy["enforcement"]["nodes"][0]["name"], "control-plane",
        "{policy}"
    );
    assert_eq!(
        policy["enforcement"]["setup_path"],
        "/settings/network-policy"
    );

    // The neighbour's environment under the member's own project id is not
    // found: the project in the path is what was authorized, so it must also
    // be the project the environment belongs to.
    let (status, problem) = send(
        state.clone(),
        member(),
        "GET",
        &format!("/projects/{shop}/environments/{blog_env}/network-policy"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{problem}");
    assert_eq!(problem["title"], "Environment Not Found");
    assert!(
        problem["detail"]
            .as_str()
            .is_some_and(|d| d.contains(&blog_env.to_string()) && d.contains(&shop.to_string())),
        "{problem}"
    );

    // And under its real project the member is refused.
    let (status, _) = send(
        state.clone(),
        member(),
        "GET",
        &format!("/projects/{blog}/environments/{blog_env}/network-policy"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // A removed environment is gone for this surface too.
    c.execute_unprepared(&format!(
        "UPDATE environments SET deleted_at = NOW() WHERE id = {shop_env}"
    ))
    .await
    .expect("soft delete");
    let (status, _) = send(
        state,
        member(),
        "GET",
        &format!("/projects/{shop}/environments/{shop_env}/network-policy"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
