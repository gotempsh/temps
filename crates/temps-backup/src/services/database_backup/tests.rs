// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use chrono::TimeZone;
use sea_orm::{DatabaseBackend, IntoActiveModel, MockDatabase};
use temps_providers::services::{DatabaseProvisioningMode, LinkedDatabase, LinkedEnvironment};

fn service(id: i32, name: &str, service_type: &str) -> external_services::Model {
    let now = Utc::now();
    external_services::Model {
        id,
        name: name.to_string(),
        service_type: service_type.to_string(),
        version: None,
        status: "running".to_string(),
        created_at: now,
        updated_at: now,
        slug: None,
        config: None,
        node_id: None,
        topology: "standalone".to_string(),
        error_message: None,
        health_status: None,
        last_health_check_at: None,
        last_health_error: None,
        consecutive_health_failures: 0,
        health_metadata: None,
        metrics_enabled: false,
        default_backup_provisioned: false,
        container_name: None,
        created_by_user_id: None,
        continuous_archive_s3_source_id: None,
        continuous_archive_pinned_at: None,
        workload_mode: Default::default(),
        log_ingest_lines_per_sec: None,
        log_ingest_kib_per_sec: None,
        healthcheck_interval_secs: None,
        healthcheck_start_interval_secs: None,
        healthcheck_start_period_secs: None,
        healthcheck_timeout_secs: None,
        healthcheck_retries: None,
        claim_token: None,
        claim_heartbeat_at: None,
        requested_members: None,
    }
}

fn linked(project_id: i32, database: &str) -> LinkedDatabase {
    LinkedDatabase {
        project_id,
        project_name: format!("Project {project_id}"),
        project_slug: format!("project-{project_id}"),
        environment: None,
        mode: DatabaseProvisioningMode::Project,
        database: database.to_string(),
        scope: database.to_string(),
    }
}

fn backup_row(status: &str) -> database_backups::Model {
    database_backups::Model {
        id: 5,
        project_id: 1,
        service_id: 10,
        database_name: "shop".to_string(),
        engine: "postgres".to_string(),
        format: "pg_custom".to_string(),
        status: status.to_string(),
        trigger: TRIGGER_MANUAL.to_string(),
        schedule_id: None,
        s3_source_id: Some(3),
        s3_key: (status == STATUS_COMPLETED).then(|| {
            "database_backups/postgres/shared-pg/shop/20261207T030000Z-5.dump".to_string()
        }),
        size_bytes: None,
        error_message: None,
        expires_at: None,
        created_by: Some(1),
        created_at: Utc
            .with_ymd_and_hms(2026, 12, 7, 3, 0, 0)
            .single()
            .expect("time"),
        started_at: None,
        finished_at: None,
        deletion_claimed_at: None,
    }
}

// ── Which databases a project has ─────────────────────────────────────────

#[test]
fn a_project_sees_only_its_own_database_on_a_shared_server() {
    let services = vec![(
        service(10, "shared-pg", "postgres"),
        DatabaseEngine::Postgres,
    )];
    let linked = vec![
        (10, linked(1, "shop")),
        (10, linked(2, "blog")),
        (10, linked(3, "forum")),
    ];
    let databases = databases_of_project(1, &services, linked);
    assert_eq!(databases.len(), 1);
    let shop = &databases[0];
    assert_eq!(shop.database, "shop");
    assert_eq!(shop.service_id, 10);
    assert_eq!(shop.project_id, 1);
    assert!(shop.shared_with_project_ids.is_empty());
    assert!(shop.unsupported_reason.is_none());
}

#[test]
fn a_database_two_links_resolve_to_names_the_other_project() {
    let services = vec![(
        service(10, "shared-pg", "postgres"),
        DatabaseEngine::Postgres,
    )];
    // Project 2 pointed its link (custom mode) at project 1's database.
    let linked = vec![(10, linked(1, "shop")), (10, linked(2, "shop"))];
    let databases = databases_of_project(1, &services, linked.clone());
    assert_eq!(databases[0].shared_with_project_ids, vec![2]);
    let theirs = databases_of_project(2, &services, linked);
    assert_eq!(theirs[0].shared_with_project_ids, vec![1]);
}

#[test]
fn each_environment_database_is_listed_once() {
    let services = vec![(
        service(10, "shared-pg", "postgres"),
        DatabaseEngine::Postgres,
    )];
    let environment = |id: i32, name: &str, database: &str| LinkedDatabase {
        environment: Some(LinkedEnvironment {
            id,
            name: name.to_string(),
            slug: name.to_lowercase(),
        }),
        mode: DatabaseProvisioningMode::ProjectEnvironment,
        ..linked(1, database)
    };
    let databases = databases_of_project(
        1,
        &services,
        vec![
            (10, environment(4, "Production", "shop_production")),
            (10, environment(5, "Preview", "shop_preview")),
        ],
    );
    let names: Vec<_> = databases
        .iter()
        .map(|database| (database.database.as_str(), database.environment_id))
        .collect();
    assert_eq!(
        names,
        vec![("shop_production", Some(4)), ("shop_preview", Some(5))]
    );
}

#[test]
fn a_worker_or_cluster_server_is_listed_but_not_supported() {
    let mut on_worker = service(10, "remote-pg", "postgres");
    on_worker.node_id = Some(3);
    let mut cluster = service(11, "ha-pg", "postgres");
    cluster.topology = "cluster".to_string();
    let services = vec![
        (on_worker, DatabaseEngine::Postgres),
        (cluster, DatabaseEngine::Postgres),
    ];
    let databases = databases_of_project(
        1,
        &services,
        vec![(10, linked(1, "shop")), (11, linked(1, "shop"))],
    );
    assert_eq!(databases.len(), 2);
    assert!(databases[0]
        .unsupported_reason
        .as_deref()
        .is_some_and(|reason| reason.contains("worker node 3")));
    assert!(databases[1]
        .unsupported_reason
        .as_deref()
        .is_some_and(|reason| reason.contains("cluster")));
}

#[test]
fn a_long_non_ascii_mariadb_name_comes_from_the_scope_not_postgres_name() {
    // PostgreSQL keeps 'é' (two bytes) and cuts at 63 bytes; MariaDB makes it
    // '_' and keeps 63 characters. Re-normalizing PostgreSQL's name would
    // name a shorter database than the one MariaDB created.
    let scope = format!("café_{}", "x".repeat(70));
    let postgres_name =
        temps_providers::externalsvc::postgres::PostgresService::normalize_database_name(&scope);
    let mariadb_name =
        temps_providers::externalsvc::MariaDbService::normalize_database_name(&scope);
    assert_ne!(
        temps_providers::externalsvc::MariaDbService::normalize_database_name(&postgres_name),
        mariadb_name,
        "the two rules disagree for this name"
    );
    let services = vec![(
        service(12, "shared-maria", "mariadb"),
        DatabaseEngine::Mariadb,
    )];
    let link = LinkedDatabase {
        database: postgres_name,
        scope,
        ..linked(1, "unused")
    };
    let databases = databases_of_project(1, &services, vec![(12, link)]);
    assert_eq!(databases[0].database, mariadb_name);
}

#[test]
fn mariadb_names_follow_the_mariadb_provider() {
    let services = vec![(
        service(12, "shared-maria", "mariadb"),
        DatabaseEngine::Mariadb,
    )];
    let databases = databases_of_project(1, &services, vec![(12, linked(1, "shop_production"))]);
    assert_eq!(databases[0].database, "shop_production");
    assert_eq!(databases[0].engine, DatabaseEngine::Mariadb);
}

#[tokio::test]
async fn resolving_a_database_the_project_does_not_have_names_it() {
    // No links at all: the project has no databases.
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([Vec::<project_services::Model>::new()])
        .into_connection();
    let service = test_service(db);
    let error = service
        .resolve_target(1, 10, "blog")
        .await
        .expect_err("not the project's database");
    match error {
        DatabaseBackupError::DatabaseNotLinked {
            project_id,
            service_id,
            database,
        } => {
            assert_eq!((project_id, service_id, database.as_str()), (1, 10, "blog"));
        }
        other => panic!("unexpected error {other:?}"),
    }
}

// ── Backups and restores ──────────────────────────────────────────────────

fn test_service(db: sea_orm::DatabaseConnection) -> DatabaseBackupService {
    let db = Arc::new(db);
    let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
        "database-backup-tests",
    ));
    let docker = Arc::new(
        bollard::Docker::connect_with_local_defaults()
            .expect("Docker client configuration should be available"),
    );
    let manager = Arc::new(temps_providers::ExternalServiceManager::new(
        db.clone(),
        encryption.clone(),
        docker,
        Arc::new(temps_providers::DnsRegistry::new(db.clone())),
    ));
    DatabaseBackupService::new(
        db,
        manager,
        encryption,
        Arc::new(temps_core::DockerHandle::disabled(
            "test",
            "no Docker in unit tests",
        )),
    )
}

fn project_database() -> ProjectDatabase {
    ProjectDatabase {
        project_id: 1,
        service_id: 10,
        service_name: "shared-pg".to_string(),
        service_type: "postgres".to_string(),
        engine: DatabaseEngine::Postgres,
        database: "shop".to_string(),
        environment_id: None,
        environment_name: None,
        shared_with_project_ids: Vec::new(),
        unsupported_reason: None,
    }
}

#[tokio::test]
async fn a_backup_without_backup_storage_says_what_is_missing() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([Vec::<s3_sources::Model>::new()])
        .into_connection();
    let error = test_service(db)
        .start_backup(&project_database(), TRIGGER_MANUAL, None, Some(1))
        .await
        .expect_err("no storage");
    assert!(matches!(error, DatabaseBackupError::StorageNotConfigured));
    assert!(error.to_string().contains("S3 source"), "{error}");
}

#[tokio::test]
async fn the_storage_status_points_at_its_setup_when_missing() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([Vec::<s3_sources::Model>::new()])
        .into_connection();
    let status = test_service(db).storage_status().await.expect("status");
    assert!(!status.configured);
    assert_eq!(status.setup_path.as_deref(), Some(STORAGE_SETUP_PATH));
    assert!(status.reason.is_some());
}

#[tokio::test]
async fn another_projects_backup_is_not_found() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([Vec::<database_backups::Model>::new()])
        .into_connection();
    let error = test_service(db)
        .get_backup(2, 5)
        .await
        .expect_err("belongs to project 1");
    assert!(matches!(
        error,
        DatabaseBackupError::BackupNotFound {
            project_id: 2,
            backup_id: 5
        }
    ));
}

#[tokio::test]
async fn a_running_backup_cannot_be_downloaded_restored_or_deleted() {
    for status in [STATUS_PENDING, STATUS_RUNNING] {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![backup_row(status)]])
            .append_query_results([vec![backup_row(status)]])
            .append_query_results([vec![backup_row(status)]])
            .into_connection();
        let service = test_service(db);
        assert!(matches!(
            service.open_download(1, 5).await,
            Err(DatabaseBackupError::BackupNotCompleted { .. })
        ));
        assert!(matches!(
            service.start_restore(1, 5, None, false, Some(1)).await,
            Err(DatabaseBackupError::BackupNotCompleted { .. })
        ));
        assert!(matches!(
            service.delete_backup(1, 5).await,
            Err(DatabaseBackupError::BackupActive { .. })
        ));
    }
}

#[tokio::test]
async fn a_restore_needs_docker_on_this_server() {
    let mut postgres = service(10, "shared-pg", "postgres");
    postgres.config = None;
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![backup_row(STATUS_COMPLETED)]])
        .append_query_results([vec![postgres]])
        .into_connection();
    let error = test_service(db)
        .start_restore(1, 5, None, false, Some(1))
        .await
        .expect_err("no Docker");
    assert!(matches!(
        error,
        DatabaseBackupError::DockerUnavailable { .. }
    ));
}

#[tokio::test]
async fn a_restore_target_must_be_a_plain_name_and_not_the_servers_own() {
    for (target, expected) in [
        ("postgres", "server's own"),
        ("template1", "server's own"),
        ("shop; DROP DATABASE blog", "letters, digits"),
        ("host=elsewhere", "letters, digits"),
    ] {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![backup_row(STATUS_COMPLETED)]])
            .append_query_results([vec![service(10, "shared-pg", "postgres")]])
            .into_connection();
        let error = test_service(db)
            .start_restore(1, 5, Some(target.to_string()), false, Some(1))
            .await
            .expect_err("refused");
        match &error {
            DatabaseBackupError::Validation { field, message } => {
                assert_eq!(*field, "target_database");
                assert!(message.contains(expected), "{target}: {message}");
            }
            other => panic!("{target}: unexpected {other:?}"),
        }
    }
}

#[test]
fn the_default_restore_target_is_new_and_fits() {
    let at = Utc
        .with_ymd_and_hms(2026, 12, 7, 3, 4, 5)
        .single()
        .expect("time");
    assert_eq!(
        default_restore_name("shop", at),
        "shop_restored_20261207030405"
    );
    let long = "a".repeat(63);
    let name = default_restore_name(&long, at);
    assert_eq!(name.len(), 63);
    assert!(name.ends_with("_restored_20261207030405"));
    assert!(is_safe_database_name(&name));
}

#[test]
fn a_download_is_named_after_its_database_and_time() {
    assert_eq!(
        download_file_name(&backup_row(STATUS_COMPLETED), DatabaseEngine::Postgres),
        "shop-20261207T030000Z.dump"
    );
    assert_eq!(
        download_file_name(&backup_row(STATUS_COMPLETED), DatabaseEngine::Mariadb),
        "shop-20261207T030000Z.sql.gz"
    );
}

#[test]
fn credentials_come_from_the_service_configuration() {
    let postgres = service(10, "shared-pg", "postgres");
    let access = server_access_from_config(
        &postgres,
        DatabaseEngine::Postgres,
        r#"{"username":"admin","password":"pw"}"#,
    )
    .expect("access");
    assert_eq!(access.user, "admin");
    assert_eq!(access.password, "pw");
    assert_eq!(access.container, "postgres-shared-pg");

    let maria = service(12, "shared-maria", "mariadb");
    let access = server_access_from_config(
        &maria,
        DatabaseEngine::Mariadb,
        r#"{"root_password":"rootpw"}"#,
    )
    .expect("access");
    assert_eq!(
        (access.user.as_str(), access.password.as_str()),
        ("root", "rootpw")
    );
    assert_eq!(access.container, "mariadb-shared-maria");
    let missing = server_access_from_config(&maria, DatabaseEngine::Mariadb, "{}")
        .expect_err("no root password");
    assert!(matches!(
        missing,
        DatabaseBackupError::ServiceConfig { service_id: 12, .. }
    ));
}

/// A project's custom link may name the database the server was created
/// with; it is still the server's, so an overwrite restore refuses it.
#[test]
fn a_restore_never_replaces_the_servers_own_database() {
    let postgres = service(10, "shared-pg", "postgres");
    let access = server_access_from_config(
        &postgres,
        DatabaseEngine::Postgres,
        r#"{"username":"admin","password":"pw","database":"appdb"}"#,
    )
    .expect("access");
    assert_eq!(access.configured_database.as_deref(), Some("appdb"));
    for owned in ["appdb", "postgres", "template1"] {
        let refused = refuse_server_owned(&access, owned).expect_err(owned);
        assert!(matches!(
            refused,
            DatabaseBackupError::Validation {
                field: "target_database",
                ..
            }
        ));
    }
    refuse_server_owned(&access, "shop").expect("a project's own database");

    let legacy = server_access_from_config(
        &postgres,
        DatabaseEngine::Postgres,
        r#"{"username":"admin","password":"pw","db_name":"legacy_app"}"#,
    )
    .expect("access");
    assert!(legacy.is_server_owned("legacy_app"));
    let unnamed =
        server_access_from_config(&postgres, DatabaseEngine::Postgres, "{}").expect("access");
    assert!(!unnamed.is_server_owned("shop"));
}

// ── Schedules ─────────────────────────────────────────────────────────────

#[test]
fn a_schedule_runs_at_most_hourly() {
    let now = Utc
        .with_ymd_and_hms(2026, 12, 7, 2, 0, 0)
        .single()
        .expect("time");
    let next = next_run_after("0 0 3 * * *", now).expect("daily");
    assert_eq!(
        next,
        Some(
            Utc.with_ymd_and_hms(2026, 12, 7, 3, 0, 0)
                .single()
                .expect("time")
        )
    );
    assert!(
        next_run_after("0 0 * * * *", now).is_ok(),
        "hourly is allowed"
    );
    let too_often = next_run_after("0 */5 * * * *", now).expect_err("every five minutes");
    assert!(too_often.to_string().contains("more than once an hour"));
    let invalid = next_run_after("daily", now).expect_err("not cron");
    assert!(matches!(
        invalid,
        DatabaseBackupError::Validation {
            field: "cron_expression",
            ..
        }
    ));
}

#[test]
fn retention_is_bounded() {
    assert!(validate_retention(1).is_ok());
    assert!(validate_retention(MAX_RETENTION_DAYS).is_ok());
    assert!(validate_retention(0).is_err());
    assert!(validate_retention(MAX_RETENTION_DAYS + 1).is_err());
}

#[test]
fn a_schedule_firing_twice_an_hour_on_some_day_is_refused_whenever_it_is_saved() {
    // Twice within 03:00-03:30: refused at 03:10, when its next two runs
    // (03:30 today, 03:00 tomorrow) are far apart, as at any other time.
    for (hour, minute) in [(3, 10), (2, 0), (12, 0)] {
        let now = Utc
            .with_ymd_and_hms(2026, 12, 7, hour, minute, 0)
            .single()
            .expect("time");
        let refused = next_run_after("0 0,30 3 * * *", now).expect_err("twice an hour");
        assert!(
            refused.to_string().contains("more than once an hour"),
            "{refused}"
        );
    }
    // Twice an hour on the first of the month only.
    let now = Utc
        .with_ymd_and_hms(2026, 12, 7, 2, 0, 0)
        .single()
        .expect("time");
    assert!(next_run_after("0 0,10 4 1 * *", now).is_err());
}

#[test]
fn the_scheduler_never_disables_a_saved_schedule_for_its_frequency() {
    let now = Utc
        .with_ymd_and_hms(2026, 12, 7, 3, 30, 0)
        .single()
        .expect("time");
    // Even an expression saved before this check existed keeps running.
    assert_eq!(
        next_scheduled_run("0 0,30 3 * * *", now).expect("parses"),
        Some(
            Utc.with_ymd_and_hms(2026, 12, 8, 3, 0, 0)
                .single()
                .expect("time")
        )
    );
    assert!(next_scheduled_run("daily", now).is_err());
}

#[test]
fn the_projects_sharing_a_dump_are_the_other_links_to_its_database() {
    let linked = vec![
        (10, linked(1, "shop")),
        (10, linked(2, "shop")),
        (10, linked(3, "blog")),
        (11, linked(4, "shop")),
        (10, linked(2, "shop")),
    ];
    assert_eq!(
        projects_sharing(DatabaseEngine::Postgres, &linked, 10, "shop", 1),
        vec![2]
    );
    assert!(projects_sharing(DatabaseEngine::Postgres, &linked, 10, "blog", 3).is_empty());
}

#[test]
fn a_schedule_runs_only_while_every_sharer_was_authorized() {
    use super::scheduler::unauthorized_sharers;
    assert!(unauthorized_sharers(&[], &[]).is_empty());
    assert!(unauthorized_sharers(&[2], &[2, 3]).is_empty());
    assert_eq!(unauthorized_sharers(&[2, 4], &[2]), vec![4]);
}

#[tokio::test(start_paused = true)]
async fn a_finished_runs_outcome_is_written_even_after_a_failed_write() {
    let still_running = || {
        sea_orm::Condition::all()
            .add(database_backups::Column::Id.eq(5))
            .add(database_backups::Column::Status.eq(STATUS_RUNNING))
    };
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_exec_errors([sea_orm::DbErr::Custom("connection reset".to_string())])
        .append_exec_results([sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .into_connection();
    let mut finished = backup_row(STATUS_RUNNING).into_active_model();
    finished.status = Set(STATUS_COMPLETED.to_string());
    assert_eq!(
        persist_with_retry(&db, finished.clone(), still_running())
            .await
            .expect("the second attempt records it"),
        1
    );
    let written = db.into_transaction_log();
    assert!(
        written
            .iter()
            .flat_map(|transaction| transaction.statements())
            .all(|statement| statement.sql.contains(r#""status" = $"#)
                && statement.sql.starts_with("UPDATE")),
        "only a row still running is written: {written:?}"
    );

    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_exec_errors(
            (0..OUTCOME_WRITE_ATTEMPTS).map(|_| sea_orm::DbErr::Custom("down".to_string())),
        )
        .into_connection();
    assert!(
        persist_with_retry(&db, finished, still_running())
            .await
            .is_err(),
        "gives up after a bounded number of attempts"
    );
}

// ── Against real servers ──────────────────────────────────────────────────

mod real_servers {
    use super::*;
    use crate::test_rustfs::{
        rustfs_container_request, wait_for_rustfs_ready, RUSTFS_ACCESS_KEY, RUSTFS_S3_PORT,
        RUSTFS_SECRET_KEY,
    };
    use bollard::exec::{CreateExecOptions, StartExecResults};
    use futures::StreamExt;
    use std::io::Read;
    use testcontainers::runners::AsyncRunner;
    use testcontainers::{ContainerAsync, GenericImage, ImageExt};
    use tokio::io::AsyncWriteExt;

    const BUCKET: &str = "database-backups";
    const SHOP_MARKER: &str = "shop-order-7f3a";
    const BLOG_MARKER: &str = "blog-post-91c2";

    async fn docker() -> Option<bollard::Docker> {
        let docker = match bollard::Docker::connect_with_local_defaults() {
            Ok(docker) => docker,
            Err(error) => {
                println!("Docker not available, skipping: {error}");
                return None;
            }
        };
        if let Err(error) = docker.ping().await {
            println!("Docker daemon not reachable, skipping: {error}");
            return None;
        }
        Some(docker)
    }

    async fn storage() -> (ContainerAsync<GenericImage>, aws_sdk_s3::Client) {
        let container = rustfs_container_request()
            .start()
            .await
            .expect("start RustFS");
        let port = container
            .get_host_port_ipv4(RUSTFS_S3_PORT)
            .await
            .expect("RustFS port");
        wait_for_rustfs_ready(port).await.expect("RustFS ready");
        let credentials = aws_sdk_s3::config::Credentials::new(
            RUSTFS_ACCESS_KEY,
            RUSTFS_SECRET_KEY,
            None,
            None,
            "database-backup-test",
        );
        let client = aws_sdk_s3::Client::from_conf(
            crate::engines::v2_common::s3_config_builder(
                "us-east-1",
                true,
                credentials,
                Some(&format!("127.0.0.1:{port}")),
            )
            .build(),
        );
        client
            .create_bucket()
            .bucket(BUCKET)
            .send()
            .await
            .expect("create bucket");
        (container, client)
    }

    /// Run `command` in `container` with `stdin` as its input; return
    /// stdout, failing on a non-zero exit.
    async fn exec_with_input(
        docker: &bollard::Docker,
        container: &str,
        command: Vec<String>,
        env: Vec<String>,
        stdin: &[u8],
    ) -> Vec<u8> {
        let exec = docker
            .create_exec(
                container,
                CreateExecOptions {
                    cmd: Some(command.clone()),
                    env: Some(env),
                    attach_stdin: Some(true),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    ..Default::default()
                },
            )
            .await
            .expect("create exec");
        let StartExecResults::Attached {
            mut output,
            mut input,
        } = docker.start_exec(&exec.id, None).await.expect("start exec")
        else {
            panic!("exec started detached");
        };
        let bytes = stdin.to_vec();
        let writer = tokio::spawn(async move {
            input.write_all(&bytes).await.expect("write stdin");
            input.shutdown().await.expect("close stdin");
        });
        let mut stdout = Vec::new();
        let mut stderr = String::new();
        while let Some(chunk) = output.next().await {
            match chunk.expect("exec output") {
                bollard::container::LogOutput::StdOut { message } => {
                    stdout.extend_from_slice(&message)
                }
                bollard::container::LogOutput::StdErr { message } => {
                    stderr.push_str(&String::from_utf8_lossy(&message))
                }
                _ => {}
            }
        }
        writer.await.expect("stdin writer");
        let code = docker
            .inspect_exec(&exec.id)
            .await
            .expect("inspect exec")
            .exit_code;
        assert_eq!(code, Some(0), "{command:?} failed: {stderr}");
        stdout
    }

    /// Run `sql` in `database`; return what it printed.
    async fn query(
        docker: &bollard::Docker,
        access: &ServerAccess,
        database: &str,
        sql: &str,
    ) -> String {
        let command = match access.engine {
            DatabaseEngine::Postgres => vec![
                "psql".to_string(),
                "-X".to_string(),
                "-A".to_string(),
                "-t".to_string(),
                "-q".to_string(),
                "-v".to_string(),
                "ON_ERROR_STOP=1".to_string(),
                "-U".to_string(),
                access.user.clone(),
                "-d".to_string(),
                database.to_string(),
            ],
            DatabaseEngine::Mariadb => vec![
                "mariadb".to_string(),
                "-N".to_string(),
                "-B".to_string(),
                "-uroot".to_string(),
                database.to_string(),
            ],
        };
        let env = vec![
            format!("PGPASSWORD={}", access.password),
            format!("MYSQL_PWD={}", access.password),
        ];
        String::from_utf8(
            exec_with_input(docker, &access.container, command, env, sql.as_bytes()).await,
        )
        .expect("utf-8 output")
    }

    async fn wait_until_ready(docker: &bollard::Docker, access: &mut ServerAccess) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(90);
        loop {
            let ready = match access.probe(docker).await {
                Ok(()) => {
                    access
                        .database_exists(docker, "information_schema")
                        .await
                        .is_ok()
                        || access.engine == DatabaseEngine::Postgres
                }
                Err(_) => false,
            };
            if ready {
                // The images restart the server once after initialising it.
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                if access.probe(docker).await.is_ok()
                    && access.database_exists(docker, "shop").await.is_ok()
                {
                    return;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the database server did not become ready"
            );
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    }

    /// Start `sql` on `database` in a session of its own, in the
    /// background, and wait until the server shows that session.
    async fn hold(docker: &bollard::Docker, access: &ServerAccess, database: &str, sql: &str) {
        let command = match access.engine {
            DatabaseEngine::Postgres => vec![
                "psql".to_string(),
                "-X".to_string(),
                "-U".to_string(),
                access.user.clone(),
                "-d".to_string(),
                database.to_string(),
                "-c".to_string(),
                sql.to_string(),
            ],
            DatabaseEngine::Mariadb => vec![
                "mariadb".to_string(),
                "-uroot".to_string(),
                database.to_string(),
                "-e".to_string(),
                sql.to_string(),
            ],
        };
        let exec = docker
            .create_exec(
                &access.container,
                CreateExecOptions {
                    cmd: Some(command),
                    env: Some(vec![
                        format!("PGPASSWORD={}", access.password),
                        format!("MYSQL_PWD={}", access.password),
                    ]),
                    ..Default::default()
                },
            )
            .await
            .expect("create exec");
        docker
            .start_exec(
                &exec.id,
                Some(bollard::exec::StartExecOptions {
                    detach: true,
                    ..Default::default()
                }),
            )
            .await
            .expect("start the held session");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        while sessions_on(docker, access, database).await == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the held session never showed up"
            );
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }

    /// How many sessions are connected to `database`, other than the one asking.
    async fn sessions_on(docker: &bollard::Docker, access: &ServerAccess, database: &str) -> usize {
        let (from, sql) = match access.engine {
            DatabaseEngine::Postgres => (
                "postgres",
                format!(
                    "SELECT count(*) FROM pg_stat_activity WHERE datname = '{database}' \
                     AND pid <> pg_backend_pid();"
                ),
            ),
            DatabaseEngine::Mariadb => (
                "mysql",
                format!(
                    "SELECT COUNT(*) FROM information_schema.PROCESSLIST \
                     WHERE CAST(DB AS BINARY) = CAST('{database}' AS BINARY) \
                     AND ID <> CONNECTION_ID();"
                ),
            ),
        };
        query(docker, access, from, &sql)
            .await
            .trim()
            .parse()
            .expect("a count")
    }

    /// What the dump holds, as text.
    async fn dump_as_text(
        docker: &bollard::Docker,
        access: &ServerAccess,
        client: &aws_sdk_s3::Client,
        key: &str,
    ) -> String {
        let bytes = client
            .get_object()
            .bucket(BUCKET)
            .key(key)
            .send()
            .await
            .expect("get dump")
            .body
            .collect()
            .await
            .expect("read dump")
            .into_bytes();
        match access.engine {
            // A custom-format dump is compressed: let pg_restore print it.
            DatabaseEngine::Postgres => String::from_utf8(
                exec_with_input(
                    docker,
                    &access.container,
                    vec!["pg_restore".to_string(), "-f".to_string(), "-".to_string()],
                    Vec::new(),
                    &bytes,
                )
                .await,
            )
            .expect("utf-8 SQL"),
            DatabaseEngine::Mariadb => {
                let mut text = String::new();
                flate2::read::GzDecoder::new(bytes.as_ref())
                    .read_to_string(&mut text)
                    .expect("gzipped SQL");
                text
            }
        }
    }

    /// A server with two projects' databases: back up one, restore it into a
    /// new database, and the other project's data is in neither the dump nor
    /// the restored database; both originals are untouched, and a restore
    /// never replaces an existing database it was not asked to.
    async fn back_up_one_database_of_two(
        docker: &bollard::Docker,
        mut access: ServerAccess,
        client: &aws_sdk_s3::Client,
    ) {
        wait_until_ready(docker, &mut access).await;
        // The server itself bounds every admin statement, so one Temps
        // stopped waiting for has ended too (`ADMIN_TIMEOUT`).
        let (bound_sql, bound) = match access.engine {
            DatabaseEngine::Postgres => ("SHOW statement_timeout", "1min"),
            DatabaseEngine::Mariadb => ("SELECT @@SESSION.lock_wait_timeout", "60"),
        };
        let said = access
            .run_admin(docker, "Reading the admin bound", bound_sql)
            .await
            .expect("read the admin bound");
        assert_eq!(
            said.trim(),
            bound,
            "admin statements are bounded by the server"
        );
        access
            .create_database(docker, "shop")
            .await
            .expect("create shop");
        access
            .create_database(docker, "blog")
            .await
            .expect("create blog");
        query(
            docker,
            &access,
            "shop",
            &format!(
                "CREATE TABLE orders (id int PRIMARY KEY, item text); \
                 INSERT INTO orders VALUES (1, '{SHOP_MARKER}');"
            ),
        )
        .await;
        query(
            docker,
            &access,
            "blog",
            &format!(
                "CREATE TABLE posts (id int PRIMARY KEY, title text); \
                 INSERT INTO posts VALUES (1, '{BLOG_MARKER}');"
            ),
        )
        .await;

        let key = engine::dump_key("", access.engine, "shared", "shop", 1, Utc::now());
        let size = access
            .dump_to_s3(
                docker,
                client.clone(),
                BUCKET,
                &key,
                "shop",
                &CancellationToken::new(),
            )
            .await
            .expect("dump shop");
        assert!(size > 0);

        let dump = dump_as_text(docker, &access, client, &key).await;
        assert!(dump.contains(SHOP_MARKER), "the dump holds shop's rows");
        assert!(!dump.contains(BLOG_MARKER), "the dump holds no blog row");
        assert!(!dump.contains("posts"), "the dump holds no blog table");

        restore_into(
            &access,
            docker,
            client,
            BUCKET,
            &key,
            "shop_restored",
            false,
        )
        .await
        .expect("restore into a new database");
        let restored = query(docker, &access, "shop_restored", "SELECT item FROM orders;").await;
        assert_eq!(restored.trim(), SHOP_MARKER);
        let tables = match access.engine {
            DatabaseEngine::Postgres => {
                query(
                    docker,
                    &access,
                    "shop_restored",
                    "SELECT count(*) FROM pg_tables WHERE schemaname = 'public' AND tablename = 'posts';",
                )
                .await
            }
            DatabaseEngine::Mariadb => {
                query(
                    docker,
                    &access,
                    "shop_restored",
                    "SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = 'shop_restored' AND TABLE_NAME = 'posts';",
                )
                .await
            }
        };
        assert_eq!(
            tables.trim(),
            "0",
            "the restored database has no blog table"
        );

        // Restoring onto an existing database without asking to replace it
        // fails and leaves it as it was.
        let refused = restore_into(&access, docker, client, BUCKET, &key, "blog", false).await;
        assert!(refused.is_err(), "blog exists and was not to be replaced");
        let blog = query(docker, &access, "blog", "SELECT title FROM posts;").await;
        assert_eq!(blog.trim(), BLOG_MARKER);
        let shop = query(docker, &access, "shop", "SELECT item FROM orders;").await;
        assert_eq!(shop.trim(), SHOP_MARKER);

        // A replacing restore from a dump that cannot be read leaves the
        // target as it was.
        let unreadable = restore_into(
            &access,
            docker,
            client,
            BUCKET,
            "database_backups/missing.dump",
            "blog",
            true,
        )
        .await;
        assert!(unreadable.is_err(), "no such dump");
        let blog = query(docker, &access, "blog", "SELECT title FROM posts;").await;
        assert_eq!(blog.trim(), BLOG_MARKER, "blog survives an unreadable dump");

        // Replacing, when asked, swaps in the dump's data. A session still
        // working in the target (the client of a restore a restart cut off,
        // say) is ended first, not waited for and not left writing into the
        // replacement.
        query(docker, &access, "shop_restored", "DELETE FROM orders;").await;
        // Sleeps once (orders is empty now), holding the table open: on
        // MariaDB that alone makes a plain `DROP DATABASE` wait for it.
        let holding = match access.engine {
            DatabaseEngine::Postgres => "SELECT pg_sleep(600), count(*) FROM orders",
            DatabaseEngine::Mariadb => "SELECT SLEEP(600), COUNT(*) FROM orders",
        };
        hold(docker, &access, "shop_restored", holding).await;
        // A database whose name differs only by case is another database on
        // these servers; its sessions are left alone.
        access
            .create_database(docker, "Shop_restored")
            .await
            .expect("create Shop_restored");
        let idle = match access.engine {
            DatabaseEngine::Postgres => "SELECT pg_sleep(600)",
            DatabaseEngine::Mariadb => "SELECT SLEEP(600)",
        };
        hold(docker, &access, "Shop_restored", idle).await;
        tokio::time::timeout(
            std::time::Duration::from_secs(45),
            restore_into(&access, docker, client, BUCKET, &key, "shop_restored", true),
        )
        .await
        .expect("replacing ends the session in the target rather than waiting for it")
        .expect("replace shop_restored");
        assert_eq!(
            sessions_on(docker, &access, "shop_restored").await,
            0,
            "nothing is left connected to the replaced database"
        );
        assert_eq!(
            sessions_on(docker, &access, "Shop_restored").await,
            1,
            "the database whose name differs only by case keeps its session"
        );
        let replaced = query(docker, &access, "shop_restored", "SELECT item FROM orders;").await;
        assert_eq!(replaced.trim(), SHOP_MARKER);
    }

    #[tokio::test]
    async fn postgres_backs_up_and_restores_one_database_of_a_shared_server() {
        let Some(docker) = docker().await else {
            return;
        };
        let (_storage, client) = storage().await;
        let server = GenericImage::new("postgres", "18-alpine")
            .with_env_var("POSTGRES_USER", "admin")
            .with_env_var("POSTGRES_PASSWORD", "admin-password")
            .with_env_var("POSTGRES_DB", "postgres")
            .start()
            .await
            .expect("start PostgreSQL");
        let access = ServerAccess {
            engine: DatabaseEngine::Postgres,
            service_id: 1,
            container: server.id().to_string(),
            user: "admin".to_string(),
            password: "admin-password".to_string(),
            over_tcp: false,
            configured_database: None,
        };
        back_up_one_database_of_two(&docker, access, &client).await;
    }

    #[tokio::test]
    async fn mariadb_backs_up_and_restores_one_database_of_a_shared_server() {
        let Some(docker) = docker().await else {
            return;
        };
        let (_storage, client) = storage().await;
        let server = GenericImage::new("mariadb", "11.4")
            .with_env_var("MARIADB_ROOT_PASSWORD", "root-password")
            .start()
            .await
            .expect("start MariaDB");
        let access = ServerAccess {
            engine: DatabaseEngine::Mariadb,
            service_id: 2,
            container: server.id().to_string(),
            user: "root".to_string(),
            password: "root-password".to_string(),
            over_tcp: false,
            configured_database: None,
        };
        back_up_one_database_of_two(&docker, access, &client).await;
    }
}

// ── Against a real database ───────────────────────────────────────────────

mod with_database {
    use super::*;
    use sea_orm::{ConnectionTrait, IntoActiveModel};

    /// Two projects (1 and 2) whose links both resolve to `shop` on
    /// PostgreSQL service 10, and an S3 source (3) nothing can reach.
    async fn shared_server() -> Option<(temps_test_utils::TestDatabase, DatabaseBackupService)> {
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("No container runtime, skipping: {error}");
                return None;
            }
            // A migration or schema failure must fail the test, not skip it.
            Err(error) => panic!("could not set up the test database: {error}"),
        };
        let db = test_db.connection_arc();
        db.execute_unprepared(
            "INSERT INTO projects (id,name,repo_name,repo_owner,directory,main_branch,preset,slug,\
             created_at,updated_at) VALUES \
             (1,'Shop','repo','owner','/','main','nodejs','shop',now(),now()), \
             (2,'Storefront','repo','owner','/','main','nodejs','storefront',now(),now());
             INSERT INTO external_services (id, name, service_type, status, topology, created_at, \
             updated_at) VALUES (10, 'shared-pg', 'postgres', 'running', 'standalone', now(), now());
             INSERT INTO project_services (project_id, service_id, database_provisioning_mode, \
             custom_database_name, env_aliases, created_at, updated_at) VALUES \
             (1, 10, 'custom', 'shop', '{}', now(), now()), \
             (2, 10, 'custom', 'shop', '{}', now(), now());
             INSERT INTO s3_sources (id, name, bucket_name, region, endpoint, bucket_path, \
             access_key_id, secret_key, is_default, created_at, updated_at) VALUES \
             (3, 'unreachable', 'dumps', 'us-east-1', 'http://127.0.0.1:1', '', 'not-encrypted', \
             'not-encrypted', false, now(), now());",
        )
        .await
        .expect("seed the shared server");
        let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
            "database-backup-db-tests",
        ));
        let docker = Arc::new(
            bollard::Docker::connect_with_local_defaults()
                .expect("Docker client configuration should be available"),
        );
        let manager = Arc::new(temps_providers::ExternalServiceManager::new(
            db.clone(),
            encryption.clone(),
            docker,
            Arc::new(temps_providers::DnsRegistry::new(db.clone())),
        ));
        let service = DatabaseBackupService::new(
            db,
            manager,
            encryption,
            Arc::new(temps_core::DockerHandle::disabled(
                "test",
                "no Docker in these tests",
            )),
        );
        Some((test_db, service))
    }

    async fn insert_schedule(
        service: &DatabaseBackupService,
        authorized_project_ids: Vec<i32>,
    ) -> database_backup_schedules::Model {
        database_backup_schedules::ActiveModel {
            project_id: Set(1),
            service_id: Set(10),
            database_name: Set("shop".to_string()),
            cron_expression: Set("0 0 3 * * *".to_string()),
            retention_days: Set(7),
            enabled: Set(true),
            authorized_project_ids: Set(authorized_project_ids),
            next_run_at: Set(Some(Utc::now() - chrono::Duration::minutes(1))),
            ..Default::default()
        }
        .insert(service.db.as_ref())
        .await
        .expect("insert schedule")
    }

    async fn insert_backup(
        service: &DatabaseBackupService,
        expires_at: Option<DateTime<Utc>>,
    ) -> database_backups::Model {
        let backup = database_backups::ActiveModel {
            project_id: Set(1),
            service_id: Set(10),
            database_name: Set("shop".to_string()),
            engine: Set("postgres".to_string()),
            format: Set("pg_custom".to_string()),
            status: Set(STATUS_COMPLETED.to_string()),
            trigger: Set(TRIGGER_MANUAL.to_string()),
            s3_source_id: Set(Some(3)),
            expires_at: Set(expires_at),
            created_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(service.db.as_ref())
        .await
        .expect("insert backup");
        let key = engine::dump_key(
            "",
            DatabaseEngine::Postgres,
            "shared-pg",
            "shop",
            backup.id,
            Utc::now(),
        );
        let mut located = backup.into_active_model();
        located.s3_key = Set(Some(key));
        located
            .update(service.db.as_ref())
            .await
            .expect("store the dump's key")
    }

    async fn backups_of(service: &DatabaseBackupService) -> Vec<database_backups::Model> {
        database_backups::Entity::find()
            .all(service.db.as_ref())
            .await
            .expect("list backups")
    }

    #[tokio::test]
    async fn a_schedule_stops_dumping_a_database_another_project_starts_sharing() {
        let Some((_db, service)) = shared_server().await else {
            return;
        };
        let databases = service.project_databases(1).await.expect("databases");
        assert_eq!(databases.len(), 1);
        assert_eq!(databases[0].database, "shop");
        assert_eq!(databases[0].shared_with_project_ids, vec![2]);

        // Made before project 2 shared the database: authorized for nobody.
        let schedule = insert_schedule(&service, Vec::new()).await;
        let report = service.tick().await.expect("tick");
        assert_eq!((report.started, report.skipped), (0, 1));
        let refused = backups_of(&service).await;
        assert_eq!(refused.len(), 1, "one visible refused run, no dump");
        assert_eq!(refused[0].status, STATUS_FAILED);
        assert_eq!(refused[0].schedule_id, Some(schedule.id));
        assert!(refused[0].expires_at.is_some());
        let message = refused[0].error_message.as_deref().unwrap_or_default();
        assert!(message.contains("projects [2]"), "{message}");
        let advanced = database_backup_schedules::Entity::find_by_id(schedule.id)
            .one(service.db.as_ref())
            .await
            .expect("load")
            .expect("schedule");
        assert!(advanced.next_run_at.is_some_and(|next| next > Utc::now()));
        assert!(advanced.enabled);

        // Authorized for project 2, the run gets past the sharing check (and
        // stops at the missing default storage instead).
        let mut authorized = advanced.into_active_model();
        authorized.authorized_project_ids = Set(vec![2]);
        authorized.next_run_at = Set(Some(Utc::now() - chrono::Duration::minutes(1)));
        authorized
            .update(service.db.as_ref())
            .await
            .expect("authorize");
        service.tick().await.expect("tick");
        assert_eq!(backups_of(&service).await.len(), 1, "no second refusal");
    }

    #[tokio::test]
    async fn a_tick_does_not_overwrite_a_schedule_edited_after_it_was_read() {
        let Some((_db, service)) = shared_server().await else {
            return;
        };
        let read = insert_schedule(&service, Vec::new()).await;
        let edited_next = Utc::now() + chrono::Duration::days(3);
        let mut edit = read.clone().into_active_model();
        edit.cron_expression = Set("0 0 5 * * *".to_string());
        edit.next_run_at = Set(Some(edited_next));
        edit.update(service.db.as_ref()).await.expect("edit");

        assert!(!service
            .advance_schedule(&read, Utc::now())
            .await
            .expect("advance"));
        let kept = database_backup_schedules::Entity::find_by_id(read.id)
            .one(service.db.as_ref())
            .await
            .expect("load")
            .expect("schedule");
        assert_eq!(kept.cron_expression, "0 0 5 * * *");
        assert_eq!(
            kept.next_run_at.map(|next| next.timestamp()),
            Some(edited_next.timestamp())
        );
        assert!(kept.last_run_at.is_none());

        // The current row advances.
        assert!(service
            .advance_schedule(&kept, Utc::now())
            .await
            .expect("advance"));
    }

    #[tokio::test]
    async fn a_dump_being_restored_is_not_deleted() {
        let Some((_db, service)) = shared_server().await else {
            return;
        };
        let backup = insert_backup(&service, None).await;
        let restore = database_restores::ActiveModel {
            project_id: Set(1),
            service_id: Set(10),
            backup_id: Set(Some(backup.id)),
            source_database: Set("shop".to_string()),
            target_database: Set("shop_restored".to_string()),
            overwrite: Set(false),
            status: Set(STATUS_PENDING.to_string()),
            created_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(service.db.as_ref())
        .await
        .expect("insert restore");

        let refused = service
            .delete_backup(1, backup.id)
            .await
            .expect_err("its restore is pending");
        assert!(matches!(
            refused,
            DatabaseBackupError::BackupInUse { backup_id, restore_id }
                if backup_id == backup.id && restore_id == restore.id
        ));
        assert_eq!(backups_of(&service).await.len(), 1);
    }

    /// Whichever starts first keeps the other out: both write into the service.
    /// So does an in-place restore that ended without Temps knowing whether its
    /// replay did.
    #[tokio::test]
    async fn a_database_and_its_whole_server_are_not_restored_at_once() {
        use super::super::super::restore::{insert_restore_run, RestoreError};
        use temps_entities::restore_runs;

        let Some((_db, service)) = shared_server().await else {
            return;
        };
        let db = service.db.as_ref();
        db.execute_unprepared(
            "INSERT INTO users (id, name, email, email_verified, created_at, updated_at) VALUES \
             (1, 'Tester', 'tester@example.com', true, now(), now());
             INSERT INTO external_services (id, name, service_type, status, topology, created_at, \
             updated_at) VALUES (11, 'neighbour', 'postgres', 'running', 'standalone', now(), now());",
        )
        .await
        .expect("a user and another service");
        let key =
            temps_core::EncryptionService::new("test_encryption_key_1234567890ab").expect("a key");
        let in_place = |service_id: i32| {
            let run = restore_runs::ActiveModel {
                source_service_id: Set(service_id),
                mode: Set("in_place".to_string()),
                status: Set("running".to_string()),
                phase: Set("restore".to_string()),
                parameter_overrides: Set(serde_json::json!({})),
                log_id: Set(uuid::Uuid::new_v4().to_string()),
                attempt: Set(1),
                created_by: Set(1),
                ..Default::default()
            };
            insert_restore_run(db, &key, run, None, service_id, true)
        };
        let backup = insert_backup(&service, None).await;
        let one_database = || service.record_restore(&backup, 10, "shop_restored", false, None);

        let run = in_place(10).await.expect("nothing else runs");
        let refused = |result: Result<database_restores::Model>, why: &str| {
            assert!(
                matches!(
                    result,
                    Err(DatabaseBackupError::ServiceBeingRestored { service_id: 10, restore_run_id })
                        if restore_run_id == run.id
                ),
                "{why}: {result:?}"
            );
        };
        refused(one_database().await, "it is running");
        let mut unknown = run.clone().into_active_model();
        unknown.status = Set("failed".to_string());
        unknown.login_rules = Set(Some(restore_runs::LOGIN_RULES_REMOVED.to_string()));
        let ended = unknown.update(db).await.expect("its end is unknown");
        refused(one_database().await, "its end is unknown");

        let mut known = ended.into_active_model();
        known.login_rules = Set(None);
        known.update(db).await.expect("it ended");
        let restore = one_database().await.expect("nothing else runs");
        let result = in_place(10).await;
        assert!(
            matches!(
                &result,
                Err(RestoreError::DatabaseRestoreActive {
                    service_id: 10,
                    database_restore_id,
                    database,
                }) if *database_restore_id == restore.id && database == "shop_restored"
            ),
            "{result:?}"
        );
        in_place(11).await.expect("another service");

        let mut done = restore.into_active_model();
        done.status = Set(STATUS_COMPLETED.to_string());
        done.update(db).await.expect("done");
        in_place(10).await.expect("the database restore ended");
    }

    #[tokio::test]
    async fn an_expired_dump_that_cannot_be_deleted_waits_and_lets_others_go_first() {
        let Some((_db, service)) = shared_server().await else {
            return;
        };
        let expired = insert_backup(&service, Some(Utc::now() - chrono::Duration::days(1))).await;
        let report = service.tick().await.expect("tick");
        assert_eq!(report.expired_deleted, 0);
        let kept = database_backups::Entity::find_by_id(expired.id)
            .one(service.db.as_ref())
            .await
            .expect("load")
            .expect("kept, its object could not be deleted");
        assert_eq!(
            kept.status, STATUS_COMPLETED,
            "back to completed, so it can still be restored and downloaded"
        );
        assert!(
            kept.expires_at
                .is_some_and(|at| at > Utc::now() + chrono::Duration::minutes(50)),
            "retried in an hour, behind the other expired dumps"
        );
    }

    /// Mark `backup` `deleting` under a claim made at `claimed_at`.
    async fn mark_deleting(
        service: &DatabaseBackupService,
        backup: &database_backups::Model,
        claimed_at: DateTime<Utc>,
    ) {
        let mut deleting = backup.clone().into_active_model();
        deleting.status = Set(STATUS_DELETING.to_string());
        deleting.deletion_claimed_at = Set(Some(claimed_at));
        deleting
            .update(service.db.as_ref())
            .await
            .expect("mark deleting");
    }

    async fn reload(
        service: &DatabaseBackupService,
        backup: &database_backups::Model,
    ) -> database_backups::Model {
        database_backups::Entity::find_by_id(backup.id)
            .one(service.db.as_ref())
            .await
            .expect("load")
            .expect("kept")
    }

    #[tokio::test]
    async fn an_abandoned_delete_is_retried_by_retention_even_if_the_dump_never_expires() {
        let Some((_db, service)) = shared_server().await else {
            return;
        };
        let abandoned = insert_backup(&service, None).await;
        mark_deleting(
            &service,
            &abandoned,
            Utc::now() - chrono::Duration::hours(2),
        )
        .await;
        let live = insert_backup(&service, Some(Utc::now() - chrono::Duration::days(1))).await;
        let live_claim = (Utc::now() - chrono::Duration::minutes(1)).trunc_subsecs(6);
        mark_deleting(&service, &live, live_claim).await;

        service.tick().await.expect("tick");

        let retried = reload(&service, &abandoned).await;
        assert_eq!(
            retried.status, STATUS_DELETING,
            "its object still cannot be deleted, and it is never offered for restore again"
        );
        assert!(
            retried
                .deletion_claimed_at
                .is_some_and(|at| at > Utc::now() - chrono::Duration::minutes(1)),
            "retention took the abandoned claim over"
        );
        assert_eq!(
            reload(&service, &live).await.deletion_claimed_at,
            Some(live_claim),
            "a live claim is left to its owner"
        );
    }

    #[tokio::test]
    async fn a_late_outcome_write_leaves_a_dump_claimed_for_deletion_alone() {
        let Some((_db, service)) = shared_server().await else {
            return;
        };
        let backup = insert_backup(&service, None).await;
        let claim = Utc::now().trunc_subsecs(6);
        mark_deleting(&service, &backup, claim).await;
        let mut finished = backup.clone().into_active_model();
        finished.status = Set(STATUS_COMPLETED.to_string());

        let written = persist_with_retry(
            service.db.as_ref(),
            finished,
            sea_orm::Condition::all()
                .add(database_backups::Column::Id.eq(backup.id))
                .add(database_backups::Column::Status.eq(STATUS_RUNNING)),
        )
        .await
        .expect("write");

        assert_eq!(written, 0);
        let row = reload(&service, &backup).await;
        assert_eq!(row.status, STATUS_DELETING, "the delete's claim stands");
        assert_eq!(row.deletion_claimed_at, Some(claim));
    }

    /// A scheduled dump queued while `shop` was project 1's alone, that
    /// starts after project 2 linked it.
    async fn queued_scheduled_dump(
        service: &DatabaseBackupService,
        authorized_project_ids: Vec<i32>,
    ) -> database_backups::Model {
        let schedule = insert_schedule(service, authorized_project_ids).await;
        database_backups::ActiveModel {
            project_id: Set(1),
            service_id: Set(10),
            database_name: Set("shop".to_string()),
            engine: Set("postgres".to_string()),
            format: Set("pg_custom".to_string()),
            status: Set(STATUS_PENDING.to_string()),
            trigger: Set(TRIGGER_SCHEDULED.to_string()),
            schedule_id: Set(Some(schedule.id)),
            s3_source_id: Set(Some(3)),
            created_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(service.db.as_ref())
        .await
        .expect("queue a scheduled dump")
    }

    #[tokio::test]
    async fn a_queued_scheduled_dump_is_refused_once_the_database_is_newly_shared() {
        let Some((_db, service)) = shared_server().await else {
            return;
        };
        let queued = queued_scheduled_dump(&service, Vec::new()).await;

        service.run_backup(queued.id).await;

        let row = reload(&service, &queued).await;
        assert_eq!(row.status, STATUS_FAILED);
        let message = row.error_message.unwrap_or_default();
        assert!(
            message.contains("now also used by projects [2]"),
            "refused before dumping, naming the new sharer: {message}"
        );
        assert!(row.started_at.is_none(), "the dump never started");
    }

    #[tokio::test]
    async fn a_queued_scheduled_dump_authorized_for_every_sharer_starts() {
        let Some((_db, service)) = shared_server().await else {
            return;
        };
        let queued = queued_scheduled_dump(&service, vec![2]).await;

        service.run_backup(queued.id).await;

        let row = reload(&service, &queued).await;
        assert!(
            row.started_at.is_some(),
            "it got past the check (and then failed only for want of Docker here)"
        );
        assert!(!row
            .error_message
            .unwrap_or_default()
            .contains("now also used by projects"));
    }

    async fn pending_manual_dump(
        service: &DatabaseBackupService,
        database: &str,
        status: &str,
    ) -> database_backups::Model {
        database_backups::ActiveModel {
            project_id: Set(1),
            service_id: Set(10),
            database_name: Set(database.to_string()),
            engine: Set("postgres".to_string()),
            format: Set("pg_custom".to_string()),
            status: Set(status.to_string()),
            trigger: Set(TRIGGER_MANUAL.to_string()),
            s3_source_id: Set(Some(3)),
            created_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(service.db.as_ref())
        .await
        .expect("queue a dump")
    }

    /// A queued dump whose project stopped using the database while it
    /// waited is refused, and the refusal is recorded even when the first
    /// write of it fails (a row left `pending` would hold the database).
    #[tokio::test]
    async fn a_queued_dump_of_a_database_its_project_dropped_is_refused_and_recorded() {
        let Some((_db, service)) = shared_server().await else {
            return;
        };
        let queued = pending_manual_dump(&service, "shop", STATUS_PENDING).await;
        service
            .db
            .execute_unprepared(
                "DELETE FROM project_services WHERE project_id = 1; \
                 CREATE SEQUENCE refuse_first_backup_update; \
                 CREATE FUNCTION refuse_first_backup_update() RETURNS trigger AS $$ \
                 BEGIN IF nextval('refuse_first_backup_update') = 1 THEN \
                 RAISE EXCEPTION 'connection reset (test)'; END IF; RETURN NEW; END; \
                 $$ LANGUAGE plpgsql; \
                 CREATE TRIGGER refuse_first_backup_update BEFORE UPDATE ON database_backups \
                 FOR EACH ROW EXECUTE FUNCTION refuse_first_backup_update();",
            )
            .await
            .expect("drop the link and fail the first write");

        service.run_backup(queued.id).await;

        let row = reload(&service, &queued).await;
        assert_eq!(row.status, STATUS_FAILED, "recorded on the second try");
        let message = row.error_message.unwrap_or_default();
        assert!(
            message.contains("no longer uses database 'shop'"),
            "{message}"
        );
        assert!(row.started_at.is_none(), "the dump never started");
    }

    /// The outcome write of one dump never touches another running dump.
    #[tokio::test]
    async fn a_finished_dump_writes_only_its_own_row() {
        let Some((_db, service)) = shared_server().await else {
            return;
        };
        let other = pending_manual_dump(&service, "blog", STATUS_RUNNING).await;
        let queued = pending_manual_dump(&service, "shop", STATUS_PENDING).await;

        // Docker is disabled here, so the dump fails; its outcome is written.
        service.run_backup(queued.id).await;

        let finished = reload(&service, &queued).await;
        assert_eq!(finished.status, STATUS_FAILED);
        assert!(finished.finished_at.is_some());
        let untouched = reload(&service, &other).await;
        assert_eq!(untouched.status, STATUS_RUNNING);
        assert_eq!(untouched.finished_at, None);
        assert_eq!(untouched.error_message, None);
    }

    /// A delete whose request may have reached storage keeps the dump
    /// `deleting`: the object may be gone, so it is never offered again.
    #[tokio::test]
    async fn a_delete_that_may_have_reached_storage_keeps_the_dump_deleting() {
        let Some((_db, service)) = shared_server().await else {
            return;
        };
        let encrypt = |value: &str| {
            service
                .encryption
                .encrypt_string(value)
                .expect("encrypt credential")
        };
        s3_sources::ActiveModel {
            id: Set(5),
            name: Set("unanswering".to_string()),
            bucket_name: Set("dumps".to_string()),
            region: Set("us-east-1".to_string()),
            endpoint: Set(Some("http://127.0.0.1:1".to_string())),
            bucket_path: Set(String::new()),
            access_key_id: Set(encrypt("key")),
            secret_key: Set(encrypt("secret")),
            force_path_style: Set(Some(true)),
            is_default: Set(false),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(service.db.as_ref())
        .await
        .expect("insert a source nothing answers on");
        let backup = insert_backup(&service, None).await;
        let mut moved = backup.clone().into_active_model();
        moved.s3_source_id = Set(Some(5));
        let backup = moved.update(service.db.as_ref()).await.expect("move");

        service
            .delete_backup(1, backup.id)
            .await
            .expect_err("nothing answers");

        let row = reload(&service, &backup).await;
        assert_eq!(row.status, STATUS_DELETING);
        assert!(
            row.deletion_claimed_at.is_some(),
            "retried once the claim lapses"
        );
    }

    /// Retention waits on storage, up to five minutes per dump, so the
    /// schedule scan runs in its own loop: a delete that storage never
    /// answers must not keep a due schedule from starting its run.
    #[tokio::test]
    async fn a_delete_storage_never_answers_does_not_hold_up_due_schedules() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::AsyncReadExt;

        let Some((_db, service)) = shared_server().await else {
            return;
        };
        // Storage that accepts the delete and never answers. `closed` records
        // whether the client gave up on it.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a silent storage endpoint");
        let address = listener.local_addr().expect("silent endpoint address");
        let closed = Arc::new(AtomicBool::new(false));
        let (accepted_tx, mut accepted_rx) = tokio::sync::mpsc::channel::<()>(4);
        let silent = {
            let closed = closed.clone();
            tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let _ = accepted_tx.try_send(());
                    let closed = closed.clone();
                    tokio::spawn(async move {
                        let mut buffer = [0u8; 4096];
                        while matches!(stream.read(&mut buffer).await, Ok(read) if read > 0) {}
                        closed.store(true, Ordering::SeqCst);
                    });
                }
            })
        };
        let encrypt = |value: &str| {
            service
                .encryption
                .encrypt_string(value)
                .expect("encrypt credential")
        };
        s3_sources::ActiveModel {
            id: Set(6),
            name: Set("silent".to_string()),
            bucket_name: Set("dumps".to_string()),
            region: Set("us-east-1".to_string()),
            endpoint: Set(Some(format!("http://{address}"))),
            bucket_path: Set(String::new()),
            access_key_id: Set(encrypt("key")),
            secret_key: Set(encrypt("secret")),
            force_path_style: Set(Some(true)),
            is_default: Set(false),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(service.db.as_ref())
        .await
        .expect("insert a source that never answers");
        let expired = insert_backup(&service, Some(Utc::now() - chrono::Duration::days(1))).await;
        let mut moved = expired.into_active_model();
        moved.s3_source_id = Set(Some(6));
        moved.update(service.db.as_ref()).await.expect("move");

        let watch = async {
            tokio::time::timeout(std::time::Duration::from_secs(30), accepted_rx.recv())
                .await
                .expect("retention sends the delete")
                .expect("the silent endpoint is listening");
            // The delete is now in flight. A schedule falls due.
            let schedule = insert_schedule(&service, vec![2]).await;
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
            let advanced = loop {
                let row = database_backup_schedules::Entity::find_by_id(schedule.id)
                    .one(service.db.as_ref())
                    .await
                    .expect("reload schedule")
                    .expect("schedule exists");
                if row.next_run_at > Some(Utc::now()) {
                    break true;
                }
                if tokio::time::Instant::now() >= deadline {
                    break false;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            };
            advanced
        };
        // The scheduler runs until the watch ends; dropping it then ends the
        // delete still waiting on storage.
        let advanced = tokio::select! {
            () = service.run_scheduler_every(
                CancellationToken::new(),
                std::time::Duration::from_millis(200),
            ) => panic!("the scheduler stopped without being cancelled"),
            advanced = watch => advanced,
        };

        assert!(advanced, "the due schedule ran while the delete waited");
        assert!(
            !closed.load(Ordering::SeqCst),
            "the delete was still waiting on storage when the schedule ran"
        );
        silent.abort();
    }

    #[tokio::test]
    async fn a_dump_another_caller_is_deleting_is_refused() {
        let Some((_db, service)) = shared_server().await else {
            return;
        };
        let backup = insert_backup(&service, None).await;
        let claim = (Utc::now() - chrono::Duration::minutes(1)).trunc_subsecs(6);
        mark_deleting(&service, &backup, claim).await;

        let refused = service
            .delete_backup(1, backup.id)
            .await
            .expect_err("another caller's claim is live");

        assert!(matches!(
            refused,
            DatabaseBackupError::BackupBeingDeleted { backup_id, claimed_at }
                if backup_id == backup.id && claimed_at == claim
        ));
        assert_eq!(
            reload(&service, &backup).await.deletion_claimed_at,
            Some(claim)
        );
    }

    /// A caller whose claim was taken over, and whose own delete then fails,
    /// must not put the dump back to `completed` under the new owner: a
    /// restore could then start from a dump the new owner is deleting.
    #[tokio::test]
    async fn a_failed_delete_does_not_release_a_claim_it_no_longer_owns() {
        let Some((_db, service)) = shared_server().await else {
            return;
        };
        let backup = insert_backup(&service, None).await;
        let (claimed, first) = service
            .claim_for_deletion(backup.id)
            .await
            .expect("claim")
            .expect("the dump exists");
        assert_eq!(claimed.status, STATUS_COMPLETED);
        // The first claim lapses and a second caller takes it over.
        let lapsed = first - chrono::Duration::hours(2);
        mark_deleting(&service, &backup, lapsed).await;
        let (_, second) = service
            .claim_for_deletion(backup.id)
            .await
            .expect("take the lapsed claim over")
            .expect("the dump exists");

        service.release_deletion_claim(&claimed, first).await;

        let row = reload(&service, &backup).await;
        assert_eq!(row.status, STATUS_DELETING, "still the second caller's");
        assert_eq!(row.deletion_claimed_at, Some(second));
    }

    #[tokio::test]
    async fn a_failed_delete_releases_its_own_claim() {
        let Some((_db, service)) = shared_server().await else {
            return;
        };
        let backup = insert_backup(&service, None).await;
        service
            .delete_backup(1, backup.id)
            .await
            .expect_err("the storage source is unreachable");
        let row = reload(&service, &backup).await;
        assert_eq!(row.status, STATUS_COMPLETED);
        assert_eq!(row.deletion_claimed_at, None);
    }

    /// Deleting a dump must not hold a pooled connection across the S3 call:
    /// with a pool of one, loading the storage credentials inside the claim
    /// would wait for itself until the pool's acquire timeout.
    #[tokio::test]
    async fn a_dump_is_deleted_on_a_one_connection_pool() {
        use crate::test_rustfs::{
            rustfs_container_request, wait_for_rustfs_ready, RUSTFS_ACCESS_KEY, RUSTFS_S3_PORT,
            RUSTFS_SECRET_KEY,
        };
        use testcontainers::runners::AsyncRunner;

        let Some((test_db, service)) = shared_server().await else {
            return;
        };
        // The database already started, so a runtime is there: a RustFS that
        // does not start (a bad image, say) is a failure, not a skip.
        let rustfs = rustfs_container_request()
            .start()
            .await
            .expect("start RustFS");
        let port = rustfs
            .get_host_port_ipv4(RUSTFS_S3_PORT)
            .await
            .expect("RustFS port");
        wait_for_rustfs_ready(port).await.expect("RustFS ready");
        let s3 = aws_sdk_s3::Client::from_conf(
            crate::engines::v2_common::s3_config_builder(
                "us-east-1",
                true,
                aws_sdk_s3::config::Credentials::new(
                    RUSTFS_ACCESS_KEY,
                    RUSTFS_SECRET_KEY,
                    None,
                    None,
                    "database-backup-test",
                ),
                Some(&format!("http://127.0.0.1:{port}")),
            )
            .build(),
        );
        s3.create_bucket()
            .bucket("dumps")
            .send()
            .await
            .expect("create bucket");
        let encrypt = |value: &str| {
            service
                .encryption
                .encrypt_string(value)
                .expect("encrypt credential")
        };
        s3_sources::ActiveModel {
            id: Set(4),
            name: Set("rustfs".to_string()),
            bucket_name: Set("dumps".to_string()),
            region: Set("us-east-1".to_string()),
            endpoint: Set(Some(format!("http://127.0.0.1:{port}"))),
            bucket_path: Set(String::new()),
            access_key_id: Set(encrypt(RUSTFS_ACCESS_KEY)),
            secret_key: Set(encrypt(RUSTFS_SECRET_KEY)),
            force_path_style: Set(Some(true)),
            is_default: Set(false),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(service.db.as_ref())
        .await
        .expect("insert the RustFS source");
        let backup = insert_backup(&service, None).await;
        let key = backup.s3_key.clone().expect("key");
        let mut stored = backup.into_active_model();
        stored.s3_source_id = Set(Some(4));
        let backup = stored.update(service.db.as_ref()).await.expect("move");
        s3.put_object()
            .bucket("dumps")
            .key(&key)
            .body(aws_sdk_s3::primitives::ByteStream::from_static(b"dump"))
            .send()
            .await
            .expect("store the dump");

        let one_connection = Arc::new(
            sea_orm::Database::connect(
                sea_orm::ConnectOptions::new(test_db.database_url.clone())
                    .max_connections(1)
                    .min_connections(1)
                    .acquire_timeout(std::time::Duration::from_secs(5))
                    .to_owned(),
            )
            .await
            .expect("connect with a pool of one"),
        );
        let narrow = DatabaseBackupService::new(
            one_connection.clone(),
            service.manager.clone(),
            service.encryption.clone(),
            Arc::new(temps_core::DockerHandle::disabled(
                "test",
                "no Docker in these tests",
            )),
        );
        narrow
            .delete_backup(1, backup.id)
            .await
            .expect("deleted without waiting on its own connection");

        assert!(database_backups::Entity::find_by_id(backup.id)
            .one(service.db.as_ref())
            .await
            .expect("load")
            .is_none());
        assert!(
            s3.head_object()
                .bucket("dumps")
                .key(&key)
                .send()
                .await
                .is_err(),
            "the stored dump is gone"
        );
    }

    /// A backup of `database` and a restore in `status`, created at
    /// `created_at`. One run per database may be active, so each active run
    /// needs its own.
    async fn insert_run(
        service: &DatabaseBackupService,
        database: &str,
        status: &str,
        created_at: DateTime<Utc>,
    ) -> (i32, i32) {
        let backup = insert_backup(service, None).await;
        let mut run = backup.into_active_model();
        run.database_name = Set(database.to_string());
        run.status = Set(status.to_string());
        run.created_at = Set(created_at);
        let backup = run.update(service.db.as_ref()).await.expect("backup run");
        let restore = database_restores::ActiveModel {
            project_id: Set(1),
            service_id: Set(10),
            backup_id: Set(None),
            source_database: Set(database.to_string()),
            target_database: Set(format!("{database}_restored_{}", backup.id)),
            overwrite: Set(false),
            status: Set(status.to_string()),
            created_at: Set(created_at),
            ..Default::default()
        }
        .insert(service.db.as_ref())
        .await
        .expect("restore run");
        (backup.id, restore.id)
    }

    async fn statuses(
        service: &DatabaseBackupService,
        (backup, restore): (i32, i32),
    ) -> (String, String) {
        let backup = database_backups::Entity::find_by_id(backup)
            .one(service.db.as_ref())
            .await
            .expect("load backup")
            .expect("backup");
        let restore = database_restores::Entity::find_by_id(restore)
            .one(service.db.as_ref())
            .await
            .expect("load restore")
            .expect("restore");
        (backup.status, restore.status)
    }

    /// Make every update of `database_restores` fail until the returned
    /// statement drops the trigger.
    async fn break_restore_updates(service: &DatabaseBackupService) -> &'static str {
        service
            .db
            .execute_unprepared(
                "CREATE FUNCTION refuse_restore_update() RETURNS trigger AS $$ \
                 BEGIN RAISE EXCEPTION 'database_restores is read-only in this test'; END; \
                 $$ LANGUAGE plpgsql; \
                 CREATE TRIGGER refuse_restore_update BEFORE UPDATE ON database_restores \
                 FOR EACH ROW EXECUTE FUNCTION refuse_restore_update();",
            )
            .await
            .expect("install the failing trigger");
        "DROP TRIGGER refuse_restore_update ON database_restores"
    }

    #[tokio::test]
    async fn recovery_fails_only_runs_from_before_the_restart() {
        let Some((_db, service)) = shared_server().await else {
            return;
        };
        let started = Utc::now();
        let before = started - chrono::Duration::minutes(5);
        let after = started + chrono::Duration::seconds(1);
        let old_pending = insert_run(&service, "shop", STATUS_PENDING, before).await;
        let old_running = insert_run(&service, "blog", STATUS_RUNNING, before).await;
        let old_finished = insert_run(&service, "shop", STATUS_COMPLETED, before).await;
        let new_running = insert_run(&service, "wiki", STATUS_RUNNING, after).await;

        let failed = service.fail_interrupted(started).await.expect("recover");

        assert_eq!(failed, 4, "two backups and two restores");
        let failed_pair = (STATUS_FAILED.to_string(), STATUS_FAILED.to_string());
        assert_eq!(statuses(&service, old_pending).await, failed_pair);
        assert_eq!(statuses(&service, old_running).await, failed_pair);
        assert_eq!(
            statuses(&service, old_finished).await,
            (STATUS_COMPLETED.to_string(), STATUS_COMPLETED.to_string()),
            "a finished run is left alone"
        );
        assert_eq!(
            statuses(&service, new_running).await,
            (STATUS_RUNNING.to_string(), STATUS_RUNNING.to_string()),
            "this process's own run is left alone"
        );
    }

    #[tokio::test]
    async fn recovery_changes_both_tables_or_neither() {
        let Some((_db, service)) = shared_server().await else {
            return;
        };
        let started = Utc::now();
        let interrupted = insert_run(
            &service,
            "shop",
            STATUS_RUNNING,
            started - chrono::Duration::minutes(5),
        )
        .await;
        break_restore_updates(&service).await;

        service
            .fail_interrupted(started)
            .await
            .expect_err("the restore update fails");

        assert_eq!(
            statuses(&service, interrupted).await,
            (STATUS_RUNNING.to_string(), STATUS_RUNNING.to_string()),
            "the backup's update was rolled back with the restore's"
        );
    }

    #[tokio::test]
    async fn recovery_is_retried_until_it_succeeds() {
        let Some((_db, service)) = shared_server().await else {
            return;
        };
        let service = Arc::new(service);
        let started = Utc::now();
        let interrupted = insert_run(
            &service,
            "shop",
            STATUS_RUNNING,
            started - chrono::Duration::minutes(5),
        )
        .await;
        let repair = break_restore_updates(&service).await;

        let cancel = CancellationToken::new();
        let recovering = {
            let service = service.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move {
                service
                    .recover_interrupted_every(
                        started,
                        &cancel,
                        std::time::Duration::from_millis(50),
                    )
                    .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !recovering.is_finished(),
            "recovery keeps trying while it fails, so the scheduler does not start yet"
        );
        assert_eq!(
            statuses(&service, interrupted).await,
            (STATUS_RUNNING.to_string(), STATUS_RUNNING.to_string())
        );

        service
            .db
            .execute_unprepared(repair)
            .await
            .expect("drop the failing trigger");
        tokio::time::timeout(std::time::Duration::from_secs(10), recovering)
            .await
            .expect("recovery finishes once it can")
            .expect("recovery task");
        assert_eq!(
            statuses(&service, interrupted).await,
            (STATUS_FAILED.to_string(), STATUS_FAILED.to_string())
        );
    }

    #[tokio::test]
    async fn recovery_stops_retrying_on_shutdown() {
        let Some((_db, service)) = shared_server().await else {
            return;
        };
        let started = Utc::now();
        insert_run(
            &service,
            "shop",
            STATUS_RUNNING,
            started - chrono::Duration::minutes(5),
        )
        .await;
        break_restore_updates(&service).await;
        let service = Arc::new(service);
        let cancel = CancellationToken::new();
        let recovering = {
            let service = service.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move {
                service
                    .recover_interrupted_every(
                        started,
                        &cancel,
                        std::time::Duration::from_secs(3600),
                    )
                    .await
            })
        };
        // Long enough for the first attempt to fail and the hour's wait to
        // begin.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(!recovering.is_finished(), "waiting to retry");

        cancel.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(10), recovering)
            .await
            .expect("returns on shutdown instead of finishing the hour's wait")
            .expect("recovery task");
    }

    #[tokio::test]
    async fn a_queued_overwrite_is_refused_once_the_target_is_shared() {
        let Some((_db, service)) = shared_server().await else {
            return;
        };
        let backup = insert_backup(&service, None).await;
        // Queued when `shop` was project 1's alone; project 2 now shares it.
        let restore = database_restores::ActiveModel {
            project_id: Set(1),
            service_id: Set(10),
            backup_id: Set(Some(backup.id)),
            source_database: Set("shop".to_string()),
            target_database: Set("shop".to_string()),
            overwrite: Set(true),
            status: Set(STATUS_RUNNING.to_string()),
            created_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(service.db.as_ref())
        .await
        .expect("insert restore");
        let refused = service
            .execute_restore(&restore)
            .await
            .expect_err("shop is shared now");
        assert!(matches!(
            refused,
            DatabaseBackupError::OverwriteNotOwned {
                project_id: 1,
                service_id: 10,
                ..
            }
        ));
        assert_eq!(
            service
                .projects_sharing_backup(&backup)
                .await
                .expect("sharers"),
            vec![2]
        );
    }

    #[tokio::test]
    async fn a_retention_change_leaves_the_expression_and_next_run_alone() {
        let Some((_db, service)) = shared_server().await else {
            return;
        };
        let schedule = insert_schedule(&service, Vec::new()).await;
        let updated = service
            .update_schedule(
                1,
                schedule.id,
                ScheduleChanges {
                    cron_expression: None,
                    retention_days: Some(30),
                    enabled: None,
                },
            )
            .await
            .expect("update retention");
        assert_eq!(updated.retention_days, 30);
        assert_eq!(updated.cron_expression, schedule.cron_expression);
        assert_eq!(
            updated.next_run_at.map(|at| at.timestamp()),
            schedule.next_run_at.map(|at| at.timestamp()),
            "the next run is not recomputed"
        );

        // Re-enabling a disabled schedule moves its next run to the future.
        service
            .update_schedule(
                1,
                schedule.id,
                ScheduleChanges {
                    cron_expression: None,
                    retention_days: None,
                    enabled: Some(false),
                },
            )
            .await
            .expect("disable");
        let enabled = service
            .update_schedule(
                1,
                schedule.id,
                ScheduleChanges {
                    cron_expression: None,
                    retention_days: None,
                    enabled: Some(true),
                },
            )
            .await
            .expect("enable");
        assert!(enabled.enabled);
        assert!(enabled.next_run_at.is_some_and(|at| at > Utc::now()));

        let missing = service
            .update_schedule(
                2,
                schedule.id,
                ScheduleChanges {
                    cron_expression: None,
                    retention_days: Some(3),
                    enabled: None,
                },
            )
            .await
            .expect_err("another project's schedule");
        assert!(matches!(
            missing,
            DatabaseBackupError::ScheduleNotFound { .. }
        ));
    }
}
