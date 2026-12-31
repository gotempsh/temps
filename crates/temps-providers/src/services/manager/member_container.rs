// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Removing the container of a cluster member, with its data volume, from the
//! host it is on.
//!
//! A member's container is known by Docker's ID of it
//! (`service_members.container_id`), which no other container ever has. Its
//! name is not enough: a container created since may have taken it, and the
//! data volume with it. Where the ID is known the name's container is compared
//! with it first (see [`temps_service_protocol::removal`]).
//!
//! It is not known for a member whose create answer was lost, nor for a
//! clean-up recorded before the ID was. Those go by name, and what keeps that
//! safe is that nothing else takes the name meanwhile: a member's row holds it,
//! and so does a clean-up's record ([`ExternalServiceManager::next_member_ordinal`],
//! [`ExternalServiceManager::new_cluster_ordinals`]).
//!
//! An agent from before it reported a data volume it could not remove answers
//! only that the container is gone. The volume may still be there with the old
//! member's identity, so its name is not free yet: a record keeps it, with
//! [`GONE_CONTAINER_ID`], until an updated agent has cleared the volume. That
//! agent is asked by ID, and the older one never again: by then the name may be
//! another service's.

use temps_entities::orphaned_service_containers;
use temps_service_protocol::removal::{self, ContainerRemoval, GONE_CONTAINER_ID};
use tracing::warn;

use super::cluster_members::MemberStepError;
use crate::remote_service_client::{AgentSupport, Removed};
use crate::services::ExternalServiceManager;

/// What a removal left of a member's container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RemovedContainer {
    /// Nothing, or the data volumes named here, each with the reason.
    Gone { volumes_left: Option<String> },
    /// The container is gone. Its node's agent is too old to say whether a data
    /// volume is left.
    VolumesNotReported,
    /// The member is on this host, and this process has no Docker daemon.
    NoLocalDaemon,
}

impl From<Removed> for RemovedContainer {
    fn from(removed: Removed) -> Self {
        match removed {
            Removed::Completely => Self::Gone { volumes_left: None },
            Removed::KeepingVolumes(volumes) => Self::Gone {
                volumes_left: Some(volumes),
            },
            Removed::VolumesUnchecked => Self::VolumesNotReported,
        }
    }
}

/// What a clean-up found of a recorded container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RecordedRemoval {
    Reported(ContainerRemoval),
    /// See [`RemovedContainer::VolumesNotReported`].
    VolumesNotReported,
}

/// `id`, unless it is empty, as a create that reported none stored it.
pub(super) fn known(id: Option<&str>) -> Option<&str> {
    id.filter(|id| !id.is_empty())
}

impl ExternalServiceManager {
    /// Remove container `name` of a member on worker `node_id`, or on this
    /// host, and its data volume. With a `container_id`, only while the name is
    /// still that container's: [`MemberStepError::Replaced`] otherwise, with
    /// nothing touched.
    ///
    /// An agent too old to compare is asked by name. This is for a member whose
    /// row holds the name, or did until this very request: an operator's removal
    /// has to work before every worker is updated. Not for one whose container
    /// is gone already ([`GONE_CONTAINER_ID`]).
    pub(crate) async fn remove_container_of_member(
        &self,
        node_id: Option<i32>,
        name: &str,
        container_id: Option<&str>,
    ) -> Result<RemovedContainer, MemberStepError> {
        let container_id = known(container_id);
        let (removed, place) = if let Some(node_id) = node_id {
            let client = self.get_remote_client(node_id).await?;
            let removed = match container_id {
                None => return Ok(client.remove_container_by_name(name).await?.into()),
                Some(id) => match client.remove_container_by_id(name, id).await? {
                    AgentSupport::Supported(removed) => removed,
                    // Its container is gone already, so the name is not its own.
                    AgentSupport::Unsupported if id == GONE_CONTAINER_ID => {
                        return Ok(RemovedContainer::VolumesNotReported)
                    }
                    AgentSupport::Unsupported => {
                        warn!(
                            node = %client.node_name(),
                            container = %name,
                            "The node's agent cannot check which container it removes: asking it \
                             by name. Update the node's agent"
                        );
                        return Ok(client.remove_container_by_name(name).await?.into());
                    }
                },
            };
            (removed, format!("node {node_id}"))
        } else {
            let Some(docker) = self.docker.get() else {
                return Ok(RemovedContainer::NoLocalDaemon);
            };
            let removed =
                removal::remove_service_container(docker, name, container_id, || {}).await?;
            (removed, "this server".to_string())
        };
        match removed {
            ContainerRemoval::Removed { volumes_left }
            | ContainerRemoval::Absent { volumes_left } => {
                Ok(RemovedContainer::Gone { volumes_left })
            }
            ContainerRemoval::Replaced { container_id } => Err(MemberStepError::Replaced {
                container_name: name.to_string(),
                place,
                container_id,
            }),
        }
    }

    /// Remove recorded container `orphan` and its data volume from its node.
    ///
    /// Nobody asked for this one just now and no member holds its name, so
    /// unlike [`Self::remove_container_of_member`] an agent too old to compare
    /// the ID is not asked by name: the record waits for its update. So does one
    /// of a container that such an agent removed already ([`GONE_CONTAINER_ID`]).
    pub(super) async fn remove_recorded_container(
        &self,
        orphan: &orphaned_service_containers::Model,
    ) -> Result<RecordedRemoval, MemberStepError> {
        let client = self.get_remote_client(orphan.node_id).await?;
        let name = &orphan.container_name;
        let Some(id) = known(orphan.container_id.as_deref()) else {
            return Ok(match client.remove_container_by_name(name).await? {
                Removed::Completely => {
                    RecordedRemoval::Reported(ContainerRemoval::Removed { volumes_left: None })
                }
                Removed::KeepingVolumes(volumes) => {
                    RecordedRemoval::Reported(ContainerRemoval::Removed {
                        volumes_left: Some(volumes),
                    })
                }
                Removed::VolumesUnchecked => RecordedRemoval::VolumesNotReported,
            });
        };
        match client.remove_container_by_id(name, id).await? {
            AgentSupport::Supported(removed) => Ok(RecordedRemoval::Reported(removed)),
            AgentSupport::Unsupported if id == GONE_CONTAINER_ID => {
                Ok(RecordedRemoval::VolumesNotReported)
            }
            AgentSupport::Unsupported => Err(MemberStepError::AgentCannotCompare {
                node: client.node_name().to_string(),
                container_name: name.clone(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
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
        r#"{"success":true,"data":"removed with its data volumes","error":null}"#,
    );
    /// From an agent too old to say whether a data volume is left.
    const REMOVED_UNCHECKED: (&str, &str) = (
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

    /// An agent that only says that the container is gone is not asked again under
    /// the name, and its answer is not taken for one about the data volume.
    #[tokio::test]
    async fn an_older_agents_removal_leaves_the_volume_open() {
        let worker = TestWorker::answering(|path| match path {
            BY_NAME => REMOVED_UNCHECKED,
            _ => NO_ROUTE,
        })
        .await;
        assert_eq!(
            remove_member(&worker, Some("01d0")).await.unwrap(),
            RemovedContainer::VolumesNotReported
        );
        assert_eq!(worker.asked(), [BY_ID, BY_NAME]);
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
            // Which member holds the name, before and after the monitor, and
            // which other service.
            .append_query_results([nobody(), nobody(), nobody()]);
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

    /// An older agent removes the container of a record without an ID, and cannot say
    /// whether the volume went too. The record stays and keeps the name reserved. No
    /// later pass asks under the name again, which may be another service's by then:
    /// only an agent that takes an ID is asked, for the volume alone. Once that one
    /// confirms it, or finds the name taken, the record is closed and the name free.
    #[tokio::test]
    async fn a_name_stays_reserved_until_the_agent_can_say_the_volume_is_gone() {
        use sea_orm::{ActiveModelTrait, ConnectionTrait, EntityTrait, IntoActiveModel};
        use temps_entities::{nodes, orphaned_service_containers::Entity as Records, settings};

        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping: Docker unavailable: {error}");
                return;
            }
            Err(error) => panic!("test database setup failed: {error}"),
        };
        let db = test_db.db.clone();
        // This server's Docker has neither a container nor a volume.
        let docker = temps_docker_capture::FakeDocker::start()
            .await
            .expect("a fake Docker daemon");
        let manager = ExternalServiceManager::new(
            db.clone(),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "service-parameter-reveal-test",
            )),
            Arc::new(docker.docker()),
            Arc::new(temps_dns::DnsRegistry::new(db.clone())),
        );
        // Points node 3 at `worker`, as an update of its agent would.
        let install = |worker: &TestWorker| {
            let (node, settings) = (worker.node.clone(), worker.settings.clone());
            let db = db.clone();
            async move {
                db.execute_unprepared("DELETE FROM settings").await.unwrap();
                let settings = settings.into_active_model().reset_all();
                settings::Entity::insert(settings)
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
        let record = || async { Records::find().one(db.as_ref()).await.expect("a read") };
        let next_ordinal = || async {
            let mut first = service_member_model(1, 1, "replica");
            first.container_name = "postgres-orders-1".to_string();
            manager
                .next_member_ordinal(7, "orders", None, &[first])
                .await
                .expect("an ordinal")
        };
        let gone = format!("{BY_NAME}/containers/{GONE_CONTAINER_ID}");

        for confirmed in [ABSENT, REPLACED] {
            let older = TestWorker::answering(|path| match path {
                BY_NAME => REMOVED_UNCHECKED,
                _ => NO_ROUTE,
            })
            .await;
            install(&older).await;
            orphan(None)
                .into_active_model()
                .reset_all()
                .insert(db.as_ref())
                .await
                .expect("a record");
            for pass in ["removes the container", "finds the agent as old"] {
                let left = record().await.expect("still recorded");
                let error = manager
                    .remove_orphaned_container(&left)
                    .await
                    .expect_err(pass);
                assert!(
                    matches!(error, MemberStepError::VolumesNotReported { .. }),
                    "{pass}: {error:?}"
                );
                assert_eq!(next_ordinal().await, 3, "{pass}: the name is reserved");
            }
            assert_eq!(older.asked(), [BY_NAME, gone.as_str()]);

            let updated = TestWorker::answering(move |_| confirmed).await;
            install(&updated).await;
            let left = record().await.expect("still recorded");
            manager
                .remove_orphaned_container(&left)
                .await
                .expect("confirmed");
            assert_eq!(updated.asked(), [gone.as_str()]);
            assert_eq!(record().await, None);
            assert_eq!(next_ordinal().await, 2, "the name is free again");
        }
    }

    /// A record without an ID whose container is gone, while the volume is left or
    /// may be: the next pass asks for the volume, and never again under the name.
    #[tokio::test]
    async fn a_volume_that_may_be_left_is_not_asked_for_by_name() {
        const KEPT: (&str, &str) = (
            "200 OK",
            r#"{"success":true,"data":"removed, but data volumes are left: 'postgres-orders-2_data' (in use)","error":null}"#,
        );
        for answer in [KEPT, REMOVED_UNCHECKED] {
            let worker = TestWorker::answering(move |_| answer).await;
            let nobody = Vec::<temps_entities::service_members::Model>::new;
            let mock = MockDatabase::new(DatabaseBackend::Postgres).append_query_results([
                nobody(),
                nobody(),
                nobody(),
            ]);
            let mock = client_reads(mock, &worker).append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }]);
            let db = Arc::new(mock.into_connection());
            let manager = mock_service_manager_with_db(db.clone());
            let error = manager
                .remove_orphaned_container(&orphan(None))
                .await
                .expect_err("kept");
            assert_eq!(
                matches!(error, MemberStepError::VolumesLeft { .. }),
                answer == KEPT,
                "{error:?}"
            );
            assert_eq!(worker.asked(), [BY_NAME]);
            drop(manager);
            let log = Arc::try_unwrap(db)
                .expect("database released")
                .into_transaction_log();
            let marked = log
                .iter()
                .flat_map(|transaction| transaction.statements())
                .map(ToString::to_string)
                .any(|sql| sql.starts_with("UPDATE") && sql.contains(GONE_CONTAINER_ID));
            assert!(marked, "{answer:?}: {log:?}");
        }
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
                        Json(json!({ "Id": "01d0", "Name": name, "Mounts": mounts }))
                            .into_response()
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
            let (manager, changes) =
                local_manager(StatusCode::NOT_FOUND, StatusCode::NOT_FOUND).await;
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
}
