// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The write guard's calls on a member that runs on a worker, from the node's
//! database row to the requests the worker's agent receives over mTLS.

use super::*;
use crate::externalsvc::postgres_role_reconciler::MemberFence;
use crate::externalsvc::postgres_switchover::command::OperationRefusal;
use crate::services::test_support::{mock_service_manager_with_db, service_member_model};
use crate::services::test_worker::{TestWorker, DENIED, EXEC, NO_ROUTE, OPERATION};
use std::sync::Arc;

/// `call` on a manager whose cluster 7 has one member, on a worker that
/// answers a typed operation with `operation_answer`. Returns the paths the
/// worker was asked for as well.
async fn on_worker<T>(
    operation_answer: (&'static str, &'static str),
    call: impl AsyncFnOnce(&ExternalServiceManager, &MonitorNode) -> T,
) -> (T, Vec<String>) {
    let worker = TestWorker::start(operation_answer).await;
    let mut member = service_member_model(1, 1, "primary");
    member.node_id = Some(3);
    let node = MonitorNode {
        nodename: member.container_name.clone(),
        reported_state: "primary".to_string(),
        goal_state: "demote_timeout".to_string(),
        ..Default::default()
    };
    let manager = mock_service_manager_with_db(Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![member]])
            .append_query_results([vec![worker.node.clone()]])
            .append_query_results([vec![worker.settings.clone()]])
            .into_connection(),
    ));
    let result = call(&manager, &node).await;
    (result, worker.asked())
}

/// A worker that is not updated yet still has its demoted primary fenced.
#[tokio::test]
async fn a_worker_without_operations_is_fenced_through_its_exec_route() {
    let (fenced, asked) = on_worker(NO_ROUTE, async |m, node| m.fence(7, node).await).await;
    assert!(
        matches!(
            fenced,
            Ok(FenceReport::Fenced {
                sessions_ended: 2,
                ..
            })
        ),
        "{fenced:?}"
    );
    assert_eq!(asked, [OPERATION, EXEC]);
}

#[tokio::test]
async fn a_worker_that_denies_the_fence_is_sent_nothing_else() {
    let (refused, asked) = on_worker(DENIED, async |m, node| m.fence(7, node).await).await;
    assert!(
        matches!(
            &refused,
            Err(MemberScriptError::Command {
                source: CommandError::TurnedDown {
                    refusal: OperationRefusal::HostPolicy(_),
                    ..
                },
                ..
            })
        ),
        "{refused:?}"
    );
    assert_eq!(asked, [OPERATION]);
}

/// The guard's third call neither fences nor lifts a fence, so a worker
/// without the operation is reported as one to update.
#[tokio::test]
async fn an_ownership_repair_never_becomes_a_command() {
    let (refused, asked) =
        on_worker(NO_ROUTE, async |m, node| m.repair_rejoin(7, node).await).await;
    assert!(
        matches!(
            &refused,
            Err(MemberScriptError::Command {
                source: CommandError::TurnedDown {
                    refusal: OperationRefusal::AgentOutdated { .. },
                    ..
                },
                ..
            })
        ),
        "{refused:?}"
    );
    assert_eq!(asked, [OPERATION]);
}
