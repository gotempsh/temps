// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A service whose stored settings do not open with this server's key is not
//! backed up with default ones, by any engine.

use std::sync::Arc;

use sea_orm::{DatabaseBackend, DatabaseConnection, MockDatabase};
use serde_json::json;
use temps_core::EncryptionService;
use temps_providers::worker_s3_scope::WorkerCredentialScoper;
use temps_providers::ExternalServiceManager;

use super::*;
use crate::execution::engine_v2::{BackupContext, BackupEngine, BackupError};

const SERVICE_ID: i32 = 7;

fn encryption(key: &str) -> Arc<EncryptionService> {
    Arc::new(EncryptionService::new(&key.repeat(32)).unwrap())
}

fn service(service_type: &str, config: Option<String>) -> temps_entities::external_services::Model {
    let now = chrono::Utc::now();
    temps_entities::external_services::Model {
        id: SERVICE_ID,
        name: "orders".to_string(),
        service_type: service_type.to_string(),
        version: None,
        status: "running".to_string(),
        created_at: now,
        updated_at: now,
        slug: None,
        config,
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

/// What every engine is built from. Nothing here can be reached: a backup that
/// gets past the settings fails for another reason than the one asserted.
struct Plane {
    db: Arc<DatabaseConnection>,
    encryption_service: Arc<EncryptionService>,
    docker: bollard::Docker,
    manager: Arc<ExternalServiceManager>,
    worker_credentials: Arc<WorkerCredentialScoper>,
}

impl Plane {
    fn new(db: MockDatabase) -> Self {
        let db = Arc::new(db.into_connection());
        let encryption_service = encryption("0a");
        let docker = bollard::Docker::connect_with_http(
            "http://127.0.0.1:9",
            1,
            bollard::API_DEFAULT_VERSION,
        )
        .expect("building an HTTP Docker client does not connect");
        Self {
            manager: Arc::new(ExternalServiceManager::new(
                db.clone(),
                encryption_service.clone(),
                Arc::new(docker.clone()),
                Arc::new(temps_providers::DnsRegistry::new(db.clone())),
            )),
            worker_credentials: Arc::new(WorkerCredentialScoper::new(encryption_service.clone())),
            db,
            encryption_service,
            docker,
        }
    }
}

type Build = fn(&Plane) -> Box<dyn BackupEngine>;

/// Every engine that reads the login or the image from the stored settings,
/// with the type of its service.
fn engines() -> Vec<(&'static str, Build)> {
    vec![
        ("mariadb", |p| {
            Box::new(mariadb_dump::MariadbDumpEngine::new(
                mariadb_dump::MariadbDumpDeps {
                    db: p.db.clone(),
                    encryption_service: p.encryption_service.clone(),
                    docker: Some(p.docker.clone()),
                    manager: p.manager.clone(),
                    worker_credentials: p.worker_credentials.clone(),
                },
            ))
        }),
        ("mongodb", |p| {
            Box::new(mongodb::MongodbEngine::new(mongodb::MongodbDeps {
                db: p.db.clone(),
                encryption_service: p.encryption_service.clone(),
                docker: Some(p.docker.clone()),
                manager: p.manager.clone(),
                worker_credentials: p.worker_credentials.clone(),
            }))
        }),
        ("postgres", |p| {
            Box::new(postgres_cluster::PostgresClusterEngine::new(
                postgres_cluster::PostgresClusterDeps {
                    db: p.db.clone(),
                    external_service_manager: p.manager.clone(),
                    encryption_service: p.encryption_service.clone(),
                    docker: Some(p.docker.clone()),
                    worker_credentials: p.worker_credentials.clone(),
                },
            ))
        }),
        ("postgres", |p| {
            Box::new(postgres_pgdump::PostgresPgDumpEngine::new(
                postgres_pgdump::PostgresPgDumpDeps {
                    db: p.db.clone(),
                    encryption_service: p.encryption_service.clone(),
                    docker: p.docker.clone(),
                },
            ))
        }),
        ("postgres", |p| {
            Box::new(postgres_walg::PostgresWalgEngine::new(
                postgres_walg::PostgresWalgDeps {
                    db: p.db.clone(),
                    encryption_service: p.encryption_service.clone(),
                    docker: Some(p.docker.clone()),
                    manager: p.manager.clone(),
                    worker_credentials: p.worker_credentials.clone(),
                },
            ))
        }),
        ("redis", |p| {
            Box::new(redis::RedisEngine::new(redis::RedisDeps {
                db: p.db.clone(),
                encryption_service: p.encryption_service.clone(),
                docker: Some(p.docker.clone()),
                manager: p.manager.clone(),
                worker_credentials: p.worker_credentials.clone(),
            }))
        }),
        ("s3", |p| {
            Box::new(s3_mirror::S3MirrorEngine::new(s3_mirror::S3MirrorDeps {
                db: p.db.clone(),
                encryption_service: p.encryption_service.clone(),
                docker: p.docker.clone(),
            }))
        }),
    ]
}

#[tokio::test]
async fn no_engine_backs_up_a_service_whose_settings_do_not_open() {
    let sealed_elsewhere = encryption("0b")
        .encrypt_string(&json!({"password": "s3cr3t"}).to_string())
        .unwrap();
    for (service_type, build) in engines() {
        let sealed = service(service_type, Some(sealed_elsewhere.clone()));
        let plane = Plane::new(
            MockDatabase::new(DatabaseBackend::Postgres).append_query_results([vec![sealed]]),
        );
        let engine = build(&plane);
        let error = engine
            .run(&BackupContext {
                backup_id: 41,
                engine_key: engine.engine().to_string(),
                params: json!({"service_id": SERVICE_ID, "s3_source_id": 2}),
                cancel: tokio_util::sync::CancellationToken::new(),
                db: plane.db.clone(),
            })
            .await
            .expect_err("a backup with default settings");
        let name = engine.engine();
        assert!(
            matches!(&error, BackupError::PermanentFailure { reason }
                if reason.contains("stored settings and login of service 7 ('orders')")
                    && reason.contains("encryption key")),
            "{name}: {error:?}"
        );
    }
}

#[test]
fn settings_open_or_the_reason_names_the_service() {
    let this_server = encryption("0a");
    let open = |config: Option<String>| {
        v2_common::open_service_settings(&service("redis", config), &this_server)
    };
    let sealed = |plain: &str| Some(this_server.encrypt_string(plain).unwrap());

    assert_eq!(
        open(sealed(r#"{"password":"s3cr3t"}"#)).unwrap(),
        json!({"password": "s3cr3t"})
    );
    // Nothing stored is nothing that fails to open.
    assert_eq!(open(None).unwrap(), json!({}));

    let error = open(sealed(r#"{"password":"s3cr3t""#)).unwrap_err();
    assert!(error.is_permanent(), "{error:?}");
    let error = error.to_string();
    assert!(error.contains("service 7 ('orders')"), "{error}");
    assert!(error.contains("not valid JSON"), "{error}");
    assert!(!error.contains("s3cr3t"), "{error}");
}
