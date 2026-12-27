// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::services::test_support::*;
use crate::services::test_worker::{TestWorker, NO_ROUTE};
use crate::services::ExternalServiceError;
use axum::http::{Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::Utc;
use sea_orm::{DatabaseBackend, DbErr, MockDatabase, MockExecResult};
use serde_json::json;
use std::sync::{Arc, Mutex};

const NAME: &str = "postgres-orders-2";
const BY_NAME: &str = "/agent/services/postgres-orders-2";
const BY_ID: &str = "/agent/services/postgres-orders-2/containers/01d0";

const REMOVED: (&str, &str) = (
    "200 OK",
    r#"{"success":true,"data":{"outcome":"removed"},"error":null}"#,
);
const ABSENT: (&str, &str) = (
    "200 OK",
    r#"{"success":true,"data":{"outcome":"absent"},"error":null}"#,
);
const VOLUME_LEFT: (&str, &str) = (
    "200 OK",
    r#"{"success":true,"data":{"outcome":"absent","volumes_left":"'postgres-orders-2_data' (in use)"},"error":null}"#,
);
const REPLACED: (&str, &str) = (
    "200 OK",
    r#"{"success":true,"data":{"outcome":"replaced","container_id":"4e34"},"error":null}"#,
);
const BUSY: (&str, &str) = (
    "409 Conflict",
    r#"{"success":false,"data":null,"error":"a create is still running"}"#,
);
const REMOVED_BY_NAME: (&str, &str) = (
    "200 OK",
    r#"{"success":true,"data":"removed","error":null}"#,
);
const BROKEN: (&str, &str) = (
    "500 Internal Server Error",
    r#"{"success":false,"data":null,"error":"the daemon is restarting"}"#,
);

/// An agent that answers a removal by ID with `by_id`, and one by name.
async fn worker(by_id: (&'static str, &'static str)) -> TestWorker {
    TestWorker::answering(move |path| match path {
        BY_ID => by_id,
        BY_NAME => REMOVED_BY_NAME,
        _ => BROKEN,
    })
    .await
}

/// The reads of a client for `worker`.
fn client_reads(mock: MockDatabase, worker: &TestWorker) -> MockDatabase {
    mock.append_query_results([vec![worker.node.clone()]])
        .append_query_results([vec![worker.settings.clone()]])
}

/// Remove the member's container, known as `container_id`, from `worker`.
async fn remove_member(
    worker: &TestWorker,
    container_id: Option<&str>,
) -> Result<RemovedContainer, MemberStepError> {
    let mock = client_reads(MockDatabase::new(DatabaseBackend::Postgres), worker);
    mock_service_manager_with_db(Arc::new(mock.into_connection()))
        .remove_container_of_member(Some(3), NAME, container_id)
        .await
}

fn gone(volumes_left: Option<&str>) -> RemovedContainer {
    RemovedContainer::Gone {
        volumes_left: volumes_left.map(str::to_string),
    }
}

#[tokio::test]
async fn a_member_is_removed_by_the_id_temps_knows() {
    for (answer, left) in [
        (REMOVED, None),
        (ABSENT, None),
        (VOLUME_LEFT, Some("'postgres-orders-2_data' (in use)")),
    ] {
        let worker = worker(answer).await;
        assert_eq!(
            remove_member(&worker, Some("01d0")).await.unwrap(),
            gone(left)
        );
        assert_eq!(worker.asked(), [BY_ID]);
    }

    let replaced = worker(REPLACED).await;
    let error = remove_member(&replaced, Some("01d0")).await.unwrap_err();
    assert!(
        matches!(
            &error,
            MemberStepError::Replaced { container_name, place, container_id }
                if container_name == NAME && place == "node 3" && container_id == "4e34"
        ),
        "{error:?}"
    );
    assert_eq!(replaced.asked(), [BY_ID], "not asked again by name");
}

/// Without an ID there is only the name to ask by, as there always was.
#[tokio::test]
async fn a_member_without_a_known_id_is_removed_by_name() {
    for unknown in [None, Some("")] {
        let worker = worker(BROKEN).await;
        assert_eq!(remove_member(&worker, unknown).await.unwrap(), gone(None));
        assert_eq!(worker.asked(), [BY_NAME]);
    }
}

/// An operator's removal works on a worker that is not updated yet. A worker
/// that knows the route and refuses is not asked by name.
#[tokio::test]
async fn only_an_agent_without_the_route_is_asked_for_a_member_by_name() {
    for old_agent in [NO_ROUTE, ("404 Not Found", "")] {
        let worker = worker(old_agent).await;
        assert_eq!(
            remove_member(&worker, Some("01d0")).await.unwrap(),
            gone(None)
        );
        assert_eq!(worker.asked(), [BY_ID, BY_NAME]);
    }
    for refusal in [BUSY, BROKEN] {
        let worker = worker(refusal).await;
        remove_member(&worker, Some("01d0"))
            .await
            .expect_err("kept");
        assert_eq!(worker.asked(), [BY_ID]);
    }
}

fn orphan(container_id: Option<&str>) -> orphaned_service_containers::Model {
    orphaned_service_containers::Model {
        id: 5,
        node_id: 3,
        container_name: NAME.to_string(),
        container_id: container_id.map(str::to_string),
        // Its service is gone, so no monitor is asked about it.
        service_id: None,
        attempts: 0,
        last_error: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

/// Clean up `orphan` on `worker`. The result, and the statements that deleted
/// the record.
async fn clean_up(
    worker: &TestWorker,
    orphan: &orphaned_service_containers::Model,
    delete: Result<(), DbErr>,
) -> (Result<(), MemberStepError>, Vec<String>) {
    let nobody = Vec::<temps_entities::service_members::Model>::new;
    let mock = MockDatabase::new(DatabaseBackend::Postgres)
        // Who holds the name, before and after the monitor.
        .append_query_results([nobody(), nobody()]);
    let mock = client_reads(mock, worker);
    let mock = match delete {
        Ok(()) => mock.append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }]),
        Err(error) => mock.append_exec_errors([error]),
    };
    let db = Arc::new(mock.into_connection());
    let manager = mock_service_manager_with_db(db.clone());
    let result = manager.remove_orphaned_container(orphan).await;
    drop(manager);
    let deletes = Arc::try_unwrap(db)
        .expect("database released")
        .into_transaction_log()
        .iter()
        .flat_map(|transaction| transaction.statements())
        .map(ToString::to_string)
        .filter(|sql| sql.starts_with("DELETE"))
        .collect();
    (result, deletes)
}

/// The recorded container is gone: removed now, or earlier, or its name is
/// already another container's. The record is closed, only as it was read.
#[tokio::test]
async fn a_record_is_closed_once_its_own_container_is_gone() {
    for answer in [REMOVED, ABSENT, REPLACED] {
        let worker = worker(answer).await;
        let orphan = orphan(Some("01d0"));
        let (result, deletes) = clean_up(&worker, &orphan, Ok(())).await;
        result.expect("closed");
        assert_eq!(worker.asked(), [BY_ID]);
        assert_eq!(deletes.len(), 1, "{deletes:?}");
        assert!(
            deletes[0].contains(r#""id" = 5"#) && deletes[0].contains(r#""updated_at" = "#),
            "{deletes:?}"
        );
    }
}

/// An agent that cannot compare is never asked by name for a container whose
/// ID is known: the record waits for its update and says so.
#[tokio::test]
async fn a_record_waits_for_an_agent_that_cannot_compare() {
    let worker = worker(NO_ROUTE).await;
    let (result, deletes) = clean_up(&worker, &orphan(Some("01d0")), Ok(())).await;
    let error = result.expect_err("kept");
    assert!(
        matches!(&error, MemberStepError::AgentCannotCompare { container_name, .. }
            if container_name == NAME),
        "{error:?}"
    );
    assert!(error.to_string().contains("agent is updated"), "{error}");
    assert_eq!(worker.asked(), [BY_ID]);
    assert!(deletes.is_empty(), "{deletes:?}");
}

/// A record from before the ID was kept is cleaned up by name, by any agent.
#[tokio::test]
async fn a_record_without_an_id_is_cleaned_up_by_name() {
    let worker = worker(NO_ROUTE).await;
    let (result, deletes) = clean_up(&worker, &orphan(None), Ok(())).await;
    result.expect("closed");
    assert_eq!(worker.asked(), [BY_NAME]);
    assert_eq!(deletes.len(), 1, "{deletes:?}");
}

/// The volume still has to go, a create is running, or the agent failed: the
/// record stays for the next try.
#[tokio::test]
async fn a_record_is_kept_while_something_is_left() {
    for (answer, reason) in [
        (VOLUME_LEFT, "postgres-orders-2_data"),
        (BUSY, "still running"),
        (BROKEN, "restarting"),
    ] {
        let worker = worker(answer).await;
        let (result, deletes) = clean_up(&worker, &orphan(Some("01d0")), Ok(())).await;
        let error = result.expect_err("kept").to_string();
        assert!(error.contains(reason), "{error}");
        assert!(deletes.is_empty(), "{deletes:?}");
    }
}

#[tokio::test]
async fn a_database_error_removes_nothing_or_keeps_the_record() {
    // Who holds the name cannot be read: the node is not asked.
    let worker_unasked = worker(REMOVED).await;
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_errors([DbErr::Custom("reset".to_string())])
        .into_connection();
    let error = mock_service_manager_with_db(Arc::new(db))
        .remove_orphaned_container(&orphan(Some("01d0")))
        .await
        .expect_err("kept");
    assert!(
        matches!(
            error,
            MemberStepError::Service(ExternalServiceError::DatabaseError { .. })
        ),
        "{error:?}"
    );
    assert!(worker_unasked.asked().is_empty());

    // The record cannot be deleted: reported, and tried again later.
    let worker = worker(ABSENT).await;
    let failed = Err(DbErr::Custom("reset".to_string()));
    let (result, _) = clean_up(&worker, &orphan(Some("01d0")), failed).await;
    assert!(result.unwrap_err().to_string().contains("reset"));
}

/// A manager whose own Docker answers the look-up of any container with
/// `look_up`, one with ID `01d0`, and its removal with `remove`. And what that
/// daemon was asked to change.
async fn local_manager(
    look_up: StatusCode,
    remove: StatusCode,
) -> (ExternalServiceManager, Arc<Mutex<Vec<String>>>) {
    let changes = Arc::new(Mutex::new(Vec::new()));
    let log = changes.clone();
    let daemon = move |method: Method, uri: Uri| {
        let log = log.clone();
        async move {
            let path = uri.path().trim_start_matches('/');
            let failed = |status: StatusCode| -> Response {
                (status, Json(json!({ "message": "stub" }))).into_response()
            };
            if method == Method::GET {
                return if look_up == StatusCode::OK {
                    let mounts = json!([{ "Type": "volume", "Name": format!("{NAME}_data") }]);
                    let name = format!("/{NAME}");
                    Json(json!({ "Id": "01d0", "Name": name, "Mounts": mounts })).into_response()
                } else {
                    failed(look_up)
                };
            }
            log.lock().unwrap().push(format!("{method} {path}"));
            if method == Method::DELETE && path.starts_with("containers/") {
                return match remove {
                    StatusCode::NO_CONTENT => remove.into_response(),
                    error => failed(error),
                };
            }
            StatusCode::NO_CONTENT.into_response()
        }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    // Ends with the test's runtime.
    tokio::spawn(async move {
        axum::serve(listener, axum::Router::new().fallback(daemon))
            .await
            .unwrap();
    });
    let docker = bollard::Docker::connect_with_http(
        &format!("http://{address}"),
        5,
        bollard::API_DEFAULT_VERSION,
    )
    .unwrap();
    let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
    let manager = ExternalServiceManager::new(
        db.clone(),
        Arc::new(temps_core::EncryptionService::new_from_password(
            "service-parameter-reveal-test",
        )),
        Arc::new(docker),
        Arc::new(temps_dns::DnsRegistry::new(db)),
    );
    (manager, changes)
}

/// This server's own Docker compares the ID too, and names the container by
/// it afterwards.
#[tokio::test]
async fn a_local_member_is_removed_only_as_the_container_it_is() {
    let volume = format!("DELETE volumes/{NAME}_data");
    let (manager, changes) = local_manager(StatusCode::OK, StatusCode::NO_CONTENT).await;
    for id in [Some("01d0"), None] {
        let removed = manager.remove_container_of_member(None, NAME, id).await;
        assert_eq!(removed.unwrap(), gone(None));
        assert_eq!(
            std::mem::take(&mut *changes.lock().unwrap()),
            [
                "POST containers/01d0/stop",
                "DELETE containers/01d0",
                volume.as_str()
            ]
        );
    }
    let error = manager
        .remove_container_of_member(None, NAME, Some("4e34"))
        .await
        .expect_err("another container's name");
    assert!(
        matches!(&error, MemberStepError::Replaced { container_id, .. } if container_id == "01d0"),
        "{error:?}"
    );
    assert!(changes.lock().unwrap().is_empty());
}

/// A local container is gone when Docker removed it or has no such container;
/// any other failure leaves it possibly running, and its data alone.
#[tokio::test]
async fn a_local_container_is_gone_only_when_removed_or_missing() {
    let volume = format!("DELETE volumes/{NAME}_data");
    for id in [Some("01d0"), None] {
        let (manager, changes) = local_manager(StatusCode::NOT_FOUND, StatusCode::NOT_FOUND).await;
        let removed = manager.remove_container_of_member(None, NAME, id).await;
        assert_eq!(removed.unwrap(), gone(None));
        assert_eq!(*changes.lock().unwrap(), [volume.as_str()]);

        for (look_up, remove) in [
            (StatusCode::INTERNAL_SERVER_ERROR, StatusCode::NO_CONTENT),
            (StatusCode::OK, StatusCode::CONFLICT),
            (StatusCode::OK, StatusCode::INTERNAL_SERVER_ERROR),
        ] {
            let (manager, changes) = local_manager(look_up, remove).await;
            let error = manager
                .remove_container_of_member(None, NAME, id)
                .await
                .expect_err("possibly running");
            assert!(matches!(error, MemberStepError::Remove(_)), "{error:?}");
            assert!(!changes.lock().unwrap().contains(&volume));
        }
    }
}
