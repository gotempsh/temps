// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use chrono::TimeZone;
use sea_orm::{DatabaseBackend, MockDatabase};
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
        s3_key: (status == STATUS_COMPLETED).then(|| "database_backups/x.dump".to_string()),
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

        // Replacing, when asked, swaps in the dump's data.
        query(docker, &access, "shop_restored", "DELETE FROM orders;").await;
        restore_into(&access, docker, client, BUCKET, &key, "shop_restored", true)
            .await
            .expect("replace shop_restored");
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
        };
        back_up_one_database_of_two(&docker, access, &client).await;
    }
}
