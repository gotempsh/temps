// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Removing a node that is gone retires its cluster members one after another,
//! then deletes the node, then records it. Through the routes as the server
//! mounts them, a console that disconnects while the first member is being
//! retired does not stop that half-way.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use sea_orm::MockExecResult;
use tokio::sync::Notify;
use tower::ServiceExt;

use super::*;
use crate::handlers::wireguard_mesh::admin_test_support::*;
use crate::services::hosted_services::{LostNodeMembers, MemberRetirementError, RetiredMember};

/// Retires two members, waiting inside the first for `release`.
#[derive(Default)]
struct TwoMembers {
    reached: Notify,
    release: Notify,
    retired: Mutex<Vec<RetiredMember>>,
}

#[async_trait::async_trait]
impl LostNodeMembers for TwoMembers {
    async fn retire_members_on_lost_node(
        &self,
        _node_id: i32,
    ) -> Result<Vec<RetiredMember>, MemberRetirementError> {
        for member in ["orders-2", "invoices-3"] {
            if member == "orders-2" {
                self.reached.notify_one();
                self.release.notified().await;
            }
            self.retired.lock().unwrap().push(RetiredMember {
                service_id: 7,
                service_name: "databases".to_string(),
                member: member.to_string(),
                monitor_drop_error: None,
            });
        }
        Ok(self.retired.lock().unwrap().clone())
    }
}

/// What removing node 4 reads, with nothing else on it.
fn reads_of_an_empty_node() -> sea_orm::MockDatabase {
    let gone = || vec![node(4, "worker-4", "fixture-node-token")];
    let none = Vec::<temps_entities::nodes::Model>::new;
    let zero = || vec![BTreeMap::from([("num_items", sea_orm::Value::from(0i64))])];
    mock_db()
        .append_query_results([gone()])
        // Placements pinned to it: of environments, then of projects.
        .append_query_results([none(), none()])
        // Serving containers, then what is left of the others.
        .append_query_results([zero()])
        .append_query_results([none()])
        // The generation of the DNS records, which it locks first.
        .append_query_results([vec![BTreeMap::from([(
            "current",
            sea_orm::Value::from(1i64),
        )])]])
        // Under the node's lock: the node, sandboxes, services, containers,
        // Compose stacks and placements again.
        .append_query_results([gone()])
        .append_query_results([zero()])
        .append_query_results([none()])
        .append_query_results([zero()])
        .append_query_results([none(), none(), none()])
        .append_exec_results(vec![
            MockExecResult {
                last_insert_id: 0,
                rows_affected: 0,
            };
            20
        ])
}

#[tokio::test]
async fn a_node_removal_goes_to_its_end_after_the_console_disconnects() {
    let db = Arc::new(reads_of_an_empty_node().into_connection());
    let Ok(mut state) = Arc::try_unwrap(node_admin_state(db.clone())) else {
        panic!("the test state has one owner");
    };
    let members = Arc::new(TwoMembers::default());
    let audit = Arc::new(RecordingAuditLogger::default());
    state.lost_node_members = members.clone();
    state.audit_service = audit.clone();
    let app = configure_admin_routes().with_state(Arc::new(state));
    let mut request = Request::builder()
        .method("DELETE")
        .uri("/internal/nodes/4?force=true")
        .body(Body::empty())
        .expect("request");
    request.extensions_mut().insert(metadata());
    request.extensions_mut().insert(admin());

    let mut response = Box::pin(app.oneshot(request));
    tokio::select! {
        response = &mut response => panic!("answered before its members were retired: {response:?}"),
        _ = members.reached.notified() => {}
    }
    drop(response);
    members.release.notify_one();

    // The removal holds the database until it has ended.
    tokio::time::timeout(Duration::from_secs(10), async {
        while Arc::strong_count(&db) > 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the removal ends");

    let retired: Vec<String> = members
        .retired
        .lock()
        .unwrap()
        .iter()
        .map(|retired| retired.member.clone())
        .collect();
    assert_eq!(retired, ["orders-2", "invoices-3"]);
    let log = Arc::try_unwrap(db)
        .expect("database released")
        .into_transaction_log();
    let statements: Vec<&str> = log
        .iter()
        .flat_map(|transaction| transaction.statements())
        .map(|statement| statement.sql.as_str())
        // Not the reads, whose column lists would hide the rest in a failure.
        .filter(|sql| !sql.starts_with("SELECT"))
        .collect();
    let deleted = statements
        .iter()
        .position(|sql| sql.starts_with("DELETE FROM \"nodes\""))
        .unwrap_or_else(|| panic!("the node is deleted: {statements:#?}"));
    assert_eq!(statements[deleted + 1], "COMMIT");
    let [record] = audit.records().try_into().expect("one record");
    assert_eq!(record.operation, "NODE_REMOVAL");
    let recorded: serde_json::Value = serde_json::from_str(&record.body).expect("json");
    assert_eq!(recorded["outcome"], "removed", "{recorded}");
    for member in ["orders-2", "invoices-3"] {
        assert!(record.body.contains(member), "{recorded}");
    }
}
