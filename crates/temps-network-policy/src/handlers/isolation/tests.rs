// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The project isolation endpoints through the router.

use sea_orm::{DatabaseBackend, MockDatabase};
use temps_authz::permissions::Role;
use temps_entities::{network_policy_settings, node_network_policy_modes};
use temps_workload_netpol::SegmentationReport;

use super::super::settings_tests::{
    auth, control_plane, mock_state, send, settings_row, untouched, worker,
};
use super::*;

const URI: &str = "/network-policy/project-isolation";

fn row(isolation: &str) -> network_policy_settings::Model {
    network_policy_settings::Model {
        project_isolation: isolation.to_string(),
        ..settings_row("open", Some(7))
    }
}

#[tokio::test]
async fn reading_and_changing_isolation_require_authentication() {
    for (method, body) in [("GET", None), ("PUT", Some(r#"{"mode":"enforce"}"#))] {
        let (state, audit) = mock_state(untouched());
        let (status, problem) = send(state, None, method, URI, body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method}");
        assert_eq!(problem["title"], "Authentication Required", "{method}");
        assert!(audit.entries().is_empty());
    }
}

#[tokio::test]
async fn only_an_instance_admin_changes_isolation() {
    for role in [Role::User, Role::Reader] {
        let (state, audit) = mock_state(untouched());
        let (status, problem) = send(
            state,
            Some(auth(role.clone())),
            "PUT",
            URI,
            Some(r#"{"mode":"enforce"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{role:?}");
        assert!(problem["detail"].is_string(), "{problem}");
        assert!(audit.entries().is_empty());
    }
}

#[tokio::test]
async fn an_unconfigured_instance_says_what_is_missing() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![row("off")]])
        .append_query_results([vec![control_plane("legacy")]])
        .append_query_results([Vec::<node_network_policy_modes::Model>::new()]);
    let (state, _) = mock_state(db);
    let (status, body) = send(state, Some(auth(Role::Admin)), "GET", URI, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["mode"], "off");
    assert_eq!(body["configured"], false);
    assert_eq!(body["setup_path"], "/settings/network-policy");
    assert!(body["reason"]
        .as_str()
        .is_some_and(|r| r.contains("isolation is off")));
    assert_eq!(body["nodes"][0]["state"], "off");
}

#[tokio::test]
async fn enforcing_is_answered_per_node_from_what_each_confirmed() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![row("enforce")]])
        .append_query_results([vec![control_plane("enforce")]])
        .append_query_results([vec![worker(4, "worker-1", "enforce")]]);
    let (state, _) = mock_state(db);
    state.service.record_isolation(
        0,
        Some(SegmentationReport {
            applied: SegmentationMode::Enforce,
            platform_containers: 2,
            ..Default::default()
        }),
        SegmentationMode::Enforce,
    );
    state.service.record_enforcer_report(4, "nftables");
    state
        .service
        .record_isolation(4, None, SegmentationMode::Enforce);
    let (status, body) = send(state, Some(auth(Role::Admin)), "GET", URI, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["configured"], false);
    assert_eq!(body["nodes"][0]["state"], "enforcing");
    assert_eq!(body["nodes"][0]["unattributed_containers"], 2);
    assert_eq!(body["nodes"][1]["state"], "unsupported");
    assert!(body["nodes"][1]["reason"]
        .as_str()
        .is_some_and(|r| r.contains("Upgrade")));
    assert!(body["reason"]
        .as_str()
        .is_some_and(|r| r.contains("1 of 2 nodes") && r.contains("worker-1 (unsupported)")));
}

#[tokio::test]
async fn an_admin_changes_isolation_and_the_change_is_audited() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![row("observe")]])
        .append_query_results([vec![row("enforce")]])
        .append_query_results([vec![row("enforce")]])
        .append_query_results([vec![control_plane("enforce")]])
        .append_query_results([Vec::<node_network_policy_modes::Model>::new()]);
    let (state, audit) = mock_state(db);
    let (status, body) = send(
        state,
        Some(auth(Role::Admin)),
        "PUT",
        URI,
        Some(r#"{"mode":"enforce"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["mode"], "enforce");
    assert_eq!(
        body["configured"], false,
        "asking is not having: no node confirmed yet"
    );
    assert_eq!(body["nodes"][0]["state"], "pending");
    let entries = audit.entries();
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0].0, "NETWORK_POLICY_PROJECT_ISOLATION_UPDATED");
    let recorded: serde_json::Value = serde_json::from_str(&entries[0].1).expect("audit json");
    assert_eq!(recorded["previous_mode"], "observe");
    assert_eq!(recorded["mode"], "enforce");
    assert_eq!(recorded["user_id"], 7);
}

#[tokio::test]
async fn a_saved_change_is_answered_when_reading_the_nodes_fails() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![row("off")]])
        .append_query_results([vec![row("observe")]])
        .append_query_errors([sea_orm::DbErr::Custom("connection reset".into())]);
    let (state, audit) = mock_state(db);
    let (status, body) = send(
        state,
        Some(auth(Role::Admin)),
        "PUT",
        URI,
        Some(r#"{"mode":"observe"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["mode"], "observe");
    assert!(body["reason"]
        .as_str()
        .is_some_and(|r| r.contains("was saved")));
    assert_eq!(audit.entries().len(), 1);
}

#[tokio::test]
async fn a_mode_that_does_not_exist_is_refused_and_writes_nothing() {
    let (state, audit) = mock_state(untouched());
    let (status, problem) = send(
        state,
        Some(auth(Role::Admin)),
        "PUT",
        URI,
        Some(r#"{"mode":"shadow"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(problem["detail"]
        .as_str()
        .is_some_and(|d| d.contains("off, observe or enforce")));
    assert!(audit.entries().is_empty());
}

#[tokio::test]
async fn a_stored_mode_the_server_cannot_read_is_a_500_problem() {
    let db =
        MockDatabase::new(DatabaseBackend::Postgres).append_query_results([vec![row("strict")]]);
    let (state, _) = mock_state(db);
    let (status, problem) = send(state, Some(auth(Role::Admin)), "GET", URI, None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(problem["detail"]
        .as_str()
        .is_some_and(|d| d.contains("project_isolation") && d.contains("strict")));
}
