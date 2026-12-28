// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::services::test_support::*;
use crate::services::test_worker::{TestWorker, NO_ROUTE};
use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
use std::sync::Arc;
use temps_entities::orphaned_service_containers;

const REMOVED: (&str, &str) = (
    "200 OK",
    r#"{"success":true,"data":{"outcome":"removed"},"error":null}"#,
);
const VOLUME_LEFT: (&str, &str) = (
    "200 OK",
    r#"{"success":true,"data":{"outcome":"removed","volumes_left":"'postgres-orders-1_data' (in use)"},"error":null}"#,
);
const REPLACED: (&str, &str) = (
    "200 OK",
    r#"{"success":true,"data":{"outcome":"replaced","container_id":"4e34"},"error":null}"#,
);
const BROKEN: (&str, &str) = (
    "500 Internal Server Error",
    r#"{"success":false,"data":null,"error":"the daemon is restarting"}"#,
);

/// The failed attempt's data member `ordinal` on worker 3, in container
/// `0{ordinal}d0`.
fn left(ordinal: i32) -> service_members::Model {
    let mut member = service_member_model(100 + ordinal, ordinal, "replica");
    member.service_id = 7;
    member.node_id = Some(3);
    member.container_name = format!("postgres-orders-{ordinal}");
    member.container_id = Some(format!("0{ordinal}d0"));
    member
}

fn on(role: &str, node_id: Option<i32>) -> ClusterMemberRequest {
    ClusterMemberRequest {
        role: role.to_string(),
        node_id,
    }
}

/// Clear members 1 and 2 of the failed attempt from worker 3, whose agent
/// answers the removal of member 1 with `first` and removes member 2, for a
/// cluster whose data members go to `rebuilt_on`, with `reserved` as the records
/// there are by then. The result, and what was written.
async fn clear(
    first: (&'static str, &'static str),
    rebuilt_on: Option<i32>,
    reserved: Vec<orphaned_service_containers::Model>,
) -> (Result<(), ExternalServiceError>, Vec<String>) {
    let worker = TestWorker::answering(move |path| {
        if path.contains("postgres-orders-1") {
            first
        } else {
            REMOVED
        }
    })
    .await;
    let mut mock = MockDatabase::new(DatabaseBackend::Postgres);
    for _ in 0..2 {
        mock = mock
            .append_query_results([vec![worker.node.clone()]])
            .append_query_results([vec![worker.settings.clone()]]);
    }
    if rebuilt_on.is_none() {
        let mut service = encrypted_service_model(7, serde_json::json!({}));
        service.name = "orders".to_string();
        mock = mock.append_query_results([vec![service]]);
    }
    // The record of a container that is left, if one is written.
    if reserved.iter().any(|record| record.id == RECORDED) {
        mock = mock.append_query_results([reserved.clone()]);
    }
    let done = MockExecResult {
        last_insert_id: 0,
        rows_affected: 1,
    };
    let mock = mock.append_query_results([reserved]).append_exec_results([
        done.clone(),
        done.clone(),
        done,
    ]);
    let db = Arc::new(mock.into_connection());
    let manager = mock_service_manager_with_db(db.clone());
    let rebuilt = [
        on("monitor", None),
        on("primary", rebuilt_on),
        on("replica", rebuilt_on),
    ];
    let result = manager
        .clear_failed_attempt(7, &[left(1), left(2)], &rebuilt)
        .await;
    drop(manager);
    let paths = worker.asked();
    assert_eq!(
        paths,
        [
            "/agent/services/postgres-orders-1/containers/01d0",
            "/agent/services/postgres-orders-2/containers/02d0"
        ]
    );
    let written = Arc::try_unwrap(db)
        .expect("database released")
        .into_transaction_log()
        .iter()
        .flat_map(|transaction| transaction.statements())
        .map(ToString::to_string)
        .filter(|sql| {
            ["INSERT", "UPDATE", "DELETE"]
                .iter()
                .any(|w| sql.starts_with(w))
        })
        .collect();
    (result, written)
}

const RECORDED: i32 = 5;

fn record(id: i32, ordinal: i32) -> orphaned_service_containers::Model {
    orphaned_service_containers::Model {
        id,
        node_id: 3,
        container_name: format!("postgres-orders-{ordinal}"),
        container_id: None,
        service_id: None,
        attempts: 0,
        last_error: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

/// A container that is still there, or whose name another one has, stops a
/// Retry that needs the worker. The rows stay, that one with the ID it had, so
/// that the next Retry compares again. The one that was removed is not asked for
/// under its name once more.
#[tokio::test]
async fn a_retry_never_forgets_a_container_that_is_in_its_way() {
    for (answer, reason) in [
        (REPLACED, "belongs to another container"),
        (BROKEN, "the daemon is restarting"),
        (VOLUME_LEFT, "'postgres-orders-1_data' (in use)"),
    ] {
        let (result, written) = clear(answer, Some(3), Vec::new()).await;
        let error = result.expect_err("refused").to_string();
        assert!(error.contains(reason), "{error}");
        let [gone, failed] = &written[..] else {
            panic!("only the two updates: {written:?}");
        };
        assert!(gone.contains(GONE_CONTAINER_ID), "{gone}");
        // Member 1's container is gone too when only its volume is left.
        let ids = if answer == VOLUME_LEFT {
            "IN (101, 102)"
        } else {
            "IN (102)"
        };
        assert!(gone.contains(ids), "{gone}");
        assert!(failed.contains(r#""external_services""#), "{failed}");
        assert!(failed.contains("'failed'") && failed.contains("Retry again"));
    }
}

/// A Retry that leaves the worker goes on. What it could not remove there is
/// recorded with its ID, for no service, in the one transaction that deletes the
/// rows.
#[tokio::test]
async fn a_retry_that_leaves_a_worker_records_what_stays_on_it() {
    for (answer, id) in [(BROKEN, "'01d0'"), (VOLUME_LEFT, GONE_CONTAINER_ID)] {
        let (result, written) = clear(answer, None, vec![record(RECORDED, 1)]).await;
        result.expect("cleared");
        let [recorded, deleted] = &written[..] else {
            panic!("a record and the rows: {written:?}");
        };
        assert!(recorded.starts_with("INSERT"), "{recorded}");
        let values = recorded.split_once("VALUES").expect("values").1;
        assert!(
            values.contains("'postgres-orders-1'") && values.contains(id),
            "{recorded}"
        );
        assert!(!values.contains("postgres-orders-2"), "{recorded}");
        assert!(values.contains("NULL"), "for no service: {recorded}");
        assert!(deleted.starts_with(r#"DELETE FROM "service_members""#));
    }
    // This member's container is gone, and the other one is not Temps' to
    // record.
    let (result, written) = clear(REPLACED, None, Vec::new()).await;
    result.expect("cleared");
    assert_eq!(written.len(), 1, "{written:?}");
    assert!(written[0].starts_with("DELETE"));
}

/// An older agent cannot say whether the volume went with the container. The
/// Retry goes on, on the same worker, and does not give a data member's name to a
/// new one. The next Retry does not ask for that container by name again.
#[tokio::test]
async fn a_retry_reserves_the_name_of_a_volume_that_may_be_left() {
    const UNCHECKED: (&str, &str) = (
        "200 OK",
        r#"{"success":true,"data":"removed","error":null}"#,
    );
    let mut monitor = left(0);
    monitor.role = "monitor".to_string();
    monitor.container_name = "postgres-orders-monitor".to_string();
    let mut asked_before = left(1);
    asked_before.container_id = Some(GONE_CONTAINER_ID.to_string());
    for (leftover, requests) in [
        (vec![monitor, left(1)], 4),
        // A refused Retry marked this one.
        (vec![asked_before], 1),
    ] {
        let worker = TestWorker::answering(|path| {
            if path.contains("/containers/") {
                NO_ROUTE
            } else {
                UNCHECKED
            }
        })
        .await;
        let mut service = encrypted_service_model(7, serde_json::json!({}));
        service.name = "orders".to_string();
        let mut mock = MockDatabase::new(DatabaseBackend::Postgres);
        for _ in &leftover {
            mock = mock
                .append_query_results([vec![worker.node.clone()]])
                .append_query_results([vec![worker.settings.clone()]]);
        }
        let mock = mock
            .append_query_results([vec![service]])
            .append_query_results([vec![record(RECORDED, 1)]])
            .append_query_results([vec![record(RECORDED, 1)]])
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }]);
        let db = Arc::new(mock.into_connection());
        let manager = mock_service_manager_with_db(db.clone());
        manager
            .clear_failed_attempt(
                7,
                &leftover,
                &[on("monitor", Some(3)), on("primary", Some(3))],
            )
            .await
            .expect("an older agent does not stop it");
        drop(manager);
        assert_eq!(worker.asked().len(), requests, "{:?}", worker.asked());
        let recorded: Vec<String> = Arc::try_unwrap(db)
            .expect("database released")
            .into_transaction_log()
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(ToString::to_string)
            .filter(|sql| sql.starts_with("INSERT"))
            .collect();
        assert_eq!(recorded.len(), 1, "not the monitor's: {recorded:?}");
        assert!(
            recorded[0].contains("'postgres-orders-1'") && recorded[0].contains(GONE_CONTAINER_ID),
            "{recorded:?}"
        );
    }
}

/// The names the new cluster needs are counted beside the new records. When too
/// few are left the rows stay, with the layout the next Retry builds from.
#[tokio::test]
async fn a_retry_out_of_names_is_failed_again() {
    let taken = (1..9).map(|ordinal| record(RECORDED, ordinal)).collect();
    let (result, written) = clear(BROKEN, None, taken).await;
    let error = result.expect_err("no names");
    assert!(
        matches!(error, ExternalServiceError::ClusterPortsUnavailable { .. }),
        "{error:?}"
    );
    let failed = written.last().expect("an update");
    assert!(
        failed.starts_with(r#"UPDATE "external_services""#) && failed.contains("'failed'"),
        "{written:?}"
    );
}

/// The rows and the records on a real database: a Retry away from a worker that
/// does not answer, the names it then has, and the clean-up once the worker is
/// back.
#[tokio::test]
async fn what_a_retry_leaves_is_removed_once_the_worker_is_back() {
    use sea_orm::{ActiveModelTrait, ConnectionTrait, IntoActiveModel, Set};
    use temps_entities::{nodes, settings};

    let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Skipping: Docker unavailable: {error}");
            return;
        }
        Err(error) => panic!("test database setup failed: {error}"),
    };
    let db = test_db.db.clone();
    let manager = mock_service_manager_with_db(db.clone());
    let install = |worker: &TestWorker| {
        let (node, settings) = (worker.node.clone(), worker.settings.clone());
        let db = db.clone();
        async move {
            db.execute_unprepared("DELETE FROM settings").await.unwrap();
            settings::Entity::insert(settings.into_active_model().reset_all())
                .exec(db.as_ref())
                .await
                .expect("settings");
            let node = node.into_active_model().reset_all();
            match nodes::Entity::find_by_id(3).one(db.as_ref()).await.unwrap() {
                Some(_) => node.update(db.as_ref()).await.expect("the node"),
                None => node.insert(db.as_ref()).await.expect("the node"),
            };
        }
    };
    let silent = TestWorker::answering(|_| BROKEN).await;
    install(&silent).await;
    let service = external_services::ActiveModel {
        name: Set("orders".to_string()),
        service_type: Set("postgres".to_string()),
        status: Set("creating".to_string()),
        topology: Set("cluster".to_string()),
        ..Default::default()
    };
    let service = service.insert(db.as_ref()).await.expect("a service");
    let mut monitor = left(0);
    monitor.role = "monitor".to_string();
    monitor.container_name = "postgres-orders-monitor".to_string();
    let mut leftover = Vec::new();
    for mut member in [monitor, left(1)] {
        member.service_id = service.id;
        let mut row = member.into_active_model().reset_all();
        row.id = sea_orm::ActiveValue::NotSet;
        leftover.push(row.insert(db.as_ref()).await.expect("a member"));
    }
    let members = || async {
        service_members::Entity::find()
            .all(db.as_ref())
            .await
            .expect("members")
    };
    let records = || async {
        orphaned_service_containers::Entity::find()
            .all(db.as_ref())
            .await
            .expect("records")
    };

    // The same layout again: refused, with nothing forgotten.
    let same = [on("monitor", Some(3)), on("primary", Some(3))];
    manager
        .clear_failed_attempt(service.id, &leftover, &same)
        .await
        .expect_err("the worker does not answer");
    assert_eq!(members().await, leftover);
    assert!(records().await.is_empty());
    let refused = external_services::Entity::find_by_id(service.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("the service");
    assert_eq!(refused.status, "failed");
    assert!(refused.error_message.unwrap().contains("Retry again"));

    // Away from that worker.
    let elsewhere = [on("monitor", None), on("primary", None)];
    manager
        .clear_failed_attempt(service.id, &leftover, &elsewhere)
        .await
        .expect("cleared");
    assert!(members().await.is_empty());
    let left_there = records().await;
    let mut ids: Vec<_> = left_there
        .iter()
        .map(|record| (record.service_id, record.container_id.as_deref()))
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, [(None, Some("00d0")), (None, Some("01d0"))]);
    let ordinals = |members: [ClusterMemberRequest; 2]| {
        let db = db.clone();
        async move {
            ExternalServiceManager::new_cluster_ordinals(
                db.as_ref(),
                service.id,
                "orders",
                &members,
            )
            .await
        }
    };
    assert_eq!(ordinals(elsewhere.clone()).await.unwrap(), [0, 2]);
    ordinals(same.clone())
        .await
        .expect_err("the old monitor is still on that worker");

    // Back, with an agent that can compare.
    let back = TestWorker::answering(|_| REMOVED).await;
    install(&back).await;
    for record in &left_there {
        manager
            .remove_orphaned_container(record)
            .await
            .expect("removed");
    }
    assert!(records().await.is_empty());
    assert_eq!(ordinals(same).await.unwrap(), [0, 1]);
}

/// A member whose container an earlier try removed is not asked for by name on
/// an agent that cannot take an ID.
#[tokio::test]
async fn an_older_agent_is_not_asked_again_for_a_container_that_is_gone() {
    let worker = TestWorker::answering(|_| NO_ROUTE).await;
    let mock = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![worker.node.clone()]])
        .append_query_results([vec![worker.settings.clone()]]);
    let removed = mock_service_manager_with_db(Arc::new(mock.into_connection()))
        .remove_container_of_member(Some(3), "postgres-orders-1", Some(GONE_CONTAINER_ID))
        .await
        .expect("nothing left to remove");
    assert_eq!(removed, RemovedContainer::VolumesNotReported);
    assert_eq!(worker.asked().len(), 1, "{:?}", worker.asked());
}

/// A caller that hangs up while the worker is asked does not stop the Retry
/// between the containers and their rows, nor before the rebuild.
#[tokio::test]
async fn a_retry_whose_caller_hangs_up_goes_on() {
    let worker = TestWorker::answering(|_| REMOVED).await;
    let mut service = encrypted_service_model(7, serde_json::json!({}));
    service.name = "orders".to_string();
    service.topology = "cluster".to_string();
    service.status = "failed".to_string();
    let no_records = Vec::<orphaned_service_containers::Model>::new;
    let done = MockExecResult {
        last_insert_id: 0,
        rows_affected: 1,
    };
    let mock = MockDatabase::new(DatabaseBackend::Postgres)
        // The claim.
        .append_query_results([vec![service.clone()]])
        .append_query_results([Vec::<temps_entities::restore_runs::Model>::new()])
        .append_query_results([vec![left(1)]])
        .append_query_results([no_records()])
        .append_query_results([vec![service.clone()]])
        // The clean-up.
        .append_query_results([vec![worker.node.clone()]])
        .append_query_results([vec![worker.settings.clone()]])
        .append_query_results([vec![service]])
        .append_query_results([no_records()])
        // The rebuild ends at its first read.
        .append_query_errors([sea_orm::DbErr::Custom("rebuild".to_string())])
        .append_exec_results([done.clone(), done]);
    let mut db = Arc::new(mock.into_connection());
    let manager = mock_service_manager_with_db(db.clone());
    tokio::select! {
        biased;
        () = async {
            while worker.asked().is_empty() {
                tokio::task::yield_now().await;
            }
        } => {}
        ended = manager.retry_cluster(7, &[]) => panic!("before the worker was asked: {ended:?}"),
    }
    drop(manager);

    // The Retry holds the database until it has ended.
    let mut log = None;
    for _ in 0..500 {
        match Arc::try_unwrap(db) {
            Ok(released) => {
                log = Some(released.into_transaction_log());
                break;
            }
            Err(held) => db = held,
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let written: Vec<String> = log
        .expect("the Retry ends")
        .iter()
        .flat_map(|transaction| transaction.statements())
        .map(ToString::to_string)
        .filter(|sql| sql.starts_with("UPDATE") || sql.starts_with("DELETE"))
        .collect();
    let [.., deleted, failed] = &written[..] else {
        panic!("{written:?}");
    };
    assert!(
        deleted.starts_with(r#"DELETE FROM "service_members""#),
        "{written:?}"
    );
    assert!(
        failed.starts_with(r#"UPDATE "external_services""#) && failed.contains("rebuild"),
        "the rebuild was started, and its end recorded: {written:?}"
    );
}
