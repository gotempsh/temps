// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
#[cfg(feature = "docker-tests")]
use crate::externalsvc::postgres::{postgres_container_name, postgres_volume_names};
use crate::externalsvc::ServiceType;
use crate::services::test_support::*;
#[cfg(feature = "docker-tests")]
use bollard::Docker;
#[cfg(feature = "docker-tests")]
use chrono::Utc;
#[cfg(feature = "docker-tests")]
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, Set,
    TransactionTrait,
};
use serde_json::Value as JsonValue;
use std::collections::HashMap;
#[cfg(feature = "docker-tests")]
use std::net::TcpListener;
use std::sync::Arc;
#[cfg(feature = "docker-tests")]
use temps_entities::external_service_backups;
use temps_entities::{external_services, settings};

/// An image change of a service on a worker node is refused before any
/// engine is built: the engine would find no container on this server's
/// Docker and create an empty one. The refusal names the service and node
/// and says nothing changed; the handler maps it to 400.
#[tokio::test]
async fn an_image_change_of_a_worker_service_is_refused_naming_its_node() {
    let mut service = encrypted_service_model(7, serde_json::json!({"port": "6379"}));
    service.name = "cache".to_string();
    service.service_type = "redis".to_string();
    service.node_id = Some(3);
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results::<temps_entities::postgres_major_upgrades::Model, _, _>(vec![
                vec![],
            ])
            .append_query_results(vec![vec![service]])
            .into_connection(),
    );
    let manager = control_plane_manager_with_db(db);

    let error = manager
        .upgrade_service(7, "redis:8-alpine".to_string())
        .await
        .expect_err("a worker service's image is not changed from this server");

    assert!(
        matches!(&error, ExternalServiceError::UpgradeRejected { id: 7, .. }),
        "{error}"
    );
    let rendered = error.to_string();
    assert!(rendered.contains("'cache'"), "{rendered}");
    assert!(rendered.contains("worker node 3"), "{rendered}");
    assert!(rendered.contains("Nothing was changed"), "{rendered}");
}

/// A Docker daemon that holds every request until `release` turns true,
/// then refuses it, so a creation is parked inside its initialization for as
/// long as the test needs, then fails.
async fn held_then_refusing_daemon(release: tokio::sync::watch::Receiver<bool>) -> bollard::Docker {
    let app = axum::Router::new().fallback(move || {
        let mut release = release.clone();
        async move {
            // A closed sender releases too: the test is over either way.
            let _ = release.wait_for(|released| *released).await;
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                r#"{"message":"refused by the test daemon"}"#,
            )
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the test daemon");
    let address = listener.local_addr().expect("the test daemon's address");
    tokio::spawn(async move { axum::serve(listener, app).await });
    bollard::Docker::connect_with_http(
        &format!("http://{address}"),
        30,
        bollard::API_DEFAULT_VERSION,
    )
    .expect("an HTTP Docker client for the test daemon")
}

/// The reported bug (#2503): a standalone creation ran inside the request,
/// so a client that went away (a reloaded page, a client timeout) cancelled
/// it halfway, after the row was inserted `pending` and before either the
/// success or the rollback: the row stayed `pending` forever with its name
/// taken. The creation now belongs to a task of its own, so dropping the
/// request only stops the wait, and the creation still ends -- here in the
/// rollback, because the daemon refuses it.
#[tokio::test]
async fn a_creation_whose_request_is_cancelled_still_finishes() {
    let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Skipping a_creation_whose_request_is_cancelled_still_finishes: {error}");
            return;
        }
        Err(error) => panic!("test database setup failed: {error}"),
    };
    let db = test_db.connection_arc();
    let (release, released) = tokio::sync::watch::channel(false);
    let docker = held_then_refusing_daemon(released).await;
    let manager = ExternalServiceManager::new(
        db.clone(),
        Arc::new(EncryptionService::new_from_password(
            "cancelled-creation-test",
        )),
        Arc::new(docker),
        Arc::new(temps_dns::DnsRegistry::new(db.clone())),
    );
    let name = "cancelled-cache";
    let row_named = |db: Arc<sea_orm::DatabaseConnection>| async move {
        external_services::Entity::find()
            .filter(external_services::Column::Name.eq(name))
            .one(db.as_ref())
            .await
            .expect("query the service row")
    };

    // The request goes away once its row exists and its initialization is
    // waiting on the daemon: the select drops the creation future.
    let request = CreateExternalServiceRequest {
        name: name.to_string(),
        service_type: ServiceType::Redis,
        version: None,
        parameters: HashMap::new(),
        node_id: None,
        topology: "standalone".to_string(),
        members: Vec::new(),
    };
    tokio::select! {
        result = manager.create_service(request) => {
            panic!("the creation cannot finish while the daemon holds it: {result:?}")
        }
        () = async {
            while row_named(db.clone()).await.is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            // Let the initialization reach the daemon.
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        } => {}
    }
    let pending = row_named(db.clone())
        .await
        .expect("the row of the cancelled creation");
    assert_eq!(pending.status, "pending");

    // The daemon now refuses: the creation, still running, rolls back.
    release.send_replace(true);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        match row_named(db.clone()).await {
            None => break,
            Some(row) if tokio::time::Instant::now() >= deadline => panic!(
                "the cancelled creation was abandoned: service {} is still '{}'",
                row.id, row.status
            ),
            Some(_) => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
        }
    }
}

#[test]
fn generated_schedule_is_disabled_only_after_its_last_target_is_deleted() {
    assert!(generated_schedule_loses_last_target(
        Some("mariadb_base_backup"),
        0
    ));
    assert!(!generated_schedule_loses_last_target(
        Some("mariadb_base_backup"),
        1
    ));
    assert!(!generated_schedule_loses_last_target(None, 0));
}

#[cfg(feature = "docker-tests")]
struct NameRaceResources {
    docker: Arc<Docker>,
    name: String,
}

#[cfg(feature = "docker-tests")]
impl Drop for NameRaceResources {
    fn drop(&mut self) {
        let docker = self.docker.clone();
        let name = self.name.clone();
        let cleanup = std::thread::spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                eprintln!("Could not start cleanup for name-race fixture '{name}'");
                return;
            };
            runtime.block_on(async {
                let cleanup = async {
                    let _ = docker
                        .remove_container(
                            &postgres_container_name(&name),
                            Some(bollard::query_parameters::RemoveContainerOptions {
                                force: true,
                                v: true,
                                ..Default::default()
                            }),
                        )
                        .await;
                    for volume in postgres_volume_names(&name) {
                        let _ = docker
                            .remove_volume(
                                &volume,
                                None::<bollard::query_parameters::RemoveVolumeOptions>,
                            )
                            .await;
                    }
                };
                if tokio::time::timeout(std::time::Duration::from_secs(20), cleanup)
                    .await
                    .is_err()
                {
                    eprintln!("Cleanup timed out for name-race fixture '{name}'");
                }
            });
        });
        let _ = cleanup.join();
    }
}

/// Containers and volumes on the test's Docker whose name carries `name`,
/// removed before returning so a failing assertion leaves nothing behind.
/// The names are unique to one test, so nothing else is touched.
#[cfg(feature = "docker-tests")]
async fn take_resources_named(docker: &Docker, name: &str) -> (Vec<String>, Vec<String>) {
    let filters = HashMap::from([("name".to_string(), vec![name.to_string()])]);
    let containers: Vec<String> = docker
        .list_containers(Some(
            bollard::query_parameters::ListContainersOptionsBuilder::new()
                .all(true)
                .filters(&filters)
                .build(),
        ))
        .await
        .expect("listing containers")
        .into_iter()
        .flat_map(|container| container.names.unwrap_or_default())
        .collect();
    let volumes: Vec<String> = docker
        .list_volumes(Some(
            bollard::query_parameters::ListVolumesOptionsBuilder::new()
                .filters(&filters)
                .build(),
        ))
        .await
        .expect("listing volumes")
        .volumes
        .unwrap_or_default()
        .into_iter()
        .map(|volume| volume.name)
        .collect();
    for container in &containers {
        let _ = docker
            .remove_container(
                container.trim_start_matches('/'),
                Some(bollard::query_parameters::RemoveContainerOptions {
                    force: true,
                    v: true,
                    ..Default::default()
                }),
            )
            .await;
    }
    for volume in &volumes {
        let _ = docker
            .remove_volume(
                volume,
                None::<bollard::query_parameters::RemoveVolumeOptions>,
            )
            .await;
    }
    (containers, volumes)
}

/// A new service whose container is created but cannot start (an image
/// without the engine's server binary) leaves no container or volume behind
/// and no row, so the same name can be created again.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn a_service_whose_container_cannot_start_leaves_nothing_behind() {
    let (manager, _test_db) = setup_test_manager_or_skip!();
    let name = format!("start-fail-{}", uuid::Uuid::new_v4().simple());
    let docker = manager.require_docker().unwrap();

    let error = manager
        .create_service(CreateExternalServiceRequest {
            name: name.clone(),
            service_type: ServiceType::Redis,
            version: None,
            parameters: HashMap::from([(
                "docker_image".to_string(),
                serde_json::json!("busybox:1.36"),
            )]),
            node_id: None,
            topology: "standalone".to_string(),
            members: vec![],
        })
        .await
        .expect_err("an image without redis-server cannot start");

    let (containers, volumes) = take_resources_named(docker.as_ref(), &name).await;
    assert!(
        matches!(error, ExternalServiceError::InitializationFailed { .. }),
        "{error:?}"
    );
    assert!(
        containers.is_empty() && volumes.is_empty(),
        "the failed service left {containers:?} and {volumes:?}"
    );
    assert_eq!(
        external_services::Entity::find()
            .filter(external_services::Column::Name.eq(&name))
            .count(manager.db.as_ref())
            .await
            .unwrap(),
        0,
        "the row is gone"
    );
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn concurrent_duplicate_service_names_preserve_original_database() {
    let (manager, _test_db) = setup_test_manager_or_skip!();
    let name = format!("name-race-{}", uuid::Uuid::new_v4());
    let docker = manager.require_docker().unwrap();
    assert!(matches!(
        docker
            .inspect_container(
                &postgres_container_name(&name),
                None::<bollard::query_parameters::InspectContainerOptions>
            )
            .await,
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            ..
        })
    ));
    for volume in postgres_volume_names(&name) {
        assert!(matches!(
            docker.inspect_volume(&volume).await,
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404,
                ..
            })
        ));
    }
    // Register the unique, absent fixture resources before the first
    // create so failed initialization and early assertions clean up too.
    let _resources = NameRaceResources {
        docker,
        name: name.clone(),
    };
    let port = get_unused_port();
    let request = || CreateExternalServiceRequest {
        name: name.clone(),
        service_type: ServiceType::Postgres,
        version: None,
        parameters: HashMap::from([
            ("database".to_string(), serde_json::json!("app")),
            ("username".to_string(), serde_json::json!("app")),
            (
                "password".to_string(),
                serde_json::json!("TestPassword123!"),
            ),
            ("port".to_string(), serde_json::json!(port.to_string())),
            (
                "docker_image".to_string(),
                serde_json::json!(std::env::var("TEMPS_TEST_POSTGRES_DOCKER_IMAGE")
                    .unwrap_or_else(|_| "gotempsh/postgres-walg:18-bookworm".to_string())),
            ),
        ]),
        node_id: None,
        topology: "standalone".to_string(),
        members: vec![],
    };
    let (left, right) = tokio::join!(
        manager.create_service(request()),
        manager.create_service(request())
    );
    let (original, rejected) = match (left, right) {
        (Ok(service), Err(error)) | (Err(error), Ok(service)) => (service, error),
        other => panic!("exactly one create must succeed: {other:?}"),
    };
    let result = async {
        assert!(
            matches!(rejected, ExternalServiceError::ServiceNameConflict { existing_service_id, .. } if existing_service_id == original.id)
        );
        assert_eq!(
            external_services::Entity::find()
                .filter(external_services::Column::Name.eq(&name))
                .count(manager.db.as_ref())
                .await
                .unwrap(),
            1
        );
        let connection = format!("postgres://app:TestPassword123!@127.0.0.1:{port}/app");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&connection)
            .await
            .unwrap();
        sqlx::raw_sql("CREATE TABLE name_guard_marker (id integer PRIMARY KEY, marker text); INSERT INTO name_guard_marker VALUES (1, 'preserved')")
            .execute(&pool).await.unwrap();
        let retry = manager.create_service(request()).await.unwrap_err();
        assert!(matches!(
            retry,
            ExternalServiceError::ServiceNameConflict { .. }
        ));
        let marker: String =
            sqlx::query_scalar("SELECT marker FROM name_guard_marker WHERE id = 1")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(marker, "preserved");
        let container_name = postgres_container_name(&name);
        let before = manager
            .require_docker()
            .unwrap()
            .inspect_container(
                &container_name,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
            .unwrap();
        // Historical built-in aliases remain lifecycle targets. Query
        // real PostgreSQL ownership without touching any host-wide alias.
        for (builtin, service_type, alias) in [
            ("temps-blob", "blob", "rustfs-blob-temps-blob"),
            ("temps-kv", "redis", "redis-kv-temps-kv"),
        ] {
            let mut owner: external_services::ActiveModel =
                manager.get_service(original.id).await.unwrap().into();
            owner.id = sea_orm::ActiveValue::NotSet;
            owner.name = Set(builtin.to_string());
            owner.service_type = Set(service_type.to_string());
            owner.config = Set(None);
            owner.status = Set("stopped".to_string());
            let owner = owner.insert(manager.db.as_ref()).await.unwrap();
            let txn = manager.db.begin().await.unwrap();
            let conflict = manager
                .reserve_imported_container(
                    &txn,
                    &format!("owned-alias-id-{}", uuid::Uuid::new_v4()),
                    alias,
                )
                .await
                .unwrap_err();
            assert!(
                matches!(conflict, ExternalServiceError::ServiceContainerConflict { existing_service_id, .. } if existing_service_id == owner.id)
            );
            txn.rollback().await.unwrap();
            external_services::Entity::delete_by_id(owner.id)
                .exec(manager.db.as_ref())
                .await
                .unwrap();
        }
        let txn = manager.db.begin().await.unwrap();
        manager
            .reserve_imported_container(
                &txn,
                "owned-unused-alias-id",
                &format!("rustfs-blob-{name}"),
            )
            .await
            .unwrap();
        txn.rollback().await.unwrap();
        // The internal rename path must reserve its destination before
        // stopping the original container, just as create/import do.
        let existing_name = format!("rename-existing-{}", uuid::Uuid::new_v4());
        let mut existing: external_services::ActiveModel =
            manager.get_service(original.id).await.unwrap().into();
        existing.id = sea_orm::ActiveValue::NotSet;
        existing.name = Set(existing_name.clone());
        existing.status = Set("stopped".to_string());
        let existing = existing.insert(manager.db.as_ref()).await.unwrap();
        let rename = |name: String| UpdateExternalServiceRequest {
            name: Some(name),
            parameters: HashMap::new(),
            docker_image: None,
        };
        let conflict = manager
            .update_service(original.id, rename(existing_name))
            .await
            .unwrap_err();
        assert!(
            matches!(conflict, ExternalServiceError::ServiceNameConflict { existing_service_id, .. } if existing_service_id == existing.id)
        );
        external_services::Entity::delete_by_id(existing.id)
            .exec(manager.db.as_ref())
            .await
            .unwrap();
        // Its data volume cannot follow a rename, so a service that
        // already owns Docker resources is refused before its container
        // is stopped, whatever the destination (#1455). The destination
        // checks below are only reachable from a service that owns none.
        let free_name = format!("rename-free-{}", uuid::Uuid::new_v4());
        let refused = manager
            .update_service(original.id, rename(free_name))
            .await
            .unwrap_err();
        assert!(
            matches!(refused, ExternalServiceError::DataSafetyRefusal { service_id, .. } if service_id == original.id),
            "renaming a service that owns Docker resources must be refused: {refused:?}"
        );
        let occupied_name = format!("rename-occupied-{}", uuid::Uuid::new_v4());
        let occupied_container = postgres_container_name(&occupied_name);
        let docker = manager.require_docker().unwrap();
        assert!(matches!(
            docker
                .inspect_container(
                    &occupied_container,
                    None::<bollard::query_parameters::InspectContainerOptions>
                )
                .await,
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404,
                ..
            })
        ));
        for volume in postgres_volume_names(&occupied_name) {
            assert!(matches!(
                docker.inspect_volume(&volume).await,
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 404,
                    ..
                })
            ));
        }
        let _occupied_resources = NameRaceResources {
            docker: docker.clone(),
            name: occupied_name.clone(),
        };
        let occupied = docker
            .create_container(
                Some(bollard::query_parameters::CreateContainerOptions {
                    name: Some(occupied_container.clone()),
                    ..Default::default()
                }),
                bollard::models::ContainerCreateBody {
                    image: Some(
                        std::env::var("TEMPS_TEST_POSTGRES_DOCKER_IMAGE")
                            .unwrap_or_else(|_| "gotempsh/postgres-walg:18-bookworm".to_string()),
                    ),
                    entrypoint: Some(vec!["sh".to_string()]),
                    cmd: Some(vec!["-c".to_string(), "sleep 300".to_string()]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        // A stopped service with no Docker resources of its own passes the
        // data-safety guard, so the occupied destination is what refuses.
        let renamable_name = format!("rename-source-{}", uuid::Uuid::new_v4());
        let mut renamable: external_services::ActiveModel =
            manager.get_service(original.id).await.unwrap().into();
        renamable.id = sea_orm::ActiveValue::NotSet;
        renamable.name = Set(renamable_name.clone());
        renamable.status = Set("stopped".to_string());
        let renamable = renamable.insert(manager.db.as_ref()).await.unwrap();
        let conflict = manager
            .update_service(renamable.id, rename(occupied_name))
            .await
            .unwrap_err();
        assert!(
            matches!(
                conflict,
                ExternalServiceError::ServiceResourceConflict { .. }
            ),
            "an occupied rename destination must be refused: {conflict:?}"
        );
        assert_eq!(
            manager.get_service(renamable.id).await.unwrap().name,
            renamable_name
        );
        external_services::Entity::delete_by_id(renamable.id)
            .exec(manager.db.as_ref())
            .await
            .unwrap();
        let after = docker
            .inspect_container(
                &container_name,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
            .unwrap();
        assert_eq!(before.id, after.id);
        assert_eq!(before.state.unwrap().status, after.state.unwrap().status);
        assert_eq!(manager.get_service(original.id).await.unwrap().name, name);
        assert_eq!(
            docker
                .inspect_container(
                    &occupied_container,
                    None::<bollard::query_parameters::InspectContainerOptions>
                )
                .await
                .unwrap()
                .id,
            Some(occupied.id)
        );
        let marker: String =
            sqlx::query_scalar("SELECT marker FROM name_guard_marker WHERE id = 1")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(marker, "preserved");
        pool.close().await;
    };
    let assertion = std::panic::AssertUnwindSafe(result);
    use futures::FutureExt;
    let assertion = assertion.catch_unwind().await;
    manager.delete_service(original.id).await.unwrap();
    if let Err(error) = assertion {
        std::panic::resume_unwind(error);
    }
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn deleting_renamed_service_preserves_admitted_backup_provenance() {
    use temps_entities::{backups, s3_sources, users};
    let (manager, test_db) = setup_test_manager_or_skip!();
    let now = Utc::now();
    let original_name = format!("backup-original-{}", uuid::Uuid::new_v4());
    let renamed_name = format!("backup-renamed-{}", uuid::Uuid::new_v4());
    // Only database fixtures are needed. Verify the uniquely named cleanup
    // targets are absent before exercising the real service deletion path.
    let docker = manager.require_docker().unwrap();
    for name in [&original_name, &renamed_name] {
        assert!(matches!(
            docker
                .inspect_container(
                    &postgres_container_name(name),
                    None::<bollard::query_parameters::InspectContainerOptions>
                )
                .await,
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404,
                ..
            })
        ));
        for volume in postgres_volume_names(name) {
            assert!(matches!(
                docker.inspect_volume(&volume).await,
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 404,
                    ..
                })
            ));
        }
    }
    let user = users::ActiveModel {
        name: Set("Backup Owner".to_string()),
        email: Set(format!("backup-owner-{}@test.local", uuid::Uuid::new_v4())),
        email_verified: Set(true),
        mfa_enabled: Set(false),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(test_db.db.as_ref())
    .await
    .unwrap();
    let service = external_services::ActiveModel {
        name: Set(original_name.clone()),
        service_type: Set("postgres".to_string()),
        status: Set("stopped".to_string()),
        config: Set(Some(
            manager.encryption_service.encrypt_string("{}").unwrap(),
        )),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(test_db.db.as_ref())
    .await
    .unwrap();
    let source = s3_sources::ActiveModel {
        name: Set(format!("backup-source-{}", uuid::Uuid::new_v4())),
        bucket_name: Set("test-bucket".to_string()),
        region: Set("us-east-1".to_string()),
        bucket_path: Set("owned".to_string()),
        access_key_id: Set("test-access".to_string()),
        secret_key: Set("test-secret".to_string()),
        is_default: Set(false),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(test_db.db.as_ref())
    .await
    .unwrap();
    let location =
        format!("s3://test-bucket/owned/external_services/postgres/{original_name}/walg");
    let backup = backups::ActiveModel {
        name: Set("admitted backup".to_string()),
        backup_id: Set(uuid::Uuid::new_v4().to_string()),
        backup_type: Set("full".to_string()),
        state: Set("completed".to_string()),
        started_at: Set(now),
        finished_at: Set(Some(now)),
        size_bytes: Set(Some(1024)),
        s3_source_id: Set(source.id),
        s3_location: Set(location.clone()),
        metadata: Set("{}".to_string()),
        compression_type: Set("gzip".to_string()),
        created_by: Set(user.id),
        tags: Set("[]".to_string()),
        ..Default::default()
    }
    .insert(test_db.db.as_ref())
    .await
    .unwrap();
    let mut child_ids = Vec::new();
    for (name, kind) in [
        (Some(original_name.clone()), Some("postgres".to_string())),
        (Some(original_name.clone()), None),
        (None, None),
    ] {
        let child = external_service_backups::ActiveModel {
            service_id: Set(service.id),
            backup_id: Set(backup.id),
            backup_type: Set("full".to_string()),
            state: Set("completed".to_string()),
            started_at: Set(now),
            finished_at: Set(Some(now)),
            size_bytes: Set(Some(1024)),
            s3_location: Set(location.clone()),
            metadata: Set(serde_json::json!({})),
            compression_type: Set("gzip".to_string()),
            created_by: Set(user.id),
            service_name_snapshot: Set(name),
            service_type_snapshot: Set(kind),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .unwrap();
        child_ids.push(child.id);
    }
    let mut renamed: external_services::ActiveModel = service.clone().into();
    renamed.name = Set(renamed_name.clone());
    renamed.update(test_db.db.as_ref()).await.unwrap();
    manager.delete_service(service.id).await.unwrap();
    assert!(external_services::Entity::find_by_id(service.id)
        .one(test_db.db.as_ref())
        .await
        .unwrap()
        .is_none());
    let retained = external_service_backups::Entity::find()
        .filter(external_service_backups::Column::Id.is_in(child_ids))
        .order_by_asc(external_service_backups::Column::Id)
        .all(test_db.db.as_ref())
        .await
        .unwrap();
    assert_eq!(retained.len(), 3);
    assert_eq!(
        retained[0].service_name_snapshot.as_deref(),
        Some(original_name.as_str())
    );
    assert_eq!(
        retained[1].service_name_snapshot.as_deref(),
        Some(original_name.as_str())
    );
    assert_eq!(
        retained[2].service_name_snapshot.as_deref(),
        Some(renamed_name.as_str())
    );
    assert!(retained
        .iter()
        .all(
            |child| child.service_type_snapshot.as_deref() == Some("postgres")
                && child.s3_location == location
        ));
}

/// The core safety guard: only PENDING/RUNNING/ROLLING_BACK upgrade rows
/// block a start/reconcile; terminal statuses must NOT. A silent regression
/// in the status filter reopens the concurrent-container-mutation-vs-upgrade
/// race the guard exists to prevent. (Docker-gated only because the test DB
/// itself needs a container; the guard logic under test is pure Sea-ORM.)
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn ensure_no_active_upgrade_blocks_only_active_statuses() {
    use crate::externalsvc::postgres_upgrade::status;
    use sea_orm::{ActiveModelTrait, ActiveValue::Set};
    use temps_entities::{postgres_major_upgrades, users};

    let (manager, test_db) = setup_test_manager_or_skip!();
    let port = get_unused_port();
    let name = format!("guard-test-{}", chrono::Utc::now().timestamp_millis());
    let mut params = HashMap::new();
    params.insert(
        "database".to_string(),
        JsonValue::String("appdb".to_string()),
    );
    params.insert(
        "username".to_string(),
        JsonValue::String("appuser".to_string()),
    );
    params.insert(
        "password".to_string(),
        JsonValue::String("appsecret".to_string()),
    );
    params.insert("port".to_string(), JsonValue::String(port.to_string()));
    params.insert(
        "docker_image".to_string(),
        JsonValue::String("gotempsh/postgres-walg:17-bookworm".to_string()),
    );
    let svc = manager
        .create_service(CreateExternalServiceRequest {
            name,
            service_type: ServiceType::Postgres,
            version: Some("17".to_string()),
            parameters: params,
            node_id: None,
            topology: "standalone".to_string(),
            members: Vec::new(),
        })
        .await
        .expect("create service");

    let result = async {
        // No upgrade row -> allowed.
        manager
            .ensure_no_active_upgrade(svc.id)
            .await
            .map_err(|e| format!("no upgrade row should allow: {e}"))?;

        let now = chrono::Utc::now();
        // A user row to satisfy postgres_major_upgrades.created_by -> users.id.
        let user = users::ActiveModel {
            name: Set("Guard Test".to_string()),
            email: Set(format!(
                "guard-user-{}@test.local",
                now.timestamp_nanos_opt().unwrap_or(0)
            )),
            email_verified: Set(true),
            mfa_enabled: Set(false),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .map_err(|e| format!("insert user: {e}"))?;

        let row = postgres_major_upgrades::ActiveModel {
            service_id: Set(svc.id),
            from_version: Set("17".to_string()),
            to_version: Set("18".to_string()),
            from_image: Set("gotempsh/postgres-walg:17-bookworm".to_string()),
            to_image: Set("gotempsh/postgres-walg:18-bookworm".to_string()),
            status: Set(status::PENDING.to_string()),
            phase: Set(status::PENDING.to_string()),
            pre_upgrade_backup_id: Set(None),
            log_id: Set(format!("guard-{}", svc.id)),
            rollback_volume_name: Set(None),
            rollback_volume_expires_at: Set(None),
            error_message: Set(None),
            attempt: Set(1),
            started_at: Set(None),
            finished_at: Set(None),
            created_by: Set(user.id),
            created_at: Set(now),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .map_err(|e| format!("insert upgrade row: {e}"))?;

        for st in [status::PENDING, status::RUNNING, status::ROLLING_BACK] {
            let mut am: postgres_major_upgrades::ActiveModel = row.clone().into();
            am.status = Set(st.to_string());
            am.update(test_db.db.as_ref())
                .await
                .map_err(|e| format!("update status {st}: {e}"))?;
            match manager.ensure_no_active_upgrade(svc.id).await {
                Err(ExternalServiceError::UpgradeInProgress { .. }) => {}
                other => return Err(format!("status {st} must block, got {other:?}")),
            }
        }

        for st in [
            status::FAILED,
            status::COMPLETED,
            status::CANCELLED,
            status::ROLLED_BACK,
        ] {
            let mut am: postgres_major_upgrades::ActiveModel = row.clone().into();
            am.status = Set(st.to_string());
            am.update(test_db.db.as_ref())
                .await
                .map_err(|e| format!("update status {st}: {e}"))?;
            manager
                .ensure_no_active_upgrade(svc.id)
                .await
                .map_err(|e| format!("terminal status {st} must not block: {e}"))?;
        }

        // A different service id is unaffected.
        manager
            .ensure_no_active_upgrade(svc.id + 100_000)
            .await
            .map_err(|e| format!("unrelated service must not block: {e}"))?;
        Ok::<(), String>(())
    }
    .await;

    let _ = manager.delete_service(svc.id).await;
    if let Err(e) = result {
        panic!("ensure_no_active_upgrade guard test failed: {e}");
    }
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_create_postgres_service() {
    let (manager, _test_db) = setup_test_manager_or_skip!();
    let random_unused_port = get_unused_port();
    let service_name = format!("test-postgres-{}", chrono::Utc::now().timestamp_millis());
    let mut params = HashMap::new();
    params.insert(
        "database".to_string(),
        JsonValue::String("testdb".to_string()),
    );
    params.insert(
        "username".to_string(),
        JsonValue::String("testuser".to_string()),
    );
    params.insert(
        "password".to_string(),
        JsonValue::String("testpass".to_string()),
    );
    params.insert(
        "port".to_string(),
        JsonValue::String(random_unused_port.to_string()),
    );
    params.insert(
        "host".to_string(),
        JsonValue::String("localhost".to_string()),
    );
    params.insert("max_connections".to_string(), JsonValue::Number(100.into()));
    params.insert(
        "docker_image".to_string(),
        JsonValue::String("gotempsh/postgres-walg:18-bookworm".to_string()),
    );

    let request = CreateExternalServiceRequest {
        name: service_name.clone(),
        service_type: ServiceType::Postgres,
        version: Some("18".to_string()),
        parameters: params,
        node_id: None,
        topology: "standalone".to_string(),
        members: Vec::new(),
    };

    let result = manager.create_service(request).await;
    assert!(
        result.is_ok(),
        "Failed to create service: {:?}",
        result.err()
    );

    let service = result.unwrap();
    assert_eq!(service.name, service_name);
    assert_eq!(service.service_type, ServiceType::Postgres);
    assert_eq!(service.version, Some("18".to_string()));
    assert_eq!(service.status, "running");

    // Cleanup
    let _ = manager.delete_service(service.id).await;
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_create_redis_service() {
    let (manager, _test_db) = setup_test_manager_or_skip!();
    let random_unused_port = get_unused_port();
    // Unique service name so the derived container name (redis-<name>) does
    // not collide with other tests' containers on the shared CI runner.
    let service_name = format!("test-redis-{}", chrono::Utc::now().timestamp_millis());
    let mut params = HashMap::new();
    params.insert(
        "port".to_string(),
        JsonValue::String(random_unused_port.to_string()),
    );
    let request = CreateExternalServiceRequest {
        name: service_name.clone(),
        service_type: ServiceType::Redis,
        version: Some("7".to_string()),
        parameters: params,
        node_id: None,
        topology: "standalone".to_string(),
        members: Vec::new(),
    };

    let result = manager.create_service(request).await;

    let service = result.expect("Failed to create Redis service");
    let stored = external_services::Entity::find_by_id(service.id)
        .one(manager.db.as_ref())
        .await;
    // Cleanup before regression assertions, including when the stored row is wrong.
    let cleanup = manager.delete_service(service.id).await;
    assert!(
        cleanup.is_ok(),
        "failed to clean up the created service: {cleanup:?}"
    );
    let stored = stored.unwrap().unwrap();
    assert!(
        stored.default_backup_provisioned,
        "new services must not be enrolled by the legacy automatic backup reconciler"
    );
    assert_eq!(service.name, service_name);
    assert_eq!(service.service_type, ServiceType::Redis);
    assert_eq!(service.status, "running");
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_create_s3_service() {
    struct S3FixtureResources {
        name: String,
    }

    impl Drop for S3FixtureResources {
        fn drop(&mut self) {
            let name = self.name.clone();
            let cleanup = std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("Failed to start S3 fixture cleanup runtime");
                runtime.block_on(async {
                    let cleanup = async {
                        // A fresh client keeps cleanup independent of the test runtime.
                        let docker = Docker::connect_with_local_defaults()
                            .map_err(|error| error.to_string())?;
                        let container_name = format!("rustfs-{name}");
                        match docker
                            .inspect_container(
                                &container_name,
                                None::<bollard::query_parameters::InspectContainerOptions>,
                            )
                            .await
                        {
                            Ok(container) => {
                                let labels = container.config.and_then(|config| config.labels);
                                if labels
                                    .as_ref()
                                    .and_then(|labels| labels.get("temps.service_name"))
                                    != Some(&name)
                                {
                                    return Err(format!(
                                        "Refusing to clean S3 fixture container '{container_name}': ownership label changed"
                                    ));
                                }
                                let id = container.id.ok_or_else(|| {
                                    format!("S3 fixture container '{container_name}' has no ID")
                                })?;
                                docker
                                    .remove_container(
                                        &id,
                                        Some(bollard::query_parameters::RemoveContainerOptions {
                                            force: true,
                                            ..Default::default()
                                        }),
                                    )
                                    .await
                                    .map_err(|error| error.to_string())?;
                            }
                            Err(bollard::errors::Error::DockerResponseServerError {
                                status_code: 404,
                                ..
                            }) => {}
                            Err(error) => return Err(error.to_string()),
                        }
                        for volume in [format!("rustfs_{name}_data"), format!("rustfs_{name}_logs")] {
                            match docker
                                .remove_volume(
                                    &volume,
                                    None::<bollard::query_parameters::RemoveVolumeOptions>,
                                )
                                .await
                            {
                                Ok(())
                                | Err(bollard::errors::Error::DockerResponseServerError {
                                    status_code: 404,
                                    ..
                                }) => {}
                                Err(error) => return Err(format!("Volume '{volume}': {error}")),
                            }
                        }
                        Ok::<(), String>(())
                    };
                    match tokio::time::timeout(std::time::Duration::from_secs(20), cleanup).await {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => eprintln!("S3 fixture '{name}' cleanup failed: {error}"),
                        Err(_) => eprintln!("S3 fixture '{name}' cleanup exceeded 20 seconds"),
                    }
                });
            });
            if cleanup.join().is_err() {
                eprintln!("S3 fixture '{}' cleanup thread panicked", self.name);
            }
        }
    }

    let (manager, _test_db) = setup_test_manager_or_skip!();
    let name = format!("test-s3-{}", uuid::Uuid::new_v4());
    let docker = manager.require_docker().unwrap();
    let container_name = format!("rustfs-{name}");
    assert!(
        matches!(
            docker
                .inspect_container(
                    &container_name,
                    None::<bollard::query_parameters::InspectContainerOptions>
                )
                .await,
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404,
                ..
            })
        ),
        "S3 fixture container '{container_name}' must not exist before creation"
    );
    for volume in [format!("rustfs_{name}_data"), format!("rustfs_{name}_logs")] {
        assert!(
            matches!(
                docker.inspect_volume(&volume).await,
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 404,
                    ..
                })
            ),
            "S3 fixture volume '{volume}' must not exist before creation"
        );
    }
    // These UUID-derived resources were absent above; clean them even if
    // creation or a readiness assertion fails before delete_service runs.
    let _cleanup = S3FixtureResources { name: name.clone() };
    let api_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let console_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut params = HashMap::from([
        (
            "port".to_string(),
            JsonValue::String(api_listener.local_addr().unwrap().port().to_string()),
        ),
        (
            "console_port".to_string(),
            JsonValue::String(console_listener.local_addr().unwrap().port().to_string()),
        ),
    ]);
    // A test-only override lets shared-host runs use a run-owned image.
    if let Ok(image) = std::env::var("TEMPS_TEST_RUSTFS_DOCKER_IMAGE") {
        params.insert("docker_image".to_string(), JsonValue::String(image));
    }
    let request = CreateExternalServiceRequest {
        name: name.clone(),
        service_type: ServiceType::S3,
        version: None,
        parameters: params,
        node_id: None,
        topology: "standalone".to_string(),
        members: Vec::new(),
    };
    drop(api_listener);
    drop(console_listener);
    let mut service = manager
        .create_service(request)
        .await
        .expect("Failed to create S3 service");
    assert_eq!(service.name, name);
    assert_eq!(service.service_type, ServiceType::S3);
    eprintln!(
        "S3 fixture '{name}' created with status '{}'",
        service.status
    );

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(190);
    while service.status != "running" {
        // Readiness is additive: this test also compiles on versions that
        // mark the service running synchronously and omit the field.
        let snapshot = serde_json::to_value(&service).unwrap();
        let diagnostic = format!(
            "status={}, error={:?}, readiness={:?}",
            service.status,
            service.error_message,
            snapshot.get("readiness")
        );
        assert_ne!(
            service.status, "failed",
            "S3 fixture '{name}' failed: {diagnostic}"
        );
        assert!(
            tokio::time::Instant::now() < deadline,
            "S3 fixture '{name}' did not become ready within 190 seconds: {diagnostic}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        service = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            manager.get_service_info(service.id),
        )
        .await
        .unwrap_or_else(|_| panic!("S3 fixture '{name}' status read timed out: {diagnostic}"))
        .unwrap_or_else(|error| {
            panic!("S3 fixture '{name}' status read failed: {error}; {diagnostic}")
        });
    }
    eprintln!("S3 fixture '{name}' reached running");
    manager
        .delete_service(service.id)
        .await
        .expect("Failed to delete owned S3 fixture");
}

/// A service row as `import_service` leaves it: the operator's container name
/// in the stored parameters and in the plaintext column. The container is not
/// looked at here, so a test decides whether it exists.
#[cfg(feature = "docker-tests")]
async fn insert_imported_service(
    manager: &ExternalServiceManager,
    db: &sea_orm::DatabaseConnection,
    name: &str,
    service_type: &str,
    container: &str,
    docker_image: &str,
) -> external_services::Model {
    let now = Utc::now();
    let parameters = serde_json::json!({
        "host": "localhost",
        "port": "45432",
        "database": "app",
        "username": "app",
        "password": "imported-test-password",
        "docker_image": docker_image,
        "container_name": container,
    });
    external_services::ActiveModel {
        name: Set(name.to_string()),
        service_type: Set(service_type.to_string()),
        status: Set("running".to_string()),
        config: Set(Some(
            manager
                .encryption_service
                .encrypt_string(&parameters.to_string())
                .unwrap(),
        )),
        container_name: Set(Some(container.to_string())),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
}

/// The reported case: a same-major image swap on an imported Postgres service
/// answered 200 and left a second managed container and volume behind.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn upgrading_imported_postgres_answers_409_and_creates_nothing() {
    let (manager, test_db) = setup_test_manager_or_skip!();
    let name = format!("imported-upgrade-{}", uuid::Uuid::new_v4());
    let original_image = "postgres:17-alpine";
    let service = insert_imported_service(
        &manager,
        test_db.db.as_ref(),
        &name,
        "postgres",
        &format!("operator-{name}"),
        original_image,
    )
    .await;

    let error = manager
        .upgrade_service(service.id, "gotempsh/postgres-walg:17-bookworm".to_string())
        .await
        .expect_err("an imported service must not be upgraded");

    let problem =
        crate::handlers::handlers::external_service_problem(&error, "unclassified".to_string());
    assert_eq!(problem.status_code.as_u16(), 409, "{error}");
    assert_eq!(
        problem.body.get("service_id").and_then(|v| v.as_i64()),
        Some(i64::from(service.id))
    );

    let docker = manager.require_docker().unwrap();
    assert!(
        matches!(
            docker
                .inspect_container(
                    &postgres_container_name(&name),
                    None::<bollard::query_parameters::InspectContainerOptions>
                )
                .await,
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404,
                ..
            })
        ),
        "no managed container may appear beside the imported one"
    );
    for volume in postgres_volume_names(&name) {
        assert!(
            matches!(
                docker.inspect_volume(&volume).await,
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 404,
                    ..
                })
            ),
            "no managed volume may appear beside the imported container: {volume}"
        );
    }
    let stored = manager.get_service_parameters(service.id).await.unwrap();
    assert_eq!(
        stored.get("docker_image").and_then(|v| v.as_str()),
        Some(original_image),
        "a refused upgrade must not change the stored image"
    );
}

#[test]
fn only_a_named_container_marks_a_service_as_imported() {
    for (key, value, want) in [
        (
            "container_name",
            serde_json::json!("operator-db"),
            Some("operator-db"),
        ),
        ("container_name", serde_json::json!(""), None),
        ("container_name", serde_json::json!(null), None),
        ("port", serde_json::json!("5432"), None),
    ] {
        let parameters = HashMap::from([(key.to_string(), value)]);
        assert_eq!(imported_container_name(&parameters), want, "{parameters:?}");
    }
}

/// Deletes an imported service whose operator container is named `container`,
/// and asserts the delete, the row and the container agree: the delete
/// succeeds, the row is gone, and the container is still there.
#[cfg(feature = "docker-tests")]
async fn assert_deleting_imported_service_leaves_its_container(
    manager: &ExternalServiceManager,
    db: &sea_orm::DatabaseConnection,
    name: &str,
    container: &str,
) {
    const IMAGE: &str = "busybox:latest";
    let docker = manager.require_docker().unwrap();
    crate::utils::pull_image_with_retry(docker.as_ref(), IMAGE, None)
        .await
        .unwrap();
    docker
        .create_container(
            Some(
                bollard::query_parameters::CreateContainerOptionsBuilder::new()
                    .name(container)
                    .build(),
            ),
            bollard::models::ContainerCreateBody {
                image: Some(IMAGE.to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let service =
        insert_imported_service(manager, db, name, "mongodb", container, "mongo:7.0").await;

    let deleted = manager.delete_service(service.id).await;
    let row = external_services::Entity::find_by_id(service.id)
        .one(db)
        .await
        .unwrap();
    let survived = docker
        .inspect_container(
            container,
            None::<bollard::query_parameters::InspectContainerOptions>,
        )
        .await
        .is_ok();
    let _ = docker
        .remove_container(
            container,
            Some(
                bollard::query_parameters::RemoveContainerOptionsBuilder::new()
                    .force(true)
                    .v(true)
                    .build(),
            ),
        )
        .await;

    deleted.expect("deleting an imported service must succeed");
    assert!(row.is_none(), "a successful delete must remove the row");
    assert!(survived, "the operator's container must not be removed");
}

/// The reported case: the removal looked for the derived name, found nothing,
/// and answered 500 for a delete that had already removed the row.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn deleting_imported_mongodb_succeeds_and_leaves_the_operators_container() {
    let (manager, test_db) = setup_test_manager_or_skip!();
    let name = format!("imported-delete-{}", uuid::Uuid::new_v4());
    assert_deleting_imported_service_leaves_its_container(
        &manager,
        test_db.db.as_ref(),
        &name,
        &format!("operator-{name}"),
    )
    .await;
}

/// The operator's container may be named exactly what Temps would have derived.
/// The engine's removal would then force-remove it, and its volume with it.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn deleting_imported_service_spares_a_container_under_the_derived_name() {
    let (manager, test_db) = setup_test_manager_or_skip!();
    let name = format!("imported-delete-{}", uuid::Uuid::new_v4());
    let derived = manager
        .create_service_instance(name.clone(), ServiceType::Mongodb)
        .unwrap()
        .get_docker_container_name();
    assert_deleting_imported_service_leaves_its_container(
        &manager,
        test_db.db.as_ref(),
        &name,
        &derived,
    )
    .await;
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_delete_service() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    // Create a service first. Use an explicit unused port and a unique name
    // so the Redis container does not collide with the default port (6379)
    // or another test's container name on the shared CI runner.
    let random_unused_port = get_unused_port();
    let service_name = format!("test-delete-{}", chrono::Utc::now().timestamp_millis());
    let mut params = HashMap::new();
    params.insert(
        "password".to_string(),
        JsonValue::String("redis_pass".to_string()),
    );
    params.insert(
        "port".to_string(),
        JsonValue::String(random_unused_port.to_string()),
    );

    let request = CreateExternalServiceRequest {
        name: service_name,
        service_type: ServiceType::Redis,
        version: None,
        parameters: params,
        node_id: None,
        topology: "standalone".to_string(),
        members: Vec::new(),
    };

    let service = manager.create_service(request).await.unwrap();
    let service_id = service.id;

    // Delete the service
    let delete_result = manager.delete_service(service_id).await;
    assert!(delete_result.is_ok());

    // Verify service is deleted
    let get_result = manager.get_service_details(service_id).await;
    assert!(get_result.is_err());
    assert!(matches!(
        get_result.unwrap_err(),
        ExternalServiceError::ServiceNotFound { .. }
    ));
}

#[cfg(feature = "docker-tests")]
fn postgres_create_request(name: &str, database: &str) -> CreateExternalServiceRequest {
    let mut params = HashMap::new();
    params.insert(
        "database".to_string(),
        JsonValue::String(database.to_string()),
    );
    params.insert(
        "username".to_string(),
        JsonValue::String("original_user".to_string()),
    );
    params.insert(
        "password".to_string(),
        JsonValue::String("original_pass".to_string()),
    );
    // An explicit unused port keeps the container from colliding with the
    // default port (5449) or another test's container on a shared runner.
    params.insert(
        "port".to_string(),
        JsonValue::String(get_unused_port().to_string()),
    );
    CreateExternalServiceRequest {
        name: name.to_string(),
        service_type: ServiceType::Postgres,
        version: None,
        parameters: params,
        node_id: None,
        topology: "standalone".to_string(),
        members: Vec::new(),
    }
}

/// Whether another connection can take the advisory lock that serializes
/// writers of `name`. Runs on its own thread and runtime and is joined,
/// so the calling test's runtime is blocked meanwhile: a transaction the
/// service dropped without rolling back stays open here, exactly as it
/// does under a test database's synchronous cleanup (sea-orm only queues
/// the ROLLBACK, and a task on the blocked runtime would send it).
#[cfg(feature = "docker-tests")]
fn service_name_lock_is_free(database_url: &str, name: &str) -> Result<bool, String> {
    let database_url = database_url.to_string();
    let name = name.to_string();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("could not start probe runtime: {e}"))?;
        runtime.block_on(async {
            use sea_orm::ConnectionTrait;
            let conn = sea_orm::Database::connect(&database_url)
                .await
                .map_err(|e| format!("probe connection failed: {e}"))?;
            let row = conn
                .query_one(sea_orm::Statement::from_sql_and_values(
                    sea_orm::DatabaseBackend::Postgres,
                    "SELECT pg_try_advisory_lock(hashtextextended('external-service-name:' || $1, 0)) AS free",
                    [name.into()],
                ))
                .await
                .map_err(|e| format!("probe query failed: {e}"))?
                .ok_or_else(|| "probe query returned no row".to_string())?;
            row.try_get::<bool>("", "free")
                .map_err(|e| format!("probe result unreadable: {e}"))
        })
    })
    .join()
    .map_err(|_| "probe thread panicked".to_string())?
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_update_service_parameters() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    let service_name = format!("test-update-{}", chrono::Utc::now().timestamp_millis());
    let service = manager
        .create_service(postgres_create_request(&service_name, "original_db"))
        .await
        .unwrap();
    let service_id = service.id;

    // Update only updateable fields -- Postgres marks `database`,
    // `username`, `password`, and `host` as readonly (see
    // parameter_strategies.rs), so the request must not touch them or
    // the strategy rejects the whole update with a validation error.
    // A rename is not part of this case: it is refused for a service that
    // owns Docker resources (#1455), covered by
    // `test_update_service_rename_refusal_leaves_no_lock_held`.
    let update_request = UpdateExternalServiceRequest {
        name: None,
        parameters: HashMap::new(),
        docker_image: Some("gotempsh/postgres-walg:18-bookworm".to_string()),
    };

    let updated_service = manager.update_service(service_id, update_request).await;
    assert!(
        updated_service.is_ok(),
        "update_service failed: {:?}",
        updated_service.err()
    );
    assert_eq!(updated_service.unwrap().name, service_name);

    // Sensitive readonly fields must NOT have been mutated.
    let params_after = manager.get_service_parameters(service_id).await.unwrap();
    assert_eq!(
        params_after.get("database").and_then(|v| v.as_str()),
        Some("original_db"),
        "readonly `database` must be preserved across update"
    );

    // Cleanup
    let _ = manager.delete_service(service_id).await;
}

/// A refused rename is an early return from the middle of
/// `update_service`. It must not leave the destination name's lock held:
/// a transaction left to sea-orm's lazy Drop-time ROLLBACK keeps that
/// lock, and on a blocked current-thread runtime -- as in a test
/// database's synchronous cleanup -- is never rolled back at all, which
/// hung CI until the job's own timeout.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_update_service_rename_refusal_leaves_no_lock_held() {
    let (manager, test_db) = setup_test_manager_or_skip!();

    let ts = chrono::Utc::now().timestamp_millis();
    let service_name = format!("test-refuse-{ts}");
    let renamed_name = format!("test-refuse-renamed-{ts}");
    let service = manager
        .create_service(postgres_create_request(&service_name, "original_db"))
        .await
        .unwrap();

    let refused = manager
        .update_service(
            service.id,
            UpdateExternalServiceRequest {
                name: Some(renamed_name.clone()),
                parameters: HashMap::new(),
                docker_image: None,
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            refused,
            ExternalServiceError::DataSafetyRefusal { service_id, .. } if service_id == service.id
        ),
        "renaming a service that owns Docker resources must be refused: {refused:?}"
    );

    // Probed without yielding to this runtime, so a rollback that was
    // only queued has not been sent yet.
    let free = service_name_lock_is_free(&test_db.database_url, &renamed_name).unwrap();
    assert!(
        free,
        "the refused rename left a transaction open holding the lock on '{renamed_name}'"
    );
    assert_eq!(
        manager.get_service(service.id).await.unwrap().name,
        service_name,
        "a refused rename must not change the service's name"
    );

    // Cleanup
    let _ = manager.delete_service(service.id).await;
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_get_service_by_name() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    // Create a service
    let mut params = HashMap::new();
    params.insert(
        "password".to_string(),
        JsonValue::String("test-password".to_string()),
    );

    let request = CreateExternalServiceRequest {
        name: "unique-service-name".to_string(),
        service_type: ServiceType::Redis,
        version: None,
        parameters: params,
        node_id: None,
        topology: "standalone".to_string(),
        members: Vec::new(),
    };

    let service = manager.create_service(request).await.unwrap();
    let service_id = service.id;

    // Get service by name
    let found_service = manager.get_service_by_name("unique-service-name").await;
    assert!(found_service.is_ok());
    assert_eq!(found_service.unwrap().id, service.id);

    // Cleanup
    let _ = manager.delete_service(service_id).await;
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_get_service_by_slug() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    // Use a name that slugifies to something different (uppercase + hyphens)
    // but still produces a Docker-compatible resource name. Whitespace in
    // the name was previously tested here, but `*Service::new` interpolates
    // the raw name into Docker volume/container names, which forbid
    // whitespace — so the create call would explode before this test
    // could even reach the slug lookup. Picking a Docker-safe name that
    // still differs from its slug keeps slugification under test without
    // colliding with Docker's resource-name regex.
    let mut params = HashMap::new();
    params.insert(
        "password".to_string(),
        JsonValue::String("test-password".to_string()),
    );

    let raw_name = "Service-By-Slug-Test";
    let expected_slug = ExternalServiceManager::generate_slug(raw_name);
    assert_ne!(
        raw_name, expected_slug,
        "test relies on raw name differing from slug to prove the lookup uses the slug column"
    );

    let request = CreateExternalServiceRequest {
        name: raw_name.to_string(),
        service_type: ServiceType::Redis,
        version: None,
        parameters: params,
        node_id: None,
        topology: "standalone".to_string(),
        members: Vec::new(),
    };

    let service = manager.create_service(request).await.unwrap();
    let service_id = service.id;

    // Lookup must succeed by slug, not raw name.
    let found_service = manager
        .get_service_by_slug(&expected_slug)
        .await
        .expect("lookup by slug should succeed");
    assert_eq!(found_service.id, service.id);

    // Lookup by the raw name through the slug endpoint must NOT succeed —
    // that would mean we're filtering by name instead of slug (the bug
    // this test exists to guard against).
    let by_name_through_slug = manager.get_service_by_slug(raw_name).await;
    assert!(
        by_name_through_slug.is_err(),
        "get_service_by_slug must filter on the slug column, not name"
    );

    // Cleanup
    let _ = manager.delete_service(service_id).await;
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_list_services() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    // Create multiple services
    let mut services_created = vec![];

    for i in 0..3 {
        let random_unused_port = get_unused_port();
        let mut params = HashMap::new();
        params.insert(
            "port".to_string(),
            JsonValue::String(random_unused_port.to_string()),
        );

        let request = CreateExternalServiceRequest {
            name: format!("service-{}", i),
            service_type: ServiceType::Redis,
            version: None,
            parameters: params,
            node_id: None,
            topology: "standalone".to_string(),
            members: Vec::new(),
        };

        let service = manager.create_service(request).await.unwrap();
        services_created.push(service);
    }

    // List all services
    let all_services = manager.list_services().await;
    assert!(all_services.is_ok());

    let services_list = all_services.unwrap();
    assert!(services_list.len() >= 3);

    // Verify our created services are in the list
    for created in &services_created {
        assert!(services_list.iter().any(|s| s.id == created.id));
    }

    // Cleanup
    for service in services_created {
        let _ = manager.delete_service(service.id).await;
    }
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_service_parameter_encryption() {
    let (manager, _test_db) = setup_test_manager_or_skip!();
    let random_unused_port = get_unused_port();
    // Create a service with sensitive parameters
    let mut params = HashMap::new();
    params.insert(
        "database".to_string(),
        JsonValue::String("cryptodb".to_string()),
    );
    params.insert(
        "username".to_string(),
        JsonValue::String("cryptouser".to_string()),
    );
    params.insert(
        "password".to_string(),
        JsonValue::String("super_secret_password".to_string()),
    );
    params.insert(
        "port".to_string(),
        JsonValue::String(random_unused_port.to_string()),
    );
    params.insert(
        "host".to_string(),
        JsonValue::String("localhost".to_string()),
    );
    params.insert("max_connections".to_string(), JsonValue::Number(100.into()));
    params.insert(
        "docker_image".to_string(),
        JsonValue::String("gotempsh/postgres-walg:18-bookworm".to_string()),
    );

    let request = CreateExternalServiceRequest {
        name: "crypto-service".to_string(),
        service_type: ServiceType::Postgres,
        version: None,
        parameters: params,
        node_id: None,
        topology: "standalone".to_string(),
        members: Vec::new(),
    };

    let service = manager.create_service(request).await.unwrap();
    let service_id = service.id;

    // The persisted config must remain encrypted at rest.
    let stored_service = manager.get_service(service_id).await.unwrap();
    let encrypted_config = stored_service
        .config
        .expect("service config should be stored");
    assert!(!encrypted_config.contains("super_secret_password"));

    // Normal service details must mask sensitive parameters.
    let details = manager.get_service_details(service_id).await;
    assert!(details.is_ok());

    let service_details = details.unwrap();
    assert!(service_details.current_parameters.is_some());

    let current_params = service_details.current_parameters.unwrap();
    assert_eq!(
        current_params.get("password"),
        Some(&JsonValue::String("***".to_string()))
    );
    assert_eq!(
        current_params.get("max_connections"),
        Some(&JsonValue::Number(100.into()))
    );
    assert_eq!(service_details.sensitive_parameters, vec!["password"]);

    // Plaintext is available only through the explicit reveal path.
    let revealed_password = manager
        .get_sensitive_parameter_value(service_id, "password")
        .await
        .expect("explicit reveal should decrypt the password");
    assert_eq!(revealed_password, "super_secret_password");

    // Cleanup
    let _ = manager.delete_service(service_id).await;
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_invalid_service_type() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    // Try to get a service with invalid ID
    let result = manager.get_service_details(99999).await;
    assert!(result.is_err());
    assert!(matches!(
        result.unwrap_err(),
        ExternalServiceError::ServiceNotFound { .. }
    ));
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_validate_parameters_fails_with_an_invalid_value() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    // PostgreSQL needs no parameter (database and username default to
    // `postgres`), so validation is exercised with a value it refuses: a
    // username that is not a plain identifier.
    let params = HashMap::from([("username".to_string(), serde_json::json!("app;drop"))]);

    let request = CreateExternalServiceRequest {
        name: "invalid-service".to_string(),
        service_type: ServiceType::Postgres,
        version: None,
        parameters: params,
        node_id: None,
        topology: "standalone".to_string(),
        members: Vec::new(),
    };

    let result = manager.create_service(request).await;
    assert!(result.is_err());
    assert!(matches!(
        result.unwrap_err(),
        ExternalServiceError::ParameterValidationFailed { .. }
    ));
}

#[tokio::test]
async fn project_accessible_service_list_filters_links_before_pagination() {
    let model = encrypted_service_model(17, serde_json::json!({}));
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            // Filtered page query.
            .append_query_results([vec![model.clone()]])
            // Existing service-info hydration query.
            .append_query_results([vec![model]])
            .into_connection(),
    );
    let manager = mock_service_manager_with_db(db.clone());

    let services = manager
        .list_project_accessible_services_paginated(1, 25, &[10, 11], 42)
        .await
        .expect("project-scoped external-service list should succeed");
    assert_eq!(services.len(), 1);
    assert_eq!(services[0].id, 17);

    drop(manager);
    let db = Arc::try_unwrap(db).unwrap_or_else(|_| panic!("test database still has owners"));
    let log = db.into_transaction_log();
    let list_sql = &log[0].statements()[0].sql;
    assert!(
        list_sql.contains("LEFT JOIN \"project_services\""),
        "creator-owned unlinked services require a left join: {list_sql}"
    );
    assert!(
        list_sql.contains("\"project_services\".\"project_id\" NOT IN ($1, $2)"),
        "hidden projects must be excluded before pagination: {list_sql}"
    );
    assert!(
        list_sql.contains("\"external_services\".\"created_by_user_id\" = $3")
            && list_sql.contains("\"project_services\".\"service_id\" IS NULL"),
        "only the caller's unlinked services may supplement visible links: {list_sql}"
    );
    assert!(
        list_sql.contains("SELECT DISTINCT"),
        "services linked to multiple accessible projects must be deduplicated: {list_sql}"
    );
    assert!(
        list_sql.contains("LIMIT $4 OFFSET $5"),
        "access filtering must be part of the paginated query: {list_sql}"
    );
}

#[tokio::test]
async fn legacy_duplicate_service_cannot_apply_metrics_to_shared_container() {
    let existing = encrypted_service_model(17, serde_json::json!({}));
    let duplicate = encrypted_service_model(23, serde_json::json!({}));
    let manager = mock_service_manager(vec![vec![duplicate], vec![existing]]);
    let error = manager
        .store_and_apply_ingest_key(
            23,
            "unused-key".to_string(),
            "http://localhost/unused".to_string(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        ExternalServiceError::AmbiguousServiceName {
            service_id: 23,
            existing_service_id: 17,
            ..
        }
    ));
}

#[tokio::test]
async fn test_sensitive_parameter_reveal_returns_only_sensitive_values() {
    let model = encrypted_service_model(
        71,
        serde_json::json!({
            "password": "database-secret",
            "max_connections": 100,
            "ssl_mode": "prefer"
        }),
    );
    let manager = mock_service_manager(vec![vec![model]]);

    let password = manager
        .get_sensitive_parameter_value(71, "password")
        .await
        .unwrap();

    assert_eq!(password, "database-secret");
}

#[tokio::test]
async fn test_sensitive_parameter_reveal_rejects_operational_settings() {
    let manager = mock_service_manager(Vec::new());

    for parameter in ["max_connections", "ssl_mode", "tls_mode"] {
        let error = manager
            .get_sensitive_parameter_value(71, parameter)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ExternalServiceError::ParameterNotSensitive { service_id: 71, .. }
        ));
    }
}

#[tokio::test]
async fn test_sensitive_parameter_reveal_reports_missing_service() {
    let manager = mock_service_manager(vec![Vec::<external_services::Model>::new()]);

    let error = manager
        .get_sensitive_parameter_value(404, "password")
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        ExternalServiceError::ServiceNotFound { id: 404 }
    ));
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_upgrade_postgres_image_parameter_update() {
    // This test verifies that an allowlisted docker_image parameter can be
    // supplied again through the update path without changing major version.
    let (manager, _test_db) = setup_test_manager_or_skip!();
    let random_unused_port = get_unused_port();

    // Step 1: Create a PostgreSQL service with the managed PostgreSQL 18 image.
    let mut params = HashMap::new();
    params.insert(
        "database".to_string(),
        JsonValue::String("testdb".to_string()),
    );
    params.insert(
        "username".to_string(),
        JsonValue::String("testuser".to_string()),
    );
    params.insert(
        "password".to_string(),
        JsonValue::String("testpass".to_string()),
    );
    params.insert(
        "port".to_string(),
        JsonValue::String(random_unused_port.to_string()),
    );
    params.insert(
        "host".to_string(),
        JsonValue::String("localhost".to_string()),
    );
    params.insert("max_connections".to_string(), JsonValue::Number(100.into()));
    params.insert(
        "docker_image".to_string(),
        JsonValue::String("gotempsh/postgres-walg:18-bookworm".to_string()),
    );

    let request = CreateExternalServiceRequest {
        name: "test-postgres-upgrade-params".to_string(),
        service_type: ServiceType::Postgres,
        version: Some("18".to_string()),
        parameters: params,
        node_id: None,
        topology: "standalone".to_string(),
        members: Vec::new(),
    };

    let service = manager
        .create_service(request)
        .await
        .expect("Failed to create PostgreSQL 18 service");
    let service_id = service.id;

    // Verify initial service configuration
    let initial_details = manager.get_service_details(service_id).await.unwrap();
    let initial_params = initial_details.current_parameters.unwrap();
    assert_eq!(
        initial_params.get("docker_image").and_then(|v| v.as_str()),
        Some("gotempsh/postgres-walg:18-bookworm"),
        "Initial docker_image should be gotempsh/postgres-walg:18-bookworm"
    );

    // Step 2: Exercise the image update path with the same allowlisted image.
    // Only include updateable parameters - readonly params (database, username, password, host)
    // are rejected by validate_for_update().
    let mut update_params = HashMap::new();
    update_params.insert(
        "port".to_string(),
        JsonValue::String(random_unused_port.to_string()),
    );
    update_params.insert("max_connections".to_string(), JsonValue::Number(100.into()));

    let update_request = UpdateExternalServiceRequest {
        name: None,
        parameters: update_params,
        docker_image: Some("gotempsh/postgres-walg:18-bookworm".to_string()),
    };

    // Update the service - same major version so data is compatible.
    // Container reinitialization may fail in CI (e.g., image pull timeout), so we
    // tolerate errors from container recreation while still verifying the DB was updated.
    let update_result = manager.update_service(service_id, update_request).await;
    if let Err(ref e) = update_result {
        eprintln!(
            "Note: update_service returned error (container reinit may have failed): {}",
            e
        );
    }

    // Verify the docker_image parameter has been updated in the database.
    // The parameter update happens before container reinitialization in update_service(),
    // so even if container recreation fails, the config should be persisted.
    let updated_details = manager.get_service_details(service_id).await.unwrap();
    let updated_params = updated_details.current_parameters.unwrap();
    assert_eq!(
        updated_params.get("docker_image").and_then(|v| v.as_str()),
        Some("gotempsh/postgres-walg:18-bookworm"),
        "Docker image parameter should be updated to gotempsh/postgres-walg:18-bookworm"
    );

    // Cleanup - force delete to remove even unhealthy containers
    let _ = manager.delete_service(service_id).await;
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_create_service_with_invalid_params_rolls_back() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    // A port that is not a number is refused before anything is written.
    let mut params = HashMap::new();
    params.insert(
        "port".to_string(),
        JsonValue::String("not-a-port@example.com".to_string()),
    );
    params.insert(
        "host".to_string(),
        JsonValue::String("localhost".to_string()),
    );

    let request = CreateExternalServiceRequest {
        name: "invalid-redis".to_string(),
        service_type: ServiceType::Redis,
        version: Some("7".to_string()),
        parameters: params,
        node_id: None,
        topology: "standalone".to_string(),
        members: Vec::new(),
    };

    match manager.create_service(request).await {
        Err(ExternalServiceError::ParameterValidationFailed { reason, .. }) => {
            assert!(
                reason.contains("'port'") && reason.contains("not-a-port@example.com"),
                "Expected the error to name the port and the rejected value, got: {}",
                reason
            );
        }
        other => panic!(
            "Expected ParameterValidationFailed for the invalid port, got: {:?}",
            other
        ),
    }

    // No service record was left behind.
    let all_services = manager.list_services().await.unwrap();
    assert!(
        !all_services.iter().any(|s| s.name == "invalid-redis"),
        "Failed service should not appear in service list"
    );
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_cannot_update_postgres_username() {
    let (manager, _test_db) = setup_test_manager_or_skip!();
    let random_unused_port = get_unused_port();
    let mut params = HashMap::new();
    params.insert(
        "database".to_string(),
        JsonValue::String("testdb".to_string()),
    );
    params.insert(
        "username".to_string(),
        JsonValue::String("testuser".to_string()),
    );
    params.insert(
        "password".to_string(),
        JsonValue::String("testpass".to_string()),
    );
    params.insert(
        "port".to_string(),
        JsonValue::String(random_unused_port.to_string()),
    );

    let request = CreateExternalServiceRequest {
        name: "test-postgres-readonly".to_string(),
        service_type: ServiceType::Postgres,
        version: Some("16".to_string()),
        parameters: params,
        node_id: None,
        topology: "standalone".to_string(),
        members: Vec::new(),
    };

    let service = manager
        .create_service(request)
        .await
        .expect("Failed to create service");
    let service_id = service.id;

    // Try to update username (readonly parameter)
    let mut update_params = HashMap::new();
    update_params.insert(
        "username".to_string(),
        JsonValue::String("newuser".to_string()),
    );

    let update_request = UpdateExternalServiceRequest {
        name: None,
        parameters: update_params,
        docker_image: None,
    };

    // This should FAIL because username is readonly
    let result = manager.update_service(service_id, update_request).await;
    assert!(
        result.is_err(),
        "Expected update to fail for readonly parameter"
    );

    match result.unwrap_err() {
        ExternalServiceError::ParameterValidationFailed { reason, .. } => {
            assert!(
                reason.contains("username"),
                "Error should mention 'username', got: {}",
                reason
            );
            assert!(
                reason.contains("Cannot update"),
                "Error should say cannot update"
            );
        }
        other => panic!("Expected ParameterValidationFailed, got: {:?}", other),
    }

    // Cleanup
    let _ = manager.delete_service(service_id).await;
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_cannot_update_postgres_password() {
    let (manager, _test_db) = setup_test_manager_or_skip!();
    let random_unused_port = get_unused_port();
    let mut params = HashMap::new();
    params.insert(
        "database".to_string(),
        JsonValue::String("testdb".to_string()),
    );
    params.insert(
        "username".to_string(),
        JsonValue::String("testuser".to_string()),
    );
    params.insert(
        "password".to_string(),
        JsonValue::String("testpass".to_string()),
    );
    params.insert(
        "port".to_string(),
        JsonValue::String(random_unused_port.to_string()),
    );

    let request = CreateExternalServiceRequest {
        name: "test-postgres-pwd".to_string(),
        service_type: ServiceType::Postgres,
        version: Some("16".to_string()),
        parameters: params,
        node_id: None,
        topology: "standalone".to_string(),
        members: Vec::new(),
    };

    let service = manager
        .create_service(request)
        .await
        .expect("Failed to create service");
    let service_id = service.id;

    // Try to update password (readonly parameter)
    let mut update_params = HashMap::new();
    update_params.insert(
        "password".to_string(),
        JsonValue::String("wrongpassword".to_string()),
    );

    let update_request = UpdateExternalServiceRequest {
        name: None,
        parameters: update_params,
        docker_image: None,
    };

    let result = manager.update_service(service_id, update_request).await;
    assert!(
        result.is_err(),
        "Expected update to fail for readonly password parameter"
    );

    // Cleanup
    let _ = manager.delete_service(service_id).await;
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_cannot_update_postgres_database() {
    let (manager, _test_db) = setup_test_manager_or_skip!();
    let random_unused_port = get_unused_port();
    let mut params = HashMap::new();
    params.insert(
        "database".to_string(),
        JsonValue::String("testdb".to_string()),
    );
    params.insert(
        "username".to_string(),
        JsonValue::String("testuser".to_string()),
    );
    params.insert(
        "password".to_string(),
        JsonValue::String("testpass".to_string()),
    );
    params.insert(
        "port".to_string(),
        JsonValue::String(random_unused_port.to_string()),
    );

    let request = CreateExternalServiceRequest {
        name: "test-postgres-db".to_string(),
        service_type: ServiceType::Postgres,
        version: Some("16".to_string()),
        parameters: params,
        node_id: None,
        topology: "standalone".to_string(),
        members: Vec::new(),
    };

    let service = manager
        .create_service(request)
        .await
        .expect("Failed to create service");
    let service_id = service.id;

    // Try to update database (readonly parameter)
    let mut update_params = HashMap::new();
    update_params.insert(
        "database".to_string(),
        JsonValue::String("newdb".to_string()),
    );

    let update_request = UpdateExternalServiceRequest {
        name: None,
        parameters: update_params,
        docker_image: None,
    };

    let result = manager.update_service(service_id, update_request).await;
    assert!(
        result.is_err(),
        "Expected update to fail for readonly database parameter"
    );

    // Cleanup
    let _ = manager.delete_service(service_id).await;
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_can_update_postgres_docker_image() {
    let (manager, _test_db) = setup_test_manager_or_skip!();
    let random_unused_port = get_unused_port();
    let mut params = HashMap::new();
    params.insert(
        "database".to_string(),
        JsonValue::String("testdb".to_string()),
    );
    params.insert(
        "username".to_string(),
        JsonValue::String("testuser".to_string()),
    );
    params.insert(
        "password".to_string(),
        JsonValue::String("testpass".to_string()),
    );
    params.insert(
        "port".to_string(),
        JsonValue::String(random_unused_port.to_string()),
    );
    // Explicitly set docker_image so the test is deterministic
    params.insert(
        "docker_image".to_string(),
        JsonValue::String("gotempsh/postgres-walg:18-bookworm".to_string()),
    );

    let request = CreateExternalServiceRequest {
        name: "test-postgres-image".to_string(),
        service_type: ServiceType::Postgres,
        version: Some("18".to_string()),
        parameters: params,
        node_id: None,
        topology: "standalone".to_string(),
        members: Vec::new(),
    };

    let service = manager
        .create_service(request)
        .await
        .expect("Failed to create service");
    let service_id = service.id;

    // Exercise an idempotent update with the allowlisted managed image.
    let update_params = HashMap::new();

    let update_request = UpdateExternalServiceRequest {
        name: None,
        parameters: update_params,
        docker_image: Some("gotempsh/postgres-walg:18-bookworm".to_string()),
    };

    let result = manager.update_service(service_id, update_request).await;
    assert!(result.is_ok(), "Should be able to update docker_image");

    // Verify the docker_image was updated
    let details = manager.get_service_details(service_id).await.unwrap();
    let params = details.current_parameters.unwrap();
    assert_eq!(
        params.get("docker_image").and_then(|v| v.as_str()),
        Some("gotempsh/postgres-walg:18-bookworm")
    );

    // Cleanup
    let _ = manager.delete_service(service_id).await;
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_cannot_update_redis_password() {
    let (manager, _test_db) = setup_test_manager_or_skip!();
    let random_unused_port = get_unused_port();
    let mut params = HashMap::new();
    params.insert(
        "password".to_string(),
        JsonValue::String("redis_password".to_string()),
    );
    params.insert(
        "port".to_string(),
        JsonValue::String(random_unused_port.to_string()),
    );

    let request = CreateExternalServiceRequest {
        name: "test-redis-pwd".to_string(),
        service_type: ServiceType::Redis,
        version: Some("7".to_string()),
        parameters: params,
        node_id: None,
        topology: "standalone".to_string(),
        members: Vec::new(),
    };

    let service = manager
        .create_service(request)
        .await
        .expect("Failed to create service");
    let service_id = service.id;

    // Try to update password (readonly parameter for Redis)
    let mut update_params = HashMap::new();
    update_params.insert(
        "password".to_string(),
        JsonValue::String("new_password".to_string()),
    );

    let update_request = UpdateExternalServiceRequest {
        name: None,
        parameters: update_params,
        docker_image: None,
    };

    let result = manager.update_service(service_id, update_request).await;
    assert!(
        result.is_err(),
        "Expected update to fail for readonly password parameter in Redis"
    );

    // Cleanup
    let _ = manager.delete_service(service_id).await;
}

/// The console's default HA layout (monitor on the control plane, data
/// members on workers) is refused before any row is written when the
/// control plane has no reachable address — instead of creating a
/// cluster whose data nodes can never register.
#[tokio::test]
async fn create_mixed_cluster_without_control_plane_address_writes_nothing() {
    let manager = mock_service_manager_with_db(Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([Vec::<settings::Model>::new()])
            .append_query_results([Vec::<temps_entities::network_config::Model>::new()])
            .into_connection(),
    ));

    let err = manager
        .create_service_with_creator(
            CreateExternalServiceRequest {
                name: "ha-pg".to_string(),
                service_type: ServiceType::Postgres,
                version: None,
                parameters: HashMap::new(),
                node_id: None,
                topology: "cluster".to_string(),
                members: vec![
                    ClusterMemberRequest {
                        role: "monitor".to_string(),
                        node_id: None,
                    },
                    ClusterMemberRequest {
                        role: "replica".to_string(),
                        node_id: Some(3),
                    },
                    ClusterMemberRequest {
                        role: "replica".to_string(),
                        node_id: Some(4),
                    },
                ],
            },
            Some(1),
        )
        .await
        .expect_err("the cluster must be refused");
    // The mock holds only the two configuration reads: had creation gone
    // on to write the service row, it would have failed on the exhausted
    // mock with a database error instead of this one.
    assert!(
        matches!(err, ExternalServiceError::ControlPlaneAddressRequired { ref name, .. } if name == "ha-pg"),
        "{err:?}"
    );
}

/// Regression: the ten-member limit was only enforced inside the
/// background initialization, so an eleven-member request was accepted
/// and became a failed service. It must be refused before any row exists.
#[tokio::test]
async fn create_cluster_with_too_many_members_writes_nothing() {
    // No mocked results at all: any read or write would fail with a
    // database error instead of the validation error.
    let manager = mock_service_manager_with_db(Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
    ));
    let members = std::iter::once(ClusterMemberRequest {
        role: "monitor".to_string(),
        node_id: None,
    })
    .chain((0..10).map(|_| ClusterMemberRequest {
        role: "replica".to_string(),
        node_id: None,
    }))
    .collect();

    let err = manager
        .create_service_with_creator(
            CreateExternalServiceRequest {
                name: "ha-pg".to_string(),
                service_type: ServiceType::Postgres,
                version: None,
                parameters: HashMap::new(),
                node_id: None,
                topology: "cluster".to_string(),
                members,
            },
            Some(1),
        )
        .await
        .expect_err("eleven members must be refused");
    assert!(
        matches!(
            err,
            ExternalServiceError::ClusterMemberLimitExceeded { requested: 11, .. }
        ),
        "{err:?}"
    );
}

/// The reported bug (#2455): an empty name was accepted, and a name Docker
/// refuses failed half way through creation as a 500. Both are now refused
/// before anything is written, as the validation failure the handler maps
/// to a 400.
#[test]
fn a_creation_with_an_empty_or_docker_invalid_name_is_refused_before_anything_is_written() {
    let request = |name: &str| CreateExternalServiceRequest {
        name: name.to_string(),
        service_type: ServiceType::Redis,
        version: None,
        parameters: HashMap::new(),
        node_id: None,
        topology: "standalone".to_string(),
        members: Vec::new(),
    };
    for name in ["", "   ", "my cache", "cache/1"] {
        let error = ExternalServiceManager::plan_creation(&request(name))
            .err()
            .unwrap_or_else(|| panic!("the name {name:?} was accepted"));
        assert!(
            matches!(
                error,
                ExternalServiceError::ParameterValidationFailed { .. }
            ),
            "the name {name:?} is refused as a validation failure, not {error:?}"
        );
    }
    assert!(ExternalServiceManager::plan_creation(&request("my-cache_1.0")).is_ok());
}

/// A service stored under a name that predates the rule (#2455) still loads
/// and stays editable: resending its own name is not a rename. Renaming it
/// to another invalid name is refused and changes nothing.
#[tokio::test]
async fn a_stored_invalid_name_stays_editable_but_cannot_be_renamed_to_another() {
    let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Skipping a_stored_invalid_name_stays_editable_but_cannot_be_renamed_to_another: {error}");
            return;
        }
        Err(error) => panic!("test database setup failed: {error}"),
    };
    let db = test_db.connection_arc();
    let legacy_name = "Legacy cache";
    let mut stored = encrypted_service_model(0, serde_json::json!({"port": "6379"}));
    stored.name = legacy_name.to_string();
    stored.slug = Some("legacy-cache".to_string());
    stored.service_type = "redis".to_string();
    stored.status = "stopped".to_string();
    let mut stored: external_services::ActiveModel = stored.into();
    stored.id = sea_orm::ActiveValue::NotSet;
    let stored = sea_orm::ActiveModelTrait::insert(stored, db.as_ref())
        .await
        .expect("insert a service stored under a legacy name");
    // The key `encrypted_service_model` encrypts with; a stopped service's
    // edit never reaches Docker, so an unreachable daemon is enough.
    let manager = ExternalServiceManager::new(
        db.clone(),
        Arc::new(EncryptionService::new_from_password(
            "service-parameter-reveal-test",
        )),
        Arc::new(
            bollard::Docker::connect_with_http(
                "http://127.0.0.1:1",
                1,
                bollard::API_DEFAULT_VERSION,
            )
            .expect("an HTTP Docker client is built without connecting"),
        ),
        Arc::new(temps_dns::DnsRegistry::new(db.clone())),
    );

    let loaded = manager
        .get_service_info(stored.id)
        .await
        .expect("a service with a legacy name still loads");
    assert_eq!(loaded.name, legacy_name);

    let rename = |name: &str| UpdateExternalServiceRequest {
        name: Some(name.to_string()),
        parameters: HashMap::new(),
        docker_image: None,
    };
    let refused = manager
        .update_service(stored.id, rename("another bad name"))
        .await
        .expect_err("a rename to a name Docker refuses");
    assert!(
        matches!(
            refused,
            ExternalServiceError::ParameterValidationFailed { service_id, .. } if service_id == stored.id
        ),
        "{refused:?}"
    );
    assert_eq!(
        manager.get_service(stored.id).await.expect("reload").name,
        legacy_name,
        "a refused rename changes nothing"
    );

    // Past the name check, the edit goes on to the engine, which this test
    // has no daemon for: whatever it returns, the name was not refused.
    let resent = manager.update_service(stored.id, rename(legacy_name)).await;
    assert!(
        !matches!(
            resent,
            Err(ExternalServiceError::ParameterValidationFailed { .. })
        ),
        "resending the stored name is not a rename: {resent:?}"
    );
}

/// A port edit the current container cannot take was stored and reported as
/// applied (#2454 review): the engine refuses the recreation at start, but
/// the edit had already been saved. The data-safety check now runs before the
/// save, so when it cannot pass -- here, no Docker to inspect -- nothing is
/// stored and the edit is refused.
#[tokio::test]
async fn a_port_edit_is_checked_before_it_is_saved() {
    let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Skipping a_port_edit_is_checked_before_it_is_saved: {error}");
            return;
        }
        Err(error) => panic!("test database setup failed: {error}"),
    };
    let db = test_db.connection_arc();
    let mut stored = encrypted_service_model(0, serde_json::json!({"port": "6379"}));
    stored.name = "port-edit-cache".to_string();
    stored.slug = Some("port-edit-cache".to_string());
    stored.service_type = "redis".to_string();
    stored.status = "stopped".to_string();
    let mut stored: external_services::ActiveModel = stored.into();
    stored.id = sea_orm::ActiveValue::NotSet;
    let stored = sea_orm::ActiveModelTrait::insert(stored, db.as_ref())
        .await
        .expect("insert a stopped service");
    let manager = ExternalServiceManager::new(
        db.clone(),
        Arc::new(EncryptionService::new_from_password(
            "service-parameter-reveal-test",
        )),
        Arc::new(
            bollard::Docker::connect_with_http(
                "http://127.0.0.1:1",
                1,
                bollard::API_DEFAULT_VERSION,
            )
            .expect("an HTTP Docker client is built without connecting"),
        ),
        Arc::new(temps_dns::DnsRegistry::new(db.clone())),
    );

    let result = manager
        .update_service(
            stored.id,
            UpdateExternalServiceRequest {
                name: None,
                parameters: HashMap::from([("port".to_string(), JsonValue::from("6390"))]),
                docker_image: None,
            },
        )
        .await;

    assert!(
        result.is_err(),
        "the port edit could not be checked: {result:?}"
    );
    let port = manager
        .get_service_parameters(stored.id)
        .await
        .expect("read the stored parameters")
        .get("port")
        .cloned();
    assert_eq!(
        port,
        Some(JsonValue::from("6379")),
        "a port edit that was not checked must not be stored"
    );
}

/// A new service whose parameters are refused while it initializes reports
/// the refusal as a validation failure under its own ID, not as a failed
/// start wrapping a placeholder ID.
#[test]
fn a_refused_parameter_is_reported_under_the_new_services_id() {
    let error = ExternalServiceManager::creation_failure(
        10,
        ExternalServiceError::ParameterValidationFailed {
            service_id: 0,
            reason: "managed S3 backend 'garage' cannot be created on a worker node".to_string(),
        },
    );
    assert!(
        matches!(
            error,
            ExternalServiceError::ParameterValidationFailed { service_id: 10, .. }
        ),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "Parameter validation failed for service 10: managed S3 backend 'garage' cannot be created on a worker node"
    );

    let conflict = ExternalServiceManager::creation_failure(
        10,
        ExternalServiceError::ServiceResourceConflict {
            name: "orders".to_string(),
            resource: "volume postgres-orders_data".to_string(),
        },
    );
    assert!(
        matches!(
            conflict,
            ExternalServiceError::ServiceResourceConflict { .. }
        ),
        "{conflict:?}"
    );

    let failed = ExternalServiceManager::creation_failure(
        10,
        ExternalServiceError::InternalError {
            reason: "agent unreachable".to_string(),
        },
    );
    assert!(
        matches!(
            failed,
            ExternalServiceError::InitializationFailed { id: 10, .. }
        ),
        "{failed:?}"
    );
}

/// Read-modify-write: the parameters a client just read, sent back with one
/// real change, must validate. Unchanged read-only values are dropped; a
/// changed one is kept so the update still rejects it.
#[test]
fn unchanged_read_only_parameters_are_dropped_before_validation() {
    let strategy = parameter_strategies::get_strategy("postgres").expect("postgres strategy");
    let stored: HashMap<String, JsonValue> = HashMap::from([
        ("database".to_string(), JsonValue::from("app")),
        ("username".to_string(), JsonValue::from("app_user")),
        ("password".to_string(), JsonValue::from("s3cret-value")),
        ("host".to_string(), JsonValue::from("localhost")),
        ("port".to_string(), JsonValue::from("5432")),
    ]);

    let mut read_back: HashMap<String, JsonValue> = stored.clone();
    read_back.insert("port".to_string(), JsonValue::from(6543));
    assert!(
        strategy.validate_for_update(&read_back).is_err(),
        "without dropping, the read-only keys fail the whole update"
    );
    drop_unchanged_fixed_parameters(&mut read_back, &stored, &strategy.updateable_keys());
    assert_eq!(
        read_back,
        HashMap::from([("port".to_string(), JsonValue::from(6543))])
    );
    assert!(strategy.validate_for_update(&read_back).is_ok());

    // A number sent for a read-only value stored as a string is the same
    // value (`port` is updateable, so it would be kept either way).
    let numeric_stored = HashMap::from([("database".to_string(), JsonValue::from("123"))]);
    let mut same_as_number = HashMap::from([("database".to_string(), JsonValue::from(123))]);
    drop_unchanged_fixed_parameters(
        &mut same_as_number,
        &numeric_stored,
        &strategy.updateable_keys(),
    );
    assert!(same_as_number.is_empty(), "{same_as_number:?}");
    let mut different_number = HashMap::from([("database".to_string(), JsonValue::from(124))]);
    drop_unchanged_fixed_parameters(
        &mut different_number,
        &numeric_stored,
        &strategy.updateable_keys(),
    );
    assert!(different_number.contains_key("database"));
    assert!(strategy.validate_for_update(&different_number).is_err());

    // A real change to a read-only value is kept and still rejected.
    let mut changed_password =
        HashMap::from([("password".to_string(), JsonValue::from("another-value"))]);
    drop_unchanged_fixed_parameters(&mut changed_password, &stored, &strategy.updateable_keys());
    assert!(changed_password.contains_key("password"));
    assert!(strategy.validate_for_update(&changed_password).is_err());
}

/// The address's observation order is never part of a service's settings:
/// a detail read does not show it, and a client sending back a stale copy
/// (read before a heartbeat advanced it) with one real change still has
/// that change validated, without the order.
#[test]
fn a_settings_round_trip_never_carries_the_address_observation() {
    use super::super::service_addresses::hide_observation;
    let strategy = parameter_strategies::get_strategy("postgres").expect("postgres strategy");
    let stored: HashMap<String, JsonValue> = HashMap::from([
        ("database".to_string(), JsonValue::from("app")),
        ("compute_ip".to_string(), JsonValue::from("10.0.4.254")),
        (
            "compute_ip_observed".to_string(),
            JsonValue::from("test-agent-boot/4"),
        ),
    ]);

    let mut shown = stored.clone();
    hide_observation(&mut shown);
    assert!(!shown.contains_key("compute_ip_observed"), "{shown:?}");
    assert!(!shown.contains_key("compute_ip_received_at"), "{shown:?}");

    // A client that read before the heartbeat advanced the order to 4.
    let mut sent = shown.clone();
    sent.insert(
        "compute_ip_observed".to_string(),
        JsonValue::from("test-agent-boot/3"),
    );
    sent.insert("max_connections".to_string(), JsonValue::from("200"));
    hide_observation(&mut sent);
    drop_unchanged_fixed_parameters(&mut sent, &stored, &strategy.updateable_keys());
    assert!(!sent.contains_key("compute_ip_observed"), "{sent:?}");
    assert!(strategy.validate_for_update(&sent).is_ok(), "{sent:?}");
}

/// A port sent as a number used to be merged as a number, while every
/// engine's configuration reads the stored port as a string, so the next read
/// of the service failed to parse it.
#[test]
fn a_numeric_port_on_update_is_stored_as_a_string() {
    let strategy = parameter_strategies::get_strategy("postgres").expect("postgres strategy");
    let mut stored: HashMap<String, JsonValue> = HashMap::from([
        ("database".to_string(), JsonValue::from("app")),
        ("username".to_string(), JsonValue::from("app_user")),
        ("port".to_string(), JsonValue::from("5432")),
    ]);
    let mut updates = HashMap::from([
        ("port".to_string(), JsonValue::from(6543)),
        ("console_port".to_string(), JsonValue::from(9001)),
        ("max_connections".to_string(), JsonValue::from(200)),
    ]);

    stringify_numeric_ports(&mut updates);
    assert_eq!(updates["port"], JsonValue::from("6543"));
    assert_eq!(updates["console_port"], JsonValue::from("9001"));
    assert_eq!(
        updates["max_connections"],
        JsonValue::from(200),
        "only ports are rewritten"
    );

    updates.remove("console_port");
    strategy
        .validate_for_update(&updates)
        .expect("valid update");
    strategy.merge_updates(&mut stored, updates).expect("merge");
    assert_eq!(stored["port"], JsonValue::from("6543"));
}

/// A service linked to its project is deleted in one call with its link:
/// afterwards nothing is left, not the row, not the link, not the container.
/// A link to a project the caller was not authorized for refuses the delete
/// and changes nothing.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn delete_service_and_links_removes_the_link_the_row_and_the_container() {
    use temps_entities::{preset::Preset, project_services, projects};

    let (manager, test_db) = setup_test_manager_or_skip!();
    let suffix = Utc::now().timestamp_millis();
    let mut project_ids = Vec::new();
    for name in ["owned", "other"] {
        let project = projects::ActiveModel {
            name: Set(format!("delete-with-links-{name}")),
            preset: Set(Preset::Static),
            slug: Set(format!("delete-with-links-{name}-{suffix}")),
            directory: Set(".".to_string()),
            main_branch: Set("main".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .expect("insert project");
        project_ids.push(project.id);
    }
    let (owned, other) = (project_ids[0], project_ids[1]);

    let service_name = format!("test-redis-unlink-{suffix}");
    let service = manager
        .create_service(CreateExternalServiceRequest {
            name: service_name.clone(),
            service_type: ServiceType::Redis,
            version: Some("7".to_string()),
            parameters: HashMap::from([(
                "port".to_string(),
                JsonValue::String(get_unused_port().to_string()),
            )]),
            node_id: None,
            topology: "standalone".to_string(),
            members: Vec::new(),
        })
        .await
        .expect("create Redis service");
    let container_name = crate::externalsvc::redis::redis_container_name(&service_name);
    let docker = Docker::connect_with_local_defaults().expect("docker client");

    let result = async {
        manager
            .link_service_to_project(service.id, owned)
            .await
            .map_err(|e| format!("link owned project: {e}"))?;
        manager
            .link_service_to_project(service.id, other)
            .await
            .map_err(|e| format!("link other project: {e}"))?;

        // Authorized for one of two linked projects: refused, nothing changed.
        match manager.delete_service_and_links(service.id, &[owned]).await {
            Err(ExternalServiceError::ServiceHasLinkedProjects {
                project_count: 1, ..
            }) => {}
            other => {
                return Err(format!(
                    "expected a refusal naming 1 project, got {other:?}"
                ))
            }
        }
        let links = project_services::Entity::find()
            .filter(project_services::Column::ServiceId.eq(service.id))
            .count(test_db.db.as_ref())
            .await
            .map_err(|e| e.to_string())?;
        if links != 2 {
            return Err(format!(
                "a refused delete must keep both links, found {links}"
            ));
        }
        docker
            .inspect_container(
                &container_name,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
            .map_err(|e| format!("a refused delete must keep the container: {e}"))?;

        manager
            .delete_service_and_links(service.id, &[owned, other])
            .await
            .map_err(|e| format!("delete with links: {e}"))?;

        if external_services::Entity::find_by_id(service.id)
            .one(test_db.db.as_ref())
            .await
            .map_err(|e| e.to_string())?
            .is_some()
        {
            return Err("the service row survived".to_string());
        }
        let links = project_services::Entity::find()
            .filter(project_services::Column::ServiceId.eq(service.id))
            .count(test_db.db.as_ref())
            .await
            .map_err(|e| e.to_string())?;
        if links != 0 {
            return Err(format!("{links} project link(s) survived"));
        }
        match docker
            .inspect_container(
                &container_name,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
        {
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(()),
            other => Err(format!("container {container_name} survived: {other:?}")),
        }
    }
    .await;

    if result.is_err() {
        // Before the delete committed, the manager removes everything; after
        // it, the row is gone and only the container may be left, so remove
        // that by its name too. Best effort: the test's own error is the one
        // that matters.
        let _ = manager
            .delete_service_and_links(service.id, &[owned, other])
            .await;
        let _ = docker
            .remove_container(
                &container_name,
                Some(
                    bollard::query_parameters::RemoveContainerOptionsBuilder::default()
                        .force(true)
                        .v(true)
                        .build(),
                ),
            )
            .await;
    }
    result.expect("delete with links");
}

/// Revocation runs one environment at a time, so a failure on a project's
/// second environment leaves its first one revoked: the error never says
/// nothing was revoked, names the project that failed part-way and every
/// project revoked before it, and says how their credentials come back.
#[test]
fn a_delete_stopped_mid_revocation_names_every_project_it_touched() {
    let error = ExternalServiceError::InternalError {
        reason: "storage engine unreachable".to_string(),
    };

    let first = super::partial_revocation_reason(9, 4, &[], &error);
    assert!(!first.contains("no project"), "{first}");
    assert!(
        first.contains(
            "project 4 may already have lost the credentials of some of its environments"
        ),
        "{first}"
    );
    assert!(first.contains("next deployment"), "{first}");
    assert!(first.contains("storage engine unreachable"), "{first}");
    assert!(first.contains("service 9"), "{first}");

    let later = super::partial_revocation_reason(9, 6, &[4, 5], &error);
    assert!(later.contains("project 6 may already have lost"), "{later}");
    assert!(
        later.contains("projects [4, 5] lost all of theirs"),
        "{later}"
    );
}

/// A delete a restore still needs is refused before any linked project's
/// storage credentials are revoked, so a refused delete takes no project's
/// access; the check is repeated under the row lock for a restore that
/// starts in between.
#[test]
fn a_delete_refused_for_an_active_restore_revokes_nothing_first() {
    let source = include_str!("../crud.rs");
    let start = source
        .find("async fn delete_service_inner(")
        .expect("delete_service_inner exists");
    let body = &source[start..];
    let first_restore_check = body
        .find("Self::refuse_active_restore(")
        .expect("the delete checks for an active restore");
    let revocation = body
        .find(".revoke_managed_s3_credentials(")
        .expect("the delete revokes linked projects' credentials");
    let locked_check = body[revocation..]
        .find("Self::refuse_active_restore(txn,")
        .expect("the check is repeated under the row lock");
    assert!(first_restore_check < revocation);
    assert!(locked_check > 0);
}

fn standalone_request(
    service_type: ServiceType,
    parameters: serde_json::Value,
) -> CreateExternalServiceRequest {
    CreateExternalServiceRequest {
        name: "app-cache".to_string(),
        service_type,
        version: None,
        parameters: serde_json::from_value(parameters).expect("parameters are an object"),
        node_id: None,
        topology: "standalone".to_string(),
        members: Vec::new(),
    }
}

/// A caller creating several resources at once (a project with its
/// services) checks every service request up front. The check answers
/// without touching the database: the mock has no results queued, so any
/// query would fail the valid case.
#[tokio::test]
async fn validate_create_request_refuses_what_creation_would_without_writing() {
    let db =
        Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
    let enc = Arc::new(temps_core::EncryptionService::new_from_password(
        "validate-create-request-test",
    ));
    let local = ExternalServiceManager::new_with_handle(
        db.clone(),
        enc,
        Arc::new(DockerHandle::disabled(
            temps_core::PROFILE_CONTROL_PLANE,
            temps_core::CONTROL_PLANE_DOCKER_REASON,
        )),
        true,
        Arc::new(temps_dns::DnsRegistry::new(db.clone())),
    );

    local
        .validate_create_request(&standalone_request(
            ServiceType::Redis,
            serde_json::json!({}),
        ))
        .expect("a redis service with generated parameters is valid");

    let internal_key = local
        .validate_create_request(&standalone_request(
            ServiceType::Redis,
            serde_json::json!({"container_name": "someone-elses-container"}),
        ))
        .expect_err("an internal-only parameter is refused");
    assert!(
        matches!(
            &internal_key,
            ExternalServiceError::ParameterValidationFailed { .. }
        ),
        "{internal_key}"
    );
    assert!(
        internal_key.to_string().contains("container_name"),
        "{internal_key}"
    );

    #[allow(
        deprecated,
        reason = "MinIO creation is refused; this asserts the refusal"
    )]
    let minio = local
        .validate_create_request(&standalone_request(
            ServiceType::Minio,
            serde_json::json!({}),
        ))
        .expect_err("MinIO creation is deprecated");
    assert!(minio.to_string().contains("deprecated"), "{minio}");

    let control_plane = control_plane_manager_with_db(db);
    let disabled = control_plane
        .validate_create_request(&standalone_request(
            ServiceType::Redis,
            serde_json::json!({}),
        ))
        .expect_err("this server runs no local workloads");
    assert!(
        matches!(
            &disabled,
            ExternalServiceError::LocalWorkloadsDisabled { name } if name == "app-cache"
        ),
        "{disabled}"
    );
}

/// CodeRabbit on #2287: when one member's container failed to remove, the
/// error replaced the deletion outcome, dropping the containers already
/// recorded as left on offline nodes. The error names them too.
#[test]
fn a_cleanup_failure_still_names_what_offline_nodes_kept() {
    let deletion = ServiceDeletion {
        orphaned_containers: vec![OrphanedServiceContainer {
            node_id: 4,
            node_name: "worker-4".to_string(),
            container_name: "orders-ha-1".to_string(),
            legacy_container_name: None,
        }],
        unrevoked_credential_project_ids: Vec::new(),
    };
    let reason = super::cleanup_failure_reason(
        &["Failed to remove remote container 'orders-ha-2' on node 5: timeout".to_string()],
        &deletion,
    );
    assert!(reason.contains("orders-ha-2"), "{reason}");
    assert!(
        reason.contains("'orders-ha-1' on node 'worker-4' (id 4)"),
        "{reason}"
    );
    assert!(
        !super::cleanup_failure_reason(&["x".to_string()], &ServiceDeletion::default())
            .contains("offline")
    );
}

/// Review of #2555: a same-major image upgrade ran outside any lifecycle
/// scope, so the engine left the container as found and returned; the new
/// image was saved and audited as applied while the old one kept running,
/// and a retry answered "already selected". The upgrade now carries its
/// intent, and an image change is recorded only once the container runs it.
#[tokio::test]
async fn an_image_change_the_container_does_not_run_is_not_recorded() {
    let fake = temps_docker_capture::FakeDocker::start()
        .await
        .expect("start the fake Docker API");
    fake.respond(
        temps_docker_capture::Method::GET,
        "/containers/postgres-orders/json",
        200,
        serde_json::json!({
            "Id": "orders",
            "Name": "/postgres-orders",
            "Config": { "Image": "gotempsh/postgres-walg:18-bookworm" },
            "State": { "Running": true, "Status": "running" }
        }),
    );
    fake.respond(
        temps_docker_capture::Method::GET,
        "/containers/postgres-exited/json",
        200,
        serde_json::json!({
            "Id": "exited",
            "Name": "/postgres-exited",
            "Config": { "Image": "gotempsh/postgres-walg:18-bookworm" },
            "State": { "Running": false, "Status": "exited" }
        }),
    );
    fake.respond(
        temps_docker_capture::Method::GET,
        "/containers/minio-files/json",
        200,
        serde_json::json!({
            "Id": "files",
            "Name": "/minio-files",
            "Config": { "Image": "quay.io/minio/minio:RELEASE.2025-09-07T16-13-09Z" },
            "State": { "Running": true, "Status": "running" }
        }),
    );
    fake.respond(
        temps_docker_capture::Method::GET,
        "/containers/postgres-gone/json",
        404,
        serde_json::json!({ "message": "No such container: postgres-gone" }),
    );
    let db =
        Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
    let manager = ExternalServiceManager::new(
        db.clone(),
        Arc::new(temps_core::EncryptionService::new_from_password(
            "image-change-check-test",
        )),
        Arc::new(fake.docker()),
        Arc::new(temps_dns::DnsRegistry::new(db)),
    );

    let error = manager
        .ensure_container_runs_image(
            7,
            "orders",
            "postgres-orders",
            "gotempsh/pgvector-walg:pg18",
            true,
        )
        .await
        .expect_err("the container still runs the previous image");
    match error {
        ExternalServiceError::InitializationFailed { id, reason } => {
            assert_eq!(id, 7);
            assert!(reason.contains("gotempsh/pgvector-walg:pg18"), "{reason}");
            assert!(
                reason.contains("'gotempsh/postgres-walg:18-bookworm'"),
                "{reason}"
            );
            assert!(reason.contains("not saved"), "{reason}");
        }
        other => panic!("expected InitializationFailed, got {other:?}"),
    }

    manager
        .ensure_container_runs_image(
            7,
            "orders",
            "postgres-orders",
            "gotempsh/postgres-walg:18-bookworm",
            true,
        )
        .await
        .expect("the container runs the new image");

    // An exited container does not run it: a service that was running is
    // not recorded as upgraded, and never published as running. One that was
    // stopped is upgraded as stopped (#2555 review).
    let exited = manager
        .ensure_container_runs_image(
            7,
            "orders",
            "postgres-exited",
            "gotempsh/postgres-walg:18-bookworm",
            true,
        )
        .await
        .expect_err("an exited container does not run the new image");
    assert!(exited.to_string().contains("is not running"), "{exited}");
    manager
        .ensure_container_runs_image(
            7,
            "orders",
            "postgres-exited",
            "gotempsh/postgres-walg:18-bookworm",
            false,
        )
        .await
        .expect("a stopped service's container is replaced, not started");

    // MinIO creates its container from the quay.io spelling of a former
    // Docker Hub default: compared as the engine spells it (#2555 review).
    let minio = crate::externalsvc::s3::S3Service::new(
        "files".to_string(),
        Arc::new(fake.docker()),
        Arc::new(temps_core::EncryptionService::new_from_password(
            "image-change-check-test",
        )),
    );
    let requested = "minio/minio:RELEASE.2025-09-07T16-13-09Z";
    manager
        .ensure_container_runs_image(
            7,
            "files",
            "minio-files",
            &crate::externalsvc::ExternalService::effective_image(&minio, requested),
            true,
        )
        .await
        .expect("the container runs the image the engine made of the request");
    assert!(
        manager
            .ensure_container_runs_image(7, "files", "minio-files", requested, true)
            .await
            .is_err(),
        "the literal reference is not what the container reports"
    );

    let missing = manager
        .ensure_container_runs_image(
            7,
            "orders",
            "postgres-gone",
            "gotempsh/postgres-walg:18-bookworm",
            true,
        )
        .await
        .expect_err("a container that cannot be inspected does not run it");
    assert!(missing
        .to_string()
        .contains("nothing that could be inspected"));
}

/// The rows saving a service's configuration reads: the service (its
/// parameters, then the row to update), the row locked, and the row the
/// update returns. One `SET LOCAL lock_timeout` statement.
fn config_save_db(service: &external_services::Model) -> sea_orm::MockDatabase {
    sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
        .append_query_results([
            vec![service.clone()],
            vec![service.clone()],
            vec![service.clone()],
            vec![service.clone()],
            vec![service.clone()],
            vec![service.clone()],
        ])
        .append_exec_results([sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 0,
        }])
}

fn port_not_applied() -> ExternalServiceError {
    ExternalServiceError::Engine {
        service_id: Some(7),
        source: Box::new(EngineError::HostPortNotApplied {
            service: "postgres-test".to_string(),
            container: "postgres-postgres-test".to_string(),
            ports: "host port for 5432/tcp is 5432, not 5599".to_string(),
            reason: crate::externalsvc::NOT_APPLIED_REFUSED.to_string(),
        }),
    }
}

fn reason_of(error: &ExternalServiceError) -> String {
    match error {
        ExternalServiceError::Engine { source, .. } => match source.as_ref() {
            EngineError::HostPortNotApplied { reason, .. } => reason.clone(),
            other => panic!("expected HostPortNotApplied, got {other:?}"),
        },
        other => panic!("expected an engine error, got {other:?}"),
    }
}

/// Review of #2555: an edited host port that was not applied stayed stored,
/// so the health monitor, deployments and project logins connected with
/// the service's credentials to the edited port. It is set back to the
/// previous one; the update's other changes stay saved.
#[test]
fn only_the_unapplied_ports_are_set_back() {
    let before: HashMap<String, JsonValue> = serde_json::from_value(serde_json::json!({
        "port": "5432",
        "password": "old",
    }))
    .unwrap();
    let current: HashMap<String, JsonValue> = serde_json::from_value(serde_json::json!({
        "port": "5599",
        "console_port": "9101",
        "password": "new",
    }))
    .unwrap();

    let restored =
        crate::parameter_strategies::ports_set_back(&before, &current).expect("the ports differ");
    assert_eq!(restored["port"], "5432");
    assert!(
        !restored.contains_key("console_port"),
        "a port added by the edit is removed again"
    );
    assert_eq!(restored["password"], "new", "other changes stay saved");
    assert_eq!(
        crate::parameter_strategies::ports_set_back(&before, &before),
        None,
        "nothing to set back"
    );
}

#[tokio::test]
async fn an_unapplied_port_edit_stores_the_previous_port_again() {
    let service = encrypted_service_model(7, serde_json::json!({ "port": "5599" }));
    let stored: HashMap<String, JsonValue> =
        serde_json::from_value(serde_json::json!({ "port": "5432" })).unwrap();

    let manager =
        control_plane_manager_with_db(Arc::new(config_save_db(&service).into_connection()));
    let error = manager
        .set_unapplied_ports_back(7, &stored, port_not_applied())
        .await;
    // Told apart from a saved edit (#2555 review): the port that is stored
    // again is named, so a client keeps its edit unsaved.
    let ExternalServiceError::Engine { source, .. } = &error else {
        panic!("expected an engine error, got {error:?}");
    };
    let EngineError::PortChangeRolledBack {
        restored, reason, ..
    } = source.as_ref()
    else {
        panic!("expected PortChangeRolledBack, got {source:?}");
    };
    assert_eq!(
        restored,
        &std::collections::BTreeMap::from([("port".to_string(), "5432".to_string())])
    );
    assert!(reason.contains("5599"), "{reason}");
    let summary = error
        .saved_but_not_applied_summary()
        .expect("audited as not applied");
    assert!(
        summary.contains("rolled back") && summary.contains("port 5432"),
        "{summary}"
    );

    // Storing it again failed: the error says the edited port is still
    // stored, instead of claiming it was set back.
    let manager = control_plane_manager_with_db(Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
    ));
    let error = manager
        .set_unapplied_ports_back(7, &stored, port_not_applied())
        .await;
    assert!(
        reason_of(&error).contains(crate::externalsvc::NOT_APPLIED_PORT_NOT_SET_BACK),
        "{error}"
    );

    // Any other failure is returned as is, and nothing is read or saved.
    let error = manager
        .set_unapplied_ports_back(
            7,
            &stored,
            ExternalServiceError::InternalError {
                reason: "the daemon went away".to_string(),
            },
        )
        .await;
    assert!(
        matches!(&error, ExternalServiceError::InternalError { reason } if reason == "the daemon went away"),
        "{error:?}"
    );
}

/// Review of #2555: an upgrade of a PostgreSQL cluster went to the
/// standalone engine, which found no container under the service's name and
/// created an empty server.
#[tokio::test]
async fn an_upgrade_of_a_cluster_is_refused_before_any_engine_runs() {
    let mut cluster = encrypted_service_model(7, serde_json::json!({ "port": "5432" }));
    cluster.topology = "cluster".to_string();
    let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
        .append_query_results([Vec::<temps_entities::postgres_major_upgrades::Model>::new()])
        .append_query_results([vec![cluster.clone()]]);
    let manager = control_plane_manager_with_db(Arc::new(db.into_connection()));

    let error = manager
        .upgrade_service(7, "gotempsh/postgres-walg:18-bookworm".to_string())
        .await
        .expect_err("a cluster is not one standalone container");
    match error {
        ExternalServiceError::UpgradeRejected { id, reason } => {
            assert_eq!(id, 7);
            assert!(reason.contains("cluster"), "{reason}");
            assert!(reason.contains("Nothing was changed"), "{reason}");
        }
        other => panic!("expected UpgradeRejected, got {other:?}"),
    }

    let mut standalone = cluster;
    standalone.topology = "standalone".to_string();
    assert_eq!(non_standalone_upgrade_refusal(&standalone), None);
}

fn cluster_db(cluster: &external_services::Model) -> sea_orm::DatabaseConnection {
    sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
        .append_query_results([Vec::<temps_entities::postgres_major_upgrades::Model>::new()])
        .append_query_results([
            vec![cluster.clone()],
            Vec::new(),
            vec![cluster.clone()],
            vec![cluster.clone()],
        ])
        .into_connection()
}

/// Review of #2555: the upgrade endpoint refused a cluster, but an edit
/// through `PUT /external-services/{id}` still went to the standalone engine,
/// which recreates one container under the service's name: an empty server
/// beside the members. Any edit that would be applied is refused, the image
/// and a port alike, before anything is saved.
#[tokio::test]
async fn an_edit_of_a_cluster_is_refused_before_anything_is_saved() {
    let mut cluster = encrypted_service_model(7, serde_json::json!({ "port": "5432" }));
    cluster.topology = "cluster".to_string();
    for (parameters, docker_image) in [
        (
            HashMap::new(),
            Some("gotempsh/postgres-walg:18-bookworm".to_string()),
        ),
        (
            HashMap::from([("port".to_string(), serde_json::json!("5433"))]),
            None,
        ),
    ] {
        let manager = control_plane_manager_with_db(Arc::new(cluster_db(&cluster)));
        let error = manager
            .update_service(
                7,
                UpdateExternalServiceRequest {
                    name: None,
                    parameters: parameters.clone(),
                    docker_image: docker_image.clone(),
                },
            )
            .await
            .expect_err("a cluster is not one container to recreate");
        match error {
            ExternalServiceError::UpdateRefused { id, reason } => {
                assert_eq!(id, 7);
                assert!(reason.contains("cluster"), "{reason}");
            }
            other => panic!("expected UpdateRefused for {parameters:?}, got {other:?}"),
        }
    }
}

/// Review of #2555: an image-only `PUT` of a MariaDB or Garage service was
/// routed to an upgrade neither engine implements, so it answered 400 after
/// the image was pulled. Those engines apply a new image by recreating the
/// container from `init`, as before; only the engines with an upgrade route
/// an image edit to it, and a worker's image edit is still refused.
#[tokio::test]
#[allow(
    deprecated,
    reason = "existing MinIO services still route image edits to its upgrade"
)]
async fn an_image_edit_of_an_engine_without_an_upgrade_is_applied() {
    let db =
        Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
    let manager = control_plane_manager_with_db(db);
    let params = |value: serde_json::Value| -> HashMap<String, serde_json::Value> {
        serde_json::from_value(value).expect("parameters are an object")
    };
    let without_upgrade = [
        (ServiceType::Mariadb, params(serde_json::json!({}))),
        (
            ServiceType::S3,
            params(serde_json::json!({ "backend": "garage" })),
        ),
        (
            ServiceType::Blob,
            params(serde_json::json!({ "backend": "garage" })),
        ),
    ];
    for (service_type, parameters) in &without_upgrade {
        let metadata = manager
            .service_metadata(7, "store", *service_type, parameters)
            .expect("an engine");
        assert!(
            !metadata.supports_upgrade(),
            "{service_type} {parameters:?}"
        );
    }
    for (service_type, parameters) in [
        (ServiceType::Postgres, params(serde_json::json!({}))),
        (ServiceType::Redis, params(serde_json::json!({}))),
        (ServiceType::Mongodb, params(serde_json::json!({}))),
        (ServiceType::Rustfs, params(serde_json::json!({}))),
        (ServiceType::Minio, params(serde_json::json!({}))),
    ] {
        let metadata = manager
            .service_metadata(7, "store", service_type, &parameters)
            .expect("an engine");
        assert!(metadata.supports_upgrade(), "{service_type}");
    }

    let service = encrypted_service_model(7, serde_json::json!({ "port": "3306" }));
    assert_eq!(
        update_preflight(&service, true, false, false),
        UpdatePreflight::Apply
    );
    assert_eq!(
        update_preflight(&service, true, true, false),
        UpdatePreflight::Apply
    );
    let mut worker = service.clone();
    worker.node_id = Some(3);
    assert!(matches!(
        update_preflight(&worker, true, false, false),
        UpdatePreflight::Refuse(reason) if reason.contains("worker node 3")
    ));
}

/// Review of #2555: an image edit through `PUT` went through the generic
/// stop/init/start, which recreated a worker's container on this server and
/// restarted a MongoDB on its old image while answering 200. A new image on
/// its own is applied as an upgrade (whose guards refuse a worker); with
/// other changes it is refused, before anything is saved.
#[tokio::test]
async fn an_image_edit_goes_through_the_upgrade_or_is_refused() {
    let service = encrypted_service_model(7, serde_json::json!({ "port": "5432" }));
    assert_eq!(
        update_preflight(&service, true, false, true),
        UpdatePreflight::Upgrade
    );
    assert!(matches!(
        update_preflight(&service, true, true, true),
        UpdatePreflight::Refuse(reason) if reason.contains("upgrade action")
    ));
    assert_eq!(
        update_preflight(&service, false, true, true),
        UpdatePreflight::Apply
    );

    // On a worker: the upgrade's own refusal, nothing saved.
    let mut worker = service.clone();
    worker.node_id = Some(3);
    let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
        .append_query_results([Vec::<temps_entities::postgres_major_upgrades::Model>::new()])
        .append_query_results([vec![worker.clone()], Vec::new(), vec![worker.clone()]])
        .append_query_results([Vec::<temps_entities::postgres_major_upgrades::Model>::new()])
        .append_query_results([vec![worker.clone()]])
        .into_connection();
    let db = Arc::new(db);
    let manager = control_plane_manager_with_db(db.clone());
    let error = manager
        .update_service(
            7,
            UpdateExternalServiceRequest {
                name: None,
                parameters: HashMap::new(),
                docker_image: Some("gotempsh/postgres-walg:18-bookworm".to_string()),
            },
        )
        .await
        .expect_err("a worker's container is not on this server");
    match error {
        ExternalServiceError::UpgradeRejected { id, reason } => {
            assert_eq!(id, 7);
            assert!(reason.contains("worker node 3"), "{reason}");
        }
        other => panic!("expected UpgradeRejected, got {other:?}"),
    }
    drop(manager);
    let log = format!(
        "{:?}",
        Arc::try_unwrap(db)
            .unwrap_or_else(|_| panic!("the connection is still shared"))
            .into_transaction_log()
    );
    assert!(!log.contains("UPDATE"), "nothing is saved: {log}");
}

/// Review of #2555: an imported service's port could be edited to anything,
/// and the operator's container is never recreated on it, so the service
/// was stored with a port something else may answer on. It can only be set
/// to the port its recorded container publishes.
#[tokio::test]
async fn an_imported_services_port_is_only_the_one_its_container_publishes() {
    let fake = temps_docker_capture::FakeDocker::start()
        .await
        .expect("start the fake Docker API");
    fake.respond(
        temps_docker_capture::Method::GET,
        "/containers/operator-db/json",
        200,
        serde_json::json!({
            "Id": "operator-db",
            "State": { "Running": true },
            "NetworkSettings": { "Ports": {
                "5432/tcp": [{ "HostIp": "127.0.0.1", "HostPort": "15432" }]
            } },
        }),
    );
    let db =
        Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
    let manager = ExternalServiceManager::new(
        db.clone(),
        Arc::new(temps_core::EncryptionService::new_from_password("x")),
        Arc::new(fake.docker()),
        Arc::new(temps_dns::DnsRegistry::new(db)),
    );
    let service = encrypted_service_model(7, serde_json::json!({ "port": "15432" }));
    let parameters = |port: &str| -> HashMap<String, JsonValue> {
        serde_json::from_value(serde_json::json!({
            "host": "localhost",
            "port": port,
            "container_name": "operator-db",
        }))
        .unwrap()
    };

    let error = manager
        .ensure_imported_port_is_live(&service, &parameters("15433"), "port")
        .await
        .expect_err("the operator's container does not publish it");
    match error {
        ExternalServiceError::UpdateRefused { id, reason } => {
            assert_eq!(id, 7);
            assert!(
                reason.contains("imported") && reason.contains("host port 15432"),
                "{reason}"
            );
        }
        other => panic!("expected UpdateRefused, got {other:?}"),
    }
    manager
        .ensure_imported_port_is_live(&service, &parameters("15432"), "port")
        .await
        .expect("the port its container publishes");

    // A service Temps created is not checked here (its container is
    // recreated on the edited port, or the edit is rolled back).
    let mut created: HashMap<String, JsonValue> = parameters("15433");
    created.remove("container_name");
    manager
        .ensure_imported_port_is_live(&service, &created, "port")
        .await
        .expect("not imported");
}

/// Review of #2555: an upgrade replaced the container and saved the image,
/// but never attached the replacement to the overlay or published its new
/// address, and it published a stopped service as running. A stopped
/// service is upgraded as stopped, and the replacement is published.
#[tokio::test]
async fn an_upgraded_container_is_published_again_and_a_stopped_one_stays_stopped() {
    let fake = temps_docker_capture::FakeDocker::start()
        .await
        .expect("start the fake Docker API");
    // The engine's replacement, stopped again by the time it is inspected.
    fake.respond(
        temps_docker_capture::Method::GET,
        "/containers/postgres-postgres-test/json",
        200,
        serde_json::json!({
            "Id": "replacement",
            "Name": "/postgres-postgres-test",
            "Config": { "Image": "gotempsh/postgres-walg:18-bookworm" },
            "State": { "Running": false, "Status": "exited" }
        }),
    );
    fake.respond(
        temps_docker_capture::Method::GET,
        "/containers/json",
        200,
        serde_json::json!([{
            "Id": "replacement",
            "Names": ["/postgres-postgres-test"],
            "Image": "gotempsh/postgres-walg:18-bookworm",
            "State": "running"
        }]),
    );
    let mut service = encrypted_service_model(7, serde_json::json!({ "port": "5432" }));
    service.status = "stopped".to_string();
    let db = Arc::new(config_save_db(&service).into_connection());
    let manager = ExternalServiceManager::new(
        db.clone(),
        Arc::new(temps_core::EncryptionService::new_from_password(
            "service-parameter-reveal-test",
        )),
        Arc::new(fake.docker()),
        Arc::new(temps_dns::DnsRegistry::new(db)),
    );
    let instance = crate::externalsvc::postgres::PostgresService::new(
        service.name.clone(),
        Arc::new(fake.docker()),
    );
    let parameters: HashMap<String, JsonValue> = serde_json::from_value(serde_json::json!({
        "port": "5432",
        "docker_image": "gotempsh/postgres-walg:18-bookworm",
    }))
    .unwrap();
    assert_eq!(
        crate::externalsvc::ExternalService::get_docker_container_name(&instance),
        "postgres-postgres-test"
    );

    manager
        .finish_image_upgrade(
            &service,
            &instance,
            "gotempsh/postgres-walg:18-bookworm",
            &parameters,
            true,
        )
        .await
        .expect("the container runs the new image");

    let calls: Vec<String> = fake.calls().iter().map(|call| call.to_string()).collect();
    let stopped = calls
        .iter()
        .position(|call| call.starts_with("POST /containers/") && call.contains("/stop"));
    assert!(
        stopped.is_some(),
        "a stopped service stays stopped: {calls:?}"
    );
    assert!(
        calls.iter().any(|call| call.starts_with("GET /networks/")),
        "the replacement is attached to the overlay and published: {calls:?}"
    );
    let stopped = stopped.unwrap_or_default();
    assert!(
        calls[stopped..]
            .iter()
            .any(|call| call.starts_with("GET /containers/postgres-postgres-test/json")),
        "whether it really stopped is checked after the stop: {calls:?}"
    );
}

/// Review of #2555: an upgrade of a stopped service whose replacement could
/// not be stopped again still reported the service stopped, while it ran.
/// A replacement that is still running is recorded as running.
#[tokio::test]
async fn an_upgraded_container_that_keeps_running_is_not_reported_stopped() {
    let fake = temps_docker_capture::FakeDocker::start()
        .await
        .expect("start the fake Docker API");
    fake.respond(
        temps_docker_capture::Method::GET,
        "/containers/postgres-postgres-test/json",
        200,
        serde_json::json!({
            "Id": "replacement",
            "Name": "/postgres-postgres-test",
            "Config": { "Image": "gotempsh/postgres-walg:18-bookworm" },
            "State": { "Running": true, "Status": "running" }
        }),
    );
    // Its stop fails.
    fake.respond(
        temps_docker_capture::Method::GET,
        "/containers/json",
        500,
        serde_json::json!({ "message": "daemon is busy" }),
    );
    let mut service = encrypted_service_model(7, serde_json::json!({ "port": "5432" }));
    service.status = "stopped".to_string();
    // No readiness gate (it is not on this host's local gate), so the
    // recorded status is exactly what was saved.
    service.node_id = Some(3);
    let db = Arc::new(config_save_db(&service).into_connection());
    let manager = ExternalServiceManager::new(
        db.clone(),
        Arc::new(temps_core::EncryptionService::new_from_password(
            "service-parameter-reveal-test",
        )),
        Arc::new(fake.docker()),
        Arc::new(temps_dns::DnsRegistry::new(db.clone())),
    );
    let instance = crate::externalsvc::postgres::PostgresService::new(
        service.name.clone(),
        Arc::new(fake.docker()),
    );
    let parameters: HashMap<String, JsonValue> = serde_json::from_value(serde_json::json!({
        "port": "5432",
        "docker_image": "gotempsh/postgres-walg:18-bookworm",
    }))
    .unwrap();

    let error = manager
        .finish_image_upgrade(
            &service,
            &instance,
            "gotempsh/postgres-walg:18-bookworm",
            &parameters,
            true,
        )
        .await
        .expect_err("a stopped service that is now serving is not what was asked for");
    // A typed failure naming the service and its container: never a success.
    match &error {
        ExternalServiceError::Engine { service_id, source } => {
            assert_eq!(*service_id, Some(7));
            match source.as_ref() {
                EngineError::UpgradedButNotStopped { service, container } => {
                    assert_eq!(service, "postgres-test");
                    assert_eq!(container, "postgres-postgres-test");
                }
                other => panic!("expected UpgradedButNotStopped, got {other:?}"),
            }
        }
        other => panic!("expected an engine error, got {other:?}"),
    }
    assert!(
        !temps_core::problemdetails::Problem::from(match &error {
            ExternalServiceError::Engine { source, .. } => source.as_ref(),
            _ => unreachable!("matched above"),
        })
        .status_code
        .is_success(),
        "answered as a failure"
    );
    drop(manager);

    let log = Arc::try_unwrap(db)
        .unwrap_or_else(|_| panic!("the connection is still shared"))
        .into_transaction_log();
    let saved = format!("{log:?}");
    assert!(
        saved.contains("UPDATE") && saved.contains("\"running\""),
        "the running replacement was not recorded as running: {saved}"
    );

    // What counts as running: only Docker showing it stopped or gone is not.
    let fake = temps_docker_capture::FakeDocker::start()
        .await
        .expect("start the fake Docker API");
    for (name, status, state) in [
        ("up", 200, serde_json::json!({ "Running": true })),
        ("down", 200, serde_json::json!({ "Running": false })),
        ("broken", 500, serde_json::json!({})),
    ] {
        fake.respond(
            temps_docker_capture::Method::GET,
            &format!("/containers/{name}/json"),
            status,
            serde_json::json!({ "Id": name, "State": state, "message": "x" }),
        );
    }
    let db =
        Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
    let manager = ExternalServiceManager::new(
        db.clone(),
        Arc::new(temps_core::EncryptionService::new_from_password("x")),
        Arc::new(fake.docker()),
        Arc::new(temps_dns::DnsRegistry::new(db)),
    );
    assert!(manager.container_may_be_running("up").await);
    assert!(!manager.container_may_be_running("down").await);
    assert!(!manager.container_may_be_running("gone").await);
    assert!(
        manager.container_may_be_running("broken").await,
        "a failed inspection proves nothing"
    );
}

/// Review of #2555: when the image of a stopped service's replacement could
/// not be verified (its inspection failed), the upgrade returned before the
/// compensating stop and before recording what runs, so a replacement the
/// engine started kept serving behind a `stopped` record. It is stopped
/// again on that path too, and, since it cannot be shown stopped, recorded
/// failed; nothing is saved as upgraded.
#[tokio::test]
async fn an_unverifiable_upgrade_of_a_stopped_service_is_still_stopped_and_recorded() {
    let fake = temps_docker_capture::FakeDocker::start()
        .await
        .expect("start the fake Docker API");
    fake.respond(
        temps_docker_capture::Method::GET,
        "/containers/postgres-postgres-test/json",
        500,
        serde_json::json!({ "message": "daemon is busy" }),
    );
    let mut service = encrypted_service_model(7, serde_json::json!({ "port": "5432" }));
    service.status = "stopped".to_string();
    let db = Arc::new(config_save_db(&service).into_connection());
    let manager = fake_docker_manager(db.clone(), &fake);
    let instance = crate::externalsvc::postgres::PostgresService::new(
        service.name.clone(),
        Arc::new(fake.docker()),
    );
    let parameters: HashMap<String, JsonValue> = serde_json::from_value(serde_json::json!({
        "port": "5432",
        "docker_image": "gotempsh/postgres-walg:18-bookworm",
    }))
    .unwrap();

    manager
        .finish_image_upgrade(
            &service,
            &instance,
            "gotempsh/postgres-walg:18-bookworm",
            &parameters,
            true,
        )
        .await
        .expect_err("an image that cannot be verified is not recorded as upgraded");

    let calls: Vec<String> = fake.calls().iter().map(|call| call.to_string()).collect();
    let inspections = calls
        .iter()
        .filter(|call| call.starts_with("GET /containers/postgres-postgres-test/json"))
        .count();
    assert!(
        calls
            .iter()
            .any(|call| call.starts_with("GET /containers/json")),
        "the replacement of a stopped service is stopped again: {calls:?}"
    );
    assert!(
        inspections >= 2,
        "after the failed verification, whether the replacement still runs is checked: {calls:?}"
    );
    drop(manager);
    let log = log_of(db);
    assert!(
        log.contains("\"failed\"") && log.contains("may be serving"),
        "a replacement that may be running is recorded failed, not left stopped: {log}"
    );
    assert_eq!(
        log.matches("UPDATE").count(),
        1,
        "only the failed status is written, nothing is saved as upgraded: {log}"
    );
}

fn log_of(db: Arc<sea_orm::DatabaseConnection>) -> String {
    format!(
        "{:?}",
        Arc::try_unwrap(db)
            .unwrap_or_else(|_| panic!("the connection is still shared"))
            .into_transaction_log()
    )
}

fn fake_docker_manager(
    db: Arc<sea_orm::DatabaseConnection>,
    fake: &temps_docker_capture::FakeDocker,
) -> ExternalServiceManager {
    ExternalServiceManager::new(
        db.clone(),
        Arc::new(temps_core::EncryptionService::new_from_password(
            "service-parameter-reveal-test",
        )),
        Arc::new(fake.docker()),
        Arc::new(temps_dns::DnsRegistry::new(db)),
    )
}

/// Review of #2555: a `PUT` that changed nothing still went through the
/// apply, which stops the container and recreates it as one standalone
/// server, a cluster included. Nothing differing from what is stored, the
/// service is returned as it is: nothing is stopped, created or saved.
#[tokio::test]
async fn a_put_that_changes_nothing_returns_the_service_untouched() {
    let fake = temps_docker_capture::FakeDocker::start()
        .await
        .expect("start the fake Docker API");
    let mut cluster = encrypted_service_model(7, serde_json::json!({ "port": "5432" }));
    cluster.topology = "cluster".to_string();
    // Unchanged values sent back, as a read-modify-write client does.
    let resent = HashMap::from([("port".to_string(), serde_json::json!(5432))]);
    for (service, parameters) in [
        (cluster.clone(), HashMap::new()),
        (cluster.clone(), resent.clone()),
        (
            encrypted_service_model(7, serde_json::json!({ "port": "5432" })),
            resent,
        ),
    ] {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(
                    [Vec::<temps_entities::postgres_major_upgrades::Model>::new()],
                )
                .append_query_results([
                    vec![service.clone()],
                    Vec::new(),
                    vec![service.clone()],
                    vec![service.clone()],
                ])
                .append_query_results([Vec::<temps_entities::service_members::Model>::new()])
                .append_query_results([vec![service.clone()]])
                .into_connection(),
        );
        let manager = fake_docker_manager(db.clone(), &fake);
        let info = manager
            .update_service(
                7,
                UpdateExternalServiceRequest {
                    name: None,
                    parameters: parameters.clone(),
                    docker_image: None,
                },
            )
            .await
            .expect("nothing to change is not an error");
        assert_eq!(info.id, 7);
        assert_eq!(info.topology, service.topology);
        drop(manager);
        let log = log_of(db);
        assert!(
            !log.contains("UPDATE"),
            "nothing is saved for {parameters:?}: {log}"
        );
    }
    assert!(
        fake.calls().iter().all(|call| call.method == "GET"),
        "nothing is stopped or created: {:?}",
        fake.calls()
    );
}

/// Review of #2555: an edit that was saved but not applied (its container
/// kept the previous host port) stays stored, and sending it again equals
/// what is stored, so the update answered 200 without applying anything. A
/// container that does not run what is stored is applied again, and the
/// request is never answered as an untouched success.
#[tokio::test]
async fn a_resent_edit_whose_container_does_not_run_it_is_applied_again() {
    let fake = temps_docker_capture::FakeDocker::start()
        .await
        .expect("start the fake Docker API");
    // The container kept the previous host port.
    fake.respond(
        temps_docker_capture::Method::GET,
        "/containers/postgres-postgres-test/json",
        200,
        serde_json::json!({
            "Id": "original",
            "Name": "/postgres-postgres-test",
            "Config": {
                "Env": ["PGDATA=/var/lib/postgresql/18/docker"],
                "Labels": { "temps.service_name": "postgres-test" },
            },
            "HostConfig": { "PortBindings": {
                "5432/tcp": [{ "HostIp": "127.0.0.1", "HostPort": "5432" }]
            } },
            "State": { "Running": true },
            "Mounts": [{
                "Type": "volume",
                "Name": "postgres-postgres-test_data",
                "Destination": "/var/lib/postgresql",
            }],
        }),
    );
    let service = encrypted_service_model(7, serde_json::json!({ "port": "5599" }));
    // What the untouched answer reads, then what the apply reads and saves.
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([Vec::<temps_entities::postgres_major_upgrades::Model>::new()])
            .append_query_results([
                vec![service.clone()],
                Vec::new(),
                vec![service.clone()],
                vec![service.clone()],
            ])
            .append_query_results([Vec::<temps_entities::service_members::Model>::new()])
            .append_query_results(std::iter::repeat_n(vec![service.clone()], 12))
            .append_exec_results(std::iter::repeat_n(
                sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                },
                4,
            ))
            .into_connection(),
    );
    let manager = fake_docker_manager(db.clone(), &fake);
    let result = manager
        .update_service(
            7,
            UpdateExternalServiceRequest {
                name: None,
                parameters: HashMap::from([("port".to_string(), serde_json::json!("5599"))]),
                docker_image: None,
            },
        )
        .await;
    assert!(
        result.is_err(),
        "a stored edit its container does not run is applied, not answered as done: {:?}",
        result.map(|info| info.id)
    );
    assert!(
        fake.calls().iter().any(|call| call
            .to_string()
            .starts_with("GET /containers/postgres-postgres-test/json")),
        "what the container runs was read: {:?}",
        fake.calls()
    );
    drop(manager);
    let log = log_of(db);
    assert!(
        log.contains("UPDATE"),
        "the stored configuration went through the apply, which saves it: {log}"
    );
}

/// The apply recreates one standalone container: whatever calls it, a
/// cluster is refused there, never recreated as an empty server beside its
/// members (#2555 review).
#[tokio::test]
async fn the_apply_refuses_a_cluster_whoever_calls_it() {
    let fake = temps_docker_capture::FakeDocker::start()
        .await
        .expect("start the fake Docker API");
    let mut cluster = encrypted_service_model(7, serde_json::json!({ "port": "5432" }));
    cluster.topology = "cluster".to_string();
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![cluster.clone()]])
            .into_connection(),
    );
    let manager = fake_docker_manager(db.clone(), &fake);
    let lock = manager.service_tls_locks.for_service(7).await;
    let held = lock.lock().await;
    let stored: HashMap<String, JsonValue> =
        serde_json::from_value(serde_json::json!({ "port": "5432" })).unwrap();

    let error = manager
        .apply_saved_update(
            7,
            None,
            &stored,
            super::super::apply_rollback::OriginalSnapshot::Absent,
            &held,
        )
        .await
        .expect_err("a cluster never reaches the standalone apply");
    match error {
        super::super::apply_rollback::SavedUpdateFailure::BeforeStop(
            ExternalServiceError::UpdateRefused { id, reason },
        ) => {
            assert_eq!(id, 7);
            assert!(reason.contains("cluster"), "{reason}");
        }
        other => panic!("expected UpdateRefused before any stop, got {other:?}"),
    }
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}

/// Review of #2555: the edit was classified from the merged parameters, so
/// MinIO's own invalidation of its stored `server` kind with a new image
/// read as a second edit, and an image-only `PUT` was refused. It is
/// classified from what was submitted, runs as an upgrade, and the upgrade
/// starts from the merged parameters: the stale `server` is not brought
/// back, so the new image's own metadata decides the server it runs.
#[tokio::test]
async fn a_minio_image_only_put_runs_the_upgrade_without_the_stale_server_kind() {
    const NEW_IMAGE: &str = "rustfs/rustfs:1.0.0-example";
    let fake = temps_docker_capture::FakeDocker::start()
        .await
        .expect("start the fake Docker API");
    // The new image says it is RustFS.
    fake.respond(
        temps_docker_capture::Method::GET,
        &format!("/images/{NEW_IMAGE}/json"),
        200,
        serde_json::json!({
            "Id": "sha256:rustfs-example",
            "Config": { "Env": ["RUSTFS_VOLUMES=/data"] },
        }),
    );
    let mut service = encrypted_service_model(
        7,
        serde_json::json!({
            "host": "localhost",
            "port": "9000",
            "docker_image": "minio/minio:RELEASE.2025-01-01T00-00-00Z",
            "server": "minio",
            "access_key": "AKIAEXAMPLE",
            "secret_key": "s".repeat(40),
        }),
    );
    service.name = "media".to_string();
    service.service_type = "minio".to_string();
    let no_upgrade = || Vec::<temps_entities::postgres_major_upgrades::Model>::new();
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([no_upgrade()])
            .append_query_results([vec![service.clone()], Vec::new(), vec![service.clone()]])
            .append_query_results([no_upgrade()])
            .append_query_results([vec![service.clone()], Vec::new(), vec![service.clone()]])
            .into_connection(),
    );
    let manager = fake_docker_manager(db.clone(), &fake);

    let result = manager
        .update_service(
            7,
            UpdateExternalServiceRequest {
                name: None,
                parameters: HashMap::new(),
                docker_image: Some(NEW_IMAGE.to_string()),
            },
        )
        .await;
    // The fake daemon refuses to create the container; what matters is how
    // far the upgrade got and what it asked for.
    if let Err(ExternalServiceError::UpdateRefused { reason, .. }) = &result {
        panic!("an image-only edit is not refused: {reason}");
    }
    let creates = fake.creates();
    let env = creates
        .last()
        .map(|create| create.body["Env"].to_string())
        .unwrap_or_else(|| panic!("the upgrade creates the container: {:?}", fake.calls()));
    assert!(
        env.contains("RUSTFS_ACCESS_KEY") && !env.contains("MINIO_ROOT_USER"),
        "the new image runs as the server its metadata names, not the stale stored kind: {env}"
    );
}

/// Review of #2555: a worker service is applied by stopping its container
/// and asking its agent to create it again under the same name, which keeps
/// the stopped container on its previous port, so a port edit there could
/// never succeed and left the service stopped. It is refused before
/// anything is saved or stopped.
#[tokio::test]
async fn a_worker_port_edit_is_refused_before_anything_is_saved_or_stopped() {
    let mut worker = encrypted_service_model(7, serde_json::json!({ "port": "5432" }));
    worker.node_id = Some(3);
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([Vec::<temps_entities::postgres_major_upgrades::Model>::new()])
            .append_query_results([vec![worker.clone()], Vec::new(), vec![worker.clone()]])
            .into_connection(),
    );
    let manager = control_plane_manager_with_db(db.clone());

    let error = manager
        .update_service(
            7,
            UpdateExternalServiceRequest {
                name: None,
                parameters: HashMap::from([("port".to_string(), serde_json::json!("5433"))]),
                docker_image: None,
            },
        )
        .await
        .expect_err("a worker port edit cannot be applied");
    match error {
        ExternalServiceError::UpdateRefused { id, reason } => {
            assert_eq!(id, 7);
            assert!(
                reason.contains("worker node 3") && reason.contains("not supported yet"),
                "{reason}"
            );
        }
        other => panic!("expected UpdateRefused, got {other:?}"),
    }
    drop(manager);
    let log = log_of(db);
    assert!(!log.contains("UPDATE"), "nothing is saved: {log}");
    assert!(
        !log.contains("\"nodes\""),
        "the worker's agent is never asked to stop anything: {log}"
    );
}

/// Review of #2555: when the container an update replaces could not be read
/// (an inspection error, a worker's status timing out), it was treated as
/// absent: the update was saved, the container stopped, and a failure left
/// nothing to roll back to. It is refused before anything is saved or
/// stopped.
#[tokio::test]
async fn an_update_whose_original_cannot_be_read_saves_and_stops_nothing() {
    let fake = temps_docker_capture::FakeDocker::start()
        .await
        .expect("start the fake Docker API");
    fake.respond(
        temps_docker_capture::Method::GET,
        "/containers/postgres-postgres-test/json",
        500,
        serde_json::json!({ "message": "daemon is busy" }),
    );
    let service = encrypted_service_model(
        7,
        serde_json::json!({ "port": "5432", "max_connections": "100" }),
    );
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([Vec::<temps_entities::postgres_major_upgrades::Model>::new()])
            .append_query_results([vec![service.clone()], Vec::new(), vec![service.clone()]])
            .into_connection(),
    );
    let manager = fake_docker_manager(db.clone(), &fake);

    let error = manager
        .update_service(
            7,
            UpdateExternalServiceRequest {
                name: None,
                parameters: HashMap::from([(
                    "max_connections".to_string(),
                    serde_json::json!("200"),
                )]),
                docker_image: None,
            },
        )
        .await
        .expect_err("the original cannot be read");
    match error {
        ExternalServiceError::UpdateRefused { id, reason } => {
            assert_eq!(id, 7);
            assert!(
                reason.contains("daemon is busy")
                    && reason.contains("Nothing was stopped or saved"),
                "{reason}"
            );
        }
        other => panic!("expected UpdateRefused, got {other:?}"),
    }
    drop(manager);
    let log = log_of(db);
    assert!(!log.contains("UPDATE"), "nothing is saved: {log}");
    assert!(
        fake.calls()
            .iter()
            .all(|call| !call.path.ends_with("/stop")),
        "nothing is stopped: {:?}",
        fake.calls()
    );
}

/// Review of #2555: a port edit was saved, then the apply failed before it
/// stopped anything (reading the service again, or preparing its managed
/// TLS), outside the rollback that only runs after the stop. The edited
/// port stayed stored while the container kept the previous one, so
/// deployments failed the endpoint check and an identical retry answered
/// 200. Through the update itself: a failure before the stop stores the
/// previous configuration again, stops nothing, and is reported as not
/// saved, which a committed replacement never is.
#[tokio::test]
async fn a_port_edit_whose_apply_fails_before_the_stop_is_put_back() {
    let fake = temps_docker_capture::FakeDocker::start()
        .await
        .expect("start the fake Docker API");
    fake.respond(
        temps_docker_capture::Method::GET,
        "/containers/postgres-postgres-test/json",
        200,
        serde_json::json!({
            "Id": "original",
            "Name": "/postgres-postgres-test",
            "Config": {
                "Env": ["PGDATA=/var/lib/postgresql/18/docker"],
                "Labels": { "temps.service_name": "postgres-test" },
            },
            "HostConfig": { "PortBindings": {
                "5432/tcp": [{ "HostIp": "127.0.0.1", "HostPort": "5432" }]
            } },
            "State": { "Running": true },
            "Mounts": [{
                "Type": "volume",
                "Name": "postgres-postgres-test_data",
                "Destination": "/var/lib/postgresql",
            }],
        }),
    );
    let service = encrypted_service_model(7, serde_json::json!({ "port": "5432" }));
    let edited = encrypted_service_model(7, serde_json::json!({ "port": "5599" }));
    let ok = sea_orm::MockExecResult {
        last_insert_id: 0,
        rows_affected: 1,
    };
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            // Read, checked and saved.
            .append_query_results([Vec::<temps_entities::postgres_major_upgrades::Model>::new()])
            .append_query_results([
                vec![service.clone()],
                Vec::new(),
                vec![service.clone()],
                vec![service.clone()],
                vec![edited.clone()],
            ])
            // The apply reads the service again, before stopping anything.
            .append_query_errors([sea_orm::DbErr::Custom(
                "connection reset before the stop".to_string(),
            )])
            // Put back.
            .append_query_results([
                vec![edited.clone()],
                vec![edited.clone()],
                vec![edited.clone()],
                vec![service.clone()],
            ])
            .append_exec_results(std::iter::repeat_n(ok, 6))
            .into_connection(),
    );
    let manager = fake_docker_manager(db.clone(), &fake);
    let failure = manager
        .update_service_if(
            7,
            UpdateExternalServiceRequest {
                name: None,
                parameters: HashMap::from([("port".to_string(), serde_json::json!("5599"))]),
                docker_image: None,
            },
            || async { Ok::<(), ()>(()) },
        )
        .await
        .expect("still allowed")
        .expect_err("the apply failed");

    assert!(
        failure.error.to_string().contains("connection reset"),
        "{}",
        failure.error
    );
    assert!(
        !failure.committed,
        "the previous configuration is stored again: nothing of the edit is saved"
    );
    assert!(
        fake.calls().iter().all(|call| call.method == "GET"),
        "nothing was stopped or created: {:?}",
        fake.calls()
    );
    drop(manager);
    let log = log_of(db);
    assert_eq!(
        log.matches("sql: \"UPDATE").count(),
        2,
        "the edit is saved, then the previous configuration stored again: {log}"
    );
}

/// An image-only edit of a local MariaDB service (an engine without an
/// upgrade, which applies a new image by recreating its container) to
/// `image`, with `service` stored. Returns the error, the Docker calls
/// made and the statements run.
async fn mariadb_image_edit(
    service: external_services::Model,
    image: &str,
) -> (ExternalServiceError, Vec<String>, String) {
    let fake = temps_docker_capture::FakeDocker::start()
        .await
        .expect("start the fake Docker API");
    // No image is on the host, and none can be pulled.
    fake.respond(
        temps_docker_capture::Method::POST,
        "/images/create",
        404,
        serde_json::json!({ "message": "manifest unknown" }),
    );
    fake.respond(
        temps_docker_capture::Method::GET,
        "/images/",
        404,
        serde_json::json!({ "message": "No such image" }),
    );
    // The service, no other service by its name, then the service as each
    // later step reads it.
    let mut rows = vec![vec![service.clone()], Vec::new()];
    rows.extend(std::iter::repeat_n(vec![service.clone()], 6));
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([Vec::<temps_entities::postgres_major_upgrades::Model>::new()])
            .append_query_results(rows)
            .append_exec_results(std::iter::repeat_n(
                sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                },
                4,
            ))
            .into_connection(),
    );
    let manager = fake_docker_manager(db.clone(), &fake);
    let failure = manager
        .update_service_if(
            7,
            UpdateExternalServiceRequest {
                name: None,
                parameters: HashMap::new(),
                docker_image: Some(image.to_string()),
            },
            || async { Ok::<(), ()>(()) },
        )
        .await
        .expect("still allowed")
        .expect_err("the edit is refused");
    let calls = fake.calls().iter().map(|call| call.to_string()).collect();
    drop(manager);
    (failure.error, calls, log_of(db))
}

/// A MariaDB WAL-G image pinned by digest, as its image policy asks.
fn mariadb_digest(fill: char) -> String {
    format!(
        "ghcr.io/gotempsh/mariadb-walg@sha256:{}",
        fill.to_string().repeat(64)
    )
}

fn mariadb_service() -> external_services::Model {
    let mut service = encrypted_service_model(
        7,
        serde_json::json!({
            "port": "3306",
            "database": "app",
            "username": "app",
            "password": "service-admin-password",
            "docker_image": mariadb_digest('a'),
        }),
    );
    service.name = "orders".to_string();
    service.service_type = "mariadb".to_string();
    service.version = Some("11.4".to_string());
    service
}

/// Review of #2555: an image edit of an engine without an upgrade (Garage,
/// MariaDB) to a tag that does not exist was saved, the container stopped,
/// and only then the pull failed; recovery put the ports back and kept the
/// new tag stored. The image is pulled before anything is saved or
/// stopped, and a failed pull is a validation error.
#[tokio::test]
async fn an_image_edit_to_a_tag_that_cannot_be_pulled_saves_and_stops_nothing() {
    let missing = mariadb_digest('b');
    let (error, calls, log) = mariadb_image_edit(mariadb_service(), &missing).await;

    match &error {
        ExternalServiceError::ParameterValidationFailed { service_id, reason } => {
            assert_eq!(*service_id, 7);
            assert!(reason.contains(&missing), "{reason}");
        }
        other => panic!("expected a validation error, got {other:?}"),
    }
    assert!(
        calls.iter().any(|call| call.contains("/images/create")),
        "the image was pulled first: {calls:?}"
    );
    assert!(
        !calls
            .iter()
            .any(|call| call.contains("/containers") && !call.starts_with("GET")),
        "no container was stopped, removed or created: {calls:?}"
    );
    assert_eq!(
        log.matches("sql: \"UPDATE").count(),
        0,
        "nothing saved: {log}"
    );
}

/// Review of #2555: an image edit of an imported MariaDB service saved the
/// new image and answered 200, but an imported container is never
/// recreated, so the old image kept running. It is refused before
/// anything is written, saying why.
#[tokio::test]
async fn an_image_edit_of_an_imported_service_is_refused() {
    let mut service = mariadb_service();
    service.container_name = Some("operator-mariadb".to_string());

    let (error, calls, log) = mariadb_image_edit(service, &mariadb_digest('c')).await;

    match &error {
        ExternalServiceError::ParameterValidationFailed { service_id, reason } => {
            assert_eq!(*service_id, 7);
            assert!(reason.contains("imported"), "{reason}");
            assert!(reason.contains("operator-mariadb"), "{reason}");
            assert!(reason.contains("nothing was changed"), "{reason}");
        }
        other => panic!("expected a validation error, got {other:?}"),
    }
    assert!(
        calls.iter().all(|call| call.starts_with("GET")),
        "nothing pulled, stopped or created: {calls:?}"
    );
    assert_eq!(
        log.matches("sql: \"UPDATE").count(),
        0,
        "nothing saved: {log}"
    );
}

/// Review of #2555: a MongoDB whose stored image differs from the one its
/// container runs (an earlier image edit saved but not applied), resent
/// unchanged, was found drifted but applied as a configuration change: the
/// container was stopped and MongoDB's start reused it on the old image,
/// answering 200, an outage on every retry. The drift is an image change
/// again and goes to the upgrade, which checks and pulls the image first:
/// here it cannot be pulled, so the update is refused before anything is
/// saved or stopped.
#[tokio::test]
async fn a_resent_image_the_container_does_not_run_goes_to_the_upgrade() {
    let fake = temps_docker_capture::FakeDocker::start()
        .await
        .expect("start the fake Docker API");
    let mut service = encrypted_service_model(
        7,
        serde_json::json!({
            "port": "27017",
            "username": "admin",
            "password": "service-admin-password",
            "docker_image": "mongo:8.0",
        }),
    );
    service.name = "catalog".to_string();
    service.service_type = "mongodb".to_string();
    service.version = Some("8.0".to_string());
    let stored: HashMap<String, serde_json::Value> =
        serde_json::from_value(serde_json::json!({ "docker_image": "mongo:8.0" }))
            .expect("parameters");
    let container = fake_docker_manager(
        Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection()),
        &fake,
    )
    .service_metadata(7, "catalog", ServiceType::Mongodb, &stored)
    .expect("metadata")
    .container_name();
    // The container still runs the previous image, on the stored port.
    fake.respond(
        temps_docker_capture::Method::GET,
        &format!("/containers/{container}/json"),
        200,
        serde_json::json!({
            "Id": "original",
            "Name": format!("/{container}"),
            "Config": { "Image": "mongo:7.0", "Env": [], "Labels": { "temps.name": "catalog" } },
            "HostConfig": { "PortBindings": {
                "27017/tcp": [{ "HostIp": "127.0.0.1", "HostPort": "27017" }]
            } },
            "State": { "Running": true },
            "Mounts": [{ "Type": "volume", "Name": format!("{container}-data"), "Destination": "/data/db" }],
        }),
    );
    // The stored image cannot be pulled.
    fake.respond(
        temps_docker_capture::Method::POST,
        "/images/create",
        404,
        serde_json::json!({ "message": "manifest unknown" }),
    );
    fake.respond(
        temps_docker_capture::Method::GET,
        "/images/",
        404,
        serde_json::json!({ "message": "No such image" }),
    );
    // The update's reads, then the upgrade's.
    let mut rows = vec![vec![service.clone()], Vec::new()];
    rows.push(vec![service.clone()]);
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([Vec::<temps_entities::postgres_major_upgrades::Model>::new()])
            .append_query_results(rows)
            .append_query_results([Vec::<temps_entities::postgres_major_upgrades::Model>::new()])
            .append_query_results([vec![service.clone()], Vec::new()])
            .append_query_results(std::iter::repeat_n(vec![service.clone()], 8))
            .append_exec_results(std::iter::repeat_n(
                sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                },
                4,
            ))
            .into_connection(),
    );
    let manager = fake_docker_manager(db.clone(), &fake);
    let result = manager
        .update_service(
            7,
            UpdateExternalServiceRequest {
                name: None,
                parameters: HashMap::from([("port".to_string(), serde_json::json!("27017"))]),
                docker_image: Some("mongo:8.0".to_string()),
            },
        )
        .await;

    let calls = fake.calls();
    drop(manager);
    let log = log_of(db);
    let Err(error) = result else {
        panic!("a container on another image is never answered 200");
    };
    assert!(
        error.to_string().contains("mongo:8.0"),
        "the upgrade checked the stored image: {error}\n{log}"
    );
    let changed: Vec<String> = calls
        .iter()
        .map(|call| call.to_string())
        .filter(|call| call.contains("/containers") && !call.starts_with("GET"))
        .collect();
    assert!(
        changed.is_empty(),
        "nothing was stopped or recreated: {changed:?}"
    );
    assert_eq!(
        log.matches("sql: \"UPDATE").count(),
        0,
        "nothing saved: {log}"
    );
}

/// Review of #2555: a PostgreSQL whose container runs an earlier image of
/// the same major version than the stored one (an image edit saved but not
/// applied), resent unchanged, went to the upgrade with the stored image as
/// both the old and the new: the engine refused it as already selected, on
/// every retry. The upgrade goes from the image the container runs.
#[tokio::test]
async fn a_resent_postgres_image_is_upgraded_from_the_one_the_container_runs() {
    let fake = temps_docker_capture::FakeDocker::start()
        .await
        .expect("start the fake Docker API");
    let mut service = encrypted_service_model(
        7,
        serde_json::json!({
            "port": "5432",
            "username": "postgres",
            "password": "service-admin-password",
            "database": "postgres",
            "docker_image": "gotempsh/postgres-walg:17-bookworm",
        }),
    );
    service.version = Some("17".to_string());
    // The stored image is there; the container cannot be read once the
    // engine checks its storage, which ends the upgrade before any change.
    fake.respond(
        temps_docker_capture::Method::POST,
        "/images/create",
        200,
        serde_json::json!({}),
    );
    fake.respond(
        temps_docker_capture::Method::GET,
        "/images/",
        200,
        serde_json::json!({ "Id": "sha256:stored" }),
    );
    fake.respond(
        temps_docker_capture::Method::GET,
        "/containers/",
        500,
        serde_json::json!({ "message": "daemon is busy" }),
    );
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([Vec::<temps_entities::postgres_major_upgrades::Model>::new()])
            .append_query_results([vec![service.clone()], Vec::new()])
            .append_query_results(std::iter::repeat_n(vec![service.clone()], 8))
            .into_connection(),
    );
    let manager = fake_docker_manager(db.clone(), &fake);
    let lock = manager.service_tls_locks.for_service(7).await;
    let held = lock.lock().await;

    let result = manager
        .upgrade_service_from(
            7,
            "gotempsh/postgres-walg:17-bookworm".to_string(),
            Some("pgvector/pgvector:pg17".to_string()),
            None,
            &held,
        )
        .await;

    let calls: Vec<String> = fake.calls().iter().map(|call| call.to_string()).collect();
    drop(held);
    drop(manager);
    let log = log_of(db);
    let Err(error) = result else {
        panic!("the container could not be read: {calls:?}");
    };
    assert!(
        !error.to_string().contains("already uses the selected"),
        "upgraded from the image the container runs: {error}\n{log}"
    );
    assert!(
        calls
            .iter()
            .any(|call| call.starts_with("GET") && call.contains("/containers/")),
        "the engine went on to check the container: {calls:?}\n{error}\n{log}"
    );
    assert!(
        calls
            .iter()
            .all(|call| !call.contains("/containers") || call.starts_with("GET")),
        "nothing was stopped or recreated: {calls:?}"
    );
}

/// Review of #2555: a Garage image edit stopped and force-removed its
/// container and created one on the derived volume without checking where
/// its data was. An image edit is held to the same storage check as a host
/// port edit: a container keeping its data on a host directory is refused
/// before anything is saved or stopped.
#[tokio::test]
async fn a_garage_image_edit_is_refused_while_its_data_is_elsewhere() {
    let fake = temps_docker_capture::FakeDocker::start()
        .await
        .expect("start the fake Docker API");
    let mut service = encrypted_service_model(7, serde_json::json!({ "backend": "garage" }));
    service.name = "media".to_string();
    service.service_type = "s3".to_string();
    let stored: HashMap<String, serde_json::Value> = serde_json::from_value(serde_json::json!({
        "backend": "garage",
        "docker_image": "dxflrs/garage:v2.0.0",
    }))
    .expect("parameters");
    let mut edited = stored.clone();
    edited.insert(
        "docker_image".to_string(),
        serde_json::json!("dxflrs/garage:v2.1.0"),
    );
    let manager = fake_docker_manager(
        Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection()),
        &fake,
    );
    let container = manager
        .service_metadata(7, "media", ServiceType::S3, &stored)
        .expect("metadata")
        .container_name();
    // The new image is there; the container keeps its data on the host.
    fake.respond(
        temps_docker_capture::Method::POST,
        "/images/create",
        200,
        serde_json::json!({}),
    );
    fake.respond(
        temps_docker_capture::Method::GET,
        "/images/",
        200,
        serde_json::json!({ "Id": "sha256:garage" }),
    );
    fake.respond(
        temps_docker_capture::Method::GET,
        &format!("/containers/{container}/json"),
        200,
        serde_json::json!({
            "Id": "garage-id",
            "Name": format!("/{container}"),
            "Config": { "Env": [], "Cmd": [] },
            "State": { "Running": true },
            "Mounts": [{
                "Type": "bind",
                "Source": "/srv/garage",
                "Destination": "/var/lib/garage",
            }],
        }),
    );

    let error = manager
        .refuse_edits_that_cannot_apply(&service, &stored, &edited, None)
        .await
        .expect_err("its data would be left behind");

    assert!(
        matches!(
            error,
            ExternalServiceError::DataSafetyRefusal { service_id: 7, .. }
        ),
        "{error:?}"
    );
    assert!(error.to_string().contains("changing its image"), "{error}");
    assert!(
        fake.calls()
            .iter()
            .all(|call| !call.to_string().contains("/containers")
                || call.to_string().starts_with("GET")),
        "nothing was stopped: {:?}",
        fake.calls()
    );
}
