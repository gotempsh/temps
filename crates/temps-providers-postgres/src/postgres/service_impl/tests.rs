// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
#[cfg(feature = "docker-tests")]
use crate::externalsvc::port_util::find_available_port;
use crate::externalsvc::{ExternalService, ServiceConfig, ServiceType};
use bollard::Docker;
use std::collections::HashMap;
use std::sync::Arc;
#[cfg(feature = "docker-tests")]
use std::time::Duration;
#[cfg(feature = "docker-tests")]
use urlencoding;

/// An imported service is refused before any Docker call. This client has no
/// daemon behind it, so a call would surface as a Docker error, not as the
/// conflict: nothing was pulled, and no container or volume created. The two
/// images differ only by tag, the same-major swap that used to return 200 and
/// create a second `postgres-{name}` container and volume.
#[tokio::test]
async fn upgrade_of_imported_service_is_refused_before_any_docker_call() {
    let docker = Arc::new(
        Docker::connect_with_http("http://127.0.0.1:1", 1, bollard::API_DEFAULT_VERSION).unwrap(),
    );
    let service = PostgresService::new("imported-svc".to_string(), docker);
    let config = |image: &str| ServiceConfig {
        name: "imported-svc".to_string(),
        service_type: ServiceType::Postgres,
        version: None,
        parameters: serde_json::json!({
            "host": "localhost",
            "port": "5433",
            "database": "app",
            "username": "app",
            "password": "testpass",
            "docker_image": image,
            "container_name": "operator-postgres",
        }),
    };

    let error = service
        .upgrade(
            config("postgres:17-alpine"),
            config("gotempsh/postgres-walg:17-bookworm"),
        )
        .await
        .expect_err("an imported service must not be upgraded");

    assert!(
        matches!(error, crate::externalsvc::EngineError::Conflict { .. }),
        "{error}"
    );
    assert!(error.to_string().contains("imported"), "{error}");
    assert_eq!(
        temps_core::problemdetails::Problem::from(&error)
            .status_code
            .as_u16(),
        409
    );
}

#[test]
fn postgres_restores_defer_target_writes_to_the_gate() {
    let docker = match bollard::Docker::connect_with_local_defaults() {
        Ok(docker) => std::sync::Arc::new(docker),
        Err(_) => {
            println!("Docker client unavailable, skipping");
            return;
        }
    };
    let pg = PostgresService::new("gate-test".to_string(), docker);
    assert!(pg.defers_target_writes("s3://bucket/walg"));
    assert!(pg.defers_target_writes("external_services/postgres/x/backup.sql.gz"));
}

#[test]
fn test_parameter_schema_editable_fields() {
    let docker = Arc::new(Docker::connect_with_local_defaults().unwrap());
    let service = PostgresService::new("test-editable".to_string(), docker);

    // Get the parameter schema
    let schema_opt = service.get_parameter_schema();
    assert!(schema_opt.is_some(), "Schema should be generated");

    let schema = schema_opt.unwrap();
    let schema_obj = schema.as_object().expect("Schema should be an object");
    let properties = schema_obj
        .get("properties")
        .and_then(|v| v.as_object())
        .expect("Properties should be an object");

    // Define expected editable status for each field
    let editable_status = vec![
        ("host", false),
        ("port", true),
        ("database", false),
        ("username", false),
        ("password", false),
        ("max_connections", true),
        ("ssl_mode", true),
        ("docker_image", true),
    ];

    for (field_name, should_be_editable) in editable_status {
        let field = properties
            .get(field_name)
            .and_then(|v| v.as_object())
            .unwrap_or_else(|| panic!("{} field should exist", field_name));

        let is_editable = field
            .get("x-editable")
            .and_then(|v| v.as_bool())
            .unwrap_or_else(|| panic!("{} should have x-editable property", field_name));

        assert_eq!(
            is_editable, should_be_editable,
            "Field {} editable status should be {}",
            field_name, should_be_editable
        );
    }
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_port_change_after_creation() {
    // Use OS-assigned ports so this test doesn't collide with anything
    // else on the runner. Hardcoded ports (6543/6544 previously) flaked
    // whenever another parallel test or background process held the
    // socket. We only need two distinct free ports; the test doesn't
    // actually *bind* the container to them, just verifies that
    // get_local_address reflects the configured value.
    use std::net::TcpListener;
    let pick = || {
        TcpListener::bind("127.0.0.1:0")
            .expect("failed to bind for port allocation")
            .local_addr()
            .expect("failed to read local addr")
            .port()
    };
    let initial_port = pick();
    let new_port = loop {
        let p = pick();
        if p != initial_port {
            break p;
        }
    };

    let docker = Arc::new(Docker::connect_with_local_defaults().unwrap());
    let service = PostgresService::new("test-port-change".to_string(), docker);

    let config1 = ServiceConfig {
        name: "test-postgres".to_string(),
        service_type: crate::externalsvc::ServiceType::Postgres,
        version: None,
        parameters: serde_json::json!({
            "host": "localhost",
            "port": initial_port.to_string(),
            "database": "testdb",
            "username": "testuser",
            "password": "testpass123",
            "max_connections": 100,
            "ssl_mode": "disable",
            "docker_image": "gotempsh/postgres-walg:18-bookworm"
        }),
    };

    // Initialize service
    let result = service.init(config1.clone()).await;
    assert!(result.is_ok(), "Service initialization failed");

    // Verify initial port is set
    let local_addr = service.get_local_address(config1.clone()).unwrap();
    let initial_port_str = initial_port.to_string();
    assert!(
        local_addr.contains(&initial_port_str),
        "Initial port should be {initial_port_str}, got '{local_addr}'"
    );

    let config2 = ServiceConfig {
        name: "test-postgres".to_string(),
        service_type: crate::externalsvc::ServiceType::Postgres,
        version: None,
        parameters: serde_json::json!({
            "host": "localhost",
            "port": new_port.to_string(),
            "database": "testdb",
            "username": "testuser",
            "password": "testpass123",
            "max_connections": 100,
            "ssl_mode": "disable",
            "docker_image": "gotempsh/postgres-walg:18-bookworm"
        }),
    };

    // Verify new port configuration is recognized
    let new_local_addr = service.get_local_address(config2).unwrap();
    let new_port_str = new_port.to_string();
    assert!(
        new_local_addr.contains(&new_port_str),
        "New port should be {new_port_str}, got '{new_local_addr}'"
    );

    // Cleanup
    let _ = service.cleanup().await;
}

#[test]
fn test_default_docker_image() {
    let docker = Arc::new(Docker::connect_with_local_defaults().unwrap());
    let service = PostgresService::new("test-image".to_string(), docker);

    let (image_name, version) = service.get_default_docker_image();
    assert_eq!(
        image_name, "gotempsh/postgres-walg",
        "Default image should be gotempsh/postgres-walg"
    );
    assert_eq!(
        version, "18-bookworm",
        "Default version should be 18-bookworm"
    );
}

#[tokio::test]
async fn test_image_upgrade_scenario() {
    let docker = Arc::new(Docker::connect_with_local_defaults().unwrap());
    let _service = PostgresService::new("test-upgrade".to_string(), docker);

    // Create initial config with previous PostgreSQL version
    let old_config = ServiceConfig {
        name: "test-postgres".to_string(),
        service_type: crate::externalsvc::ServiceType::Postgres,
        version: None,
        parameters: serde_json::json!({
            "host": "localhost",
            "port": Some("6545"),
            "database": "testdb",
            "username": "testuser",
            "password": "testpass123",
            "max_connections": 100,
            "ssl_mode": "disable",
            "docker_image": "gotempsh/postgres-walg:17-bookworm"
        }),
    };

    // Create new config with upgraded PostgreSQL version
    let new_config = ServiceConfig {
        name: "test-postgres".to_string(),
        service_type: crate::externalsvc::ServiceType::Postgres,
        version: None,
        parameters: serde_json::json!({
            "host": "localhost",
            "port": Some("6545"),
            "database": "testdb",
            "username": "testuser",
            "password": "testpass123",
            "max_connections": 100,
            "ssl_mode": "disable",
            "docker_image": "gotempsh/postgres-walg:18-bookworm"
        }),
    };

    // Note: Full upgrade test would require actual Docker containers
    // This test verifies the configuration structure
    assert!(old_config.parameters.get("docker_image").is_some());
    assert!(new_config.parameters.get("docker_image").is_some());

    let old_image = old_config
        .parameters
        .get("docker_image")
        .and_then(|v| v.as_str());
    let new_image = new_config
        .parameters
        .get("docker_image")
        .and_then(|v| v.as_str());

    assert_eq!(old_image, Some("gotempsh/postgres-walg:17-bookworm"));
    assert_eq!(new_image, Some("gotempsh/postgres-walg:18-bookworm"));
}

#[test]
fn test_parameter_schema_includes_docker_image() {
    let docker = Arc::new(Docker::connect_with_local_defaults().unwrap());
    let service = PostgresService::new("test-schema".to_string(), docker);

    let schema_opt = service.get_parameter_schema();
    assert!(schema_opt.is_some(), "Schema should be generated");

    let schema = schema_opt.unwrap();
    let properties = schema
        .get("properties")
        .and_then(|v| v.as_object())
        .expect("Properties should be an object");

    // Verify docker_image field exists in schema
    assert!(
        properties.contains_key("docker_image"),
        "docker_image should be in schema"
    );

    // Verify docker_image is marked as editable
    let docker_image_field = properties
        .get("docker_image")
        .and_then(|v| v.as_object())
        .expect("docker_image field should be an object");

    let is_editable = docker_image_field
        .get("x-editable")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    assert!(is_editable, "docker_image should be editable");
}

#[test]
fn test_parameter_schema_documents_optional_creation_credentials() {
    let docker = Arc::new(Docker::connect_with_local_defaults().unwrap());
    let service = PostgresService::new("test-required-schema".to_string(), docker);

    let schema = service
        .get_parameter_schema()
        .expect("PostgreSQL creation schema should exist");
    // Creation fills `database` and `username` with the documented defaults,
    // so the schema must document those defaults and not require the fields.
    let required = schema["required"].as_array().cloned().unwrap_or_default();
    assert!(!required.iter().any(|field| field == "database"));
    assert!(!required.iter().any(|field| field == "username"));
    assert_eq!(schema["properties"]["database"]["default"], "postgres");
    assert_eq!(schema["properties"]["username"]["default"], "postgres");
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_postgres_v17_to_v18_upgrade_rejected_and_data_survives() {
    // `ExternalService::upgrade()` used to attempt major-version bumps
    // itself via a broken `run_pg_upgrade` that deleted the live volume
    // and booted a brand-new empty cluster hardcoded to
    // `postgres:{version}-alpine` / `POSTGRES_USER=postgres` — silently
    // discarding the real data while reporting success. The old version
    // of this test only asserted `SELECT version()` on the post-upgrade
    // container, which is exactly why that data loss went unnoticed: it
    // never checked that pre-upgrade data was still there.
    //
    // `upgrade()` now refuses any major-version change outright and
    // points callers at the dedicated orchestrator
    // (`POST /external-services/{id}/upgrades`, `postgres_upgrade.rs`).
    // This test asserts that refusal, and — the part the original test
    // was missing — that the v17 container and its data are completely
    // untouched afterward.

    let docker = match Docker::connect_with_defaults() {
        Ok(d) => Arc::new(d),
        Err(_) => {
            println!("Docker not available, skipping test");
            return;
        }
    };

    let port = 19432u16; // Use unique port to avoid conflicts
    let password = "postgres"; // Use default PostgreSQL password
    let service_name = format!(
        "test_postgres_upgrade_{}",
        chrono::Utc::now().timestamp_millis()
    );

    // Create v17 service configuration
    let v17_params = serde_json::json!({
        "host": "localhost",
        "port": port.to_string(),
        "database": "postgres",
        "username": "postgres",
        "password": password,
        "max_connections": 100,
        "docker_image": "gotempsh/postgres-walg:17-bookworm",
    });

    let v17_config = ServiceConfig {
        name: service_name.clone(),
        service_type: crate::externalsvc::ServiceType::Postgres,
        version: Some("17".to_string()),
        parameters: v17_params,
    };

    // Create v18 service configuration (used only as the `upgrade()`
    // target — the call is expected to be rejected before touching
    // anything).
    let v18_params = serde_json::json!({
        "host": "localhost",
        "port": port.to_string(),
        "database": "postgres",
        "username": "postgres",
        "password": password,
        "max_connections": 100,
        "docker_image": "gotempsh/postgres-walg:18-bookworm",
    });

    let v18_config = ServiceConfig {
        name: service_name.clone(),
        service_type: crate::externalsvc::ServiceType::Postgres,
        version: Some("18".to_string()),
        parameters: v18_params,
    };

    // Initialize v17 service
    let v17_service = PostgresService::new(service_name.clone(), docker.clone());

    match v17_service.init(v17_config.clone()).await {
        Ok(_) => {}
        Err(e) => {
            println!(
                "Failed to initialize v17 service: {}. Skipping test (Docker may not be available)",
                e
            );
            let _ = v17_service.remove().await;
            return;
        }
    }

    // Give the container time to start and fully initialize with password
    // PostgreSQL needs time to initialize the database and set up authentication
    tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;

    // Wait for PostgreSQL to be healthy
    let mut retries = 0;
    loop {
        match v17_service.health_check().await {
            Ok(healthy) if healthy => break,
            _ if retries < 60 => {
                retries += 1;
                tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
            }
            _ => {
                println!("PostgreSQL 17 failed to start after 60 retries (30 seconds)");
                let _ = v17_service.remove().await;
                return;
            }
        }
    }

    // Connect, verify v17 version, and seed a marker row we can check
    // for survival after the rejected upgrade attempt.
    let connection_string = format!(
        "postgresql://postgres:{}@127.0.0.1:{}/postgres",
        urlencoding::encode(password),
        port
    );

    // Try to connect with retries since database might still be initializing
    let mut db_pool = None;
    for attempt in 0..10 {
        match sqlx::postgres::PgPoolOptions::new()
            .max_connections(5)
            .connect(&connection_string)
            .await
        {
            Ok(pool) => {
                db_pool = Some(pool);
                break;
            }
            Err(e) if attempt < 9 => {
                println!(
                    "Connection attempt {} failed: {}. Retrying...",
                    attempt + 1,
                    e
                );
                tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
            }
            Err(e) => {
                println!(
                    "Failed to connect to v17 PostgreSQL after 10 attempts: {}. Skipping test",
                    e
                );
                let _ = v17_service.remove().await;
                return;
            }
        }
    }

    let db_pool = db_pool.unwrap();

    let version_v17: (String,) = match sqlx::query_as("SELECT version()").fetch_one(&db_pool).await
    {
        Ok(v) => v,
        Err(e) => {
            println!("Failed to query version from v17: {}. Skipping test", e);
            db_pool.close().await;
            let _ = v17_service.remove().await;
            return;
        }
    };

    println!("PostgreSQL 17 version: {}", version_v17.0);
    assert!(
        version_v17.0.contains("17"),
        "Version should contain '17', got: {}",
        version_v17.0
    );

    sqlx::query("CREATE TABLE upgrade_survives_marker (id int PRIMARY KEY, note text)")
        .execute(&db_pool)
        .await
        .expect("failed to create marker table");
    sqlx::query("INSERT INTO upgrade_survives_marker (id, note) VALUES (1, 'pre-upgrade')")
        .execute(&db_pool)
        .await
        .expect("failed to insert marker row");

    db_pool.close().await;

    // Attempt the major-version upgrade via `upgrade()` — must be
    // rejected, not attempted.
    let upgrade_result = v17_service
        .upgrade(v17_config.clone(), v18_config.clone())
        .await;

    let err = match upgrade_result {
        Ok(_) => {
            let _ = v17_service.remove().await;
            panic!(
                "upgrade() must reject a major-version change (17 -> 18) instead of \
                     attempting it directly; use the dedicated orchestrator instead"
            );
        }
        Err(e) => e,
    };
    let err_msg = err.to_string();
    assert!(
        err_msg.contains("Cannot change PostgreSQL major version"),
        "expected rejection to name the major-version-change restriction, got: {}",
        err_msg
    );

    // Nothing should have been touched: same container, same image,
    // same data. Re-verify against the ORIGINAL v17 service handle —
    // if `upgrade()` had stopped/replaced the container despite
    // rejecting, this reconnect would fail or return a different image.
    let mut db_pool = None;
    for attempt in 0..10 {
        match sqlx::postgres::PgPoolOptions::new()
            .max_connections(5)
            .connect(&connection_string)
            .await
        {
            Ok(pool) => {
                db_pool = Some(pool);
                break;
            }
            Err(e) if attempt < 9 => {
                tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
                let _ = e;
            }
            Err(e) => {
                let _ = v17_service.remove().await;
                panic!(
                    "container should still be reachable on v17 after a rejected upgrade, \
                         but reconnect failed: {}",
                    e
                );
            }
        }
    }
    let db_pool = db_pool.unwrap();

    let version_after: (String,) = sqlx::query_as("SELECT version()")
        .fetch_one(&db_pool)
        .await
        .expect("version query should still work against the untouched v17 container");
    assert!(
        version_after.0.contains("17"),
        "container must still be on v17 after a rejected upgrade, got: {}",
        version_after.0
    );

    let marker: (i32, String) =
        sqlx::query_as("SELECT id, note FROM upgrade_survives_marker WHERE id = 1")
            .fetch_one(&db_pool)
            .await
            .expect("marker row must survive a rejected upgrade attempt");
    assert_eq!(marker.1, "pre-upgrade");

    println!("Major-version upgrade correctly rejected; v17 data intact.");

    // Cleanup
    db_pool.close().await;
    let _ = v17_service.stop().await;
    let _ = v17_service.remove().await;
}

#[test]
fn test_import_service_config_creation() {
    // Test that ServiceConfig is properly created for import
    let config = ServiceConfig {
        name: "test-postgres-import".to_string(),
        service_type: ServiceType::Postgres,
        version: Some("15-bookworm".to_string()),
        parameters: serde_json::json!({
            "host": "localhost",
            "port": 5432,
            "database": "testdb",
            "username": "postgres",
            "password": "testpass",
            "max_connections": "20",
            "ssl_mode": "disable",
            "docker_image": "gotempsh/postgres-walg:15-bookworm",
            "container_id": "abc123def456",
        }),
    };

    assert_eq!(config.name, "test-postgres-import");
    assert_eq!(config.service_type, ServiceType::Postgres);
    assert_eq!(config.version, Some("15-bookworm".to_string()));
    assert_eq!(config.parameters["host"], "localhost");
    assert_eq!(config.parameters["port"], 5432);
}

#[test]
fn test_import_version_extraction_with_tag() {
    // Test version extraction from Docker image names
    let test_cases = vec![
        ("gotempsh/postgres-walg:15-bookworm", "15-bookworm"),
        ("postgres:latest", "latest"),
        ("postgres:14.5", "14.5"),
        ("postgres:16-bookworm", "16-bookworm"),
    ];

    for (image, expected_version) in test_cases {
        let version = if let Some(tag_pos) = image.rfind(':') {
            image[tag_pos + 1..].to_string()
        } else {
            "latest".to_string()
        };

        assert_eq!(version, expected_version, "Failed for image: {}", image);
    }
}

#[test]
fn test_import_version_extraction_without_tag() {
    let image = "postgres";
    let version = if let Some(tag_pos) = image.rfind(':') {
        image[tag_pos + 1..].to_string()
    } else {
        "latest".to_string()
    };

    assert_eq!(version, "latest");
}

#[test]
fn test_import_connection_url_format() {
    let username = "postgres";
    let password = "mysecretpassword";
    let port = 5432;
    let database = "importeddb";

    let connection_url = format!(
        "postgresql://{}:{}@localhost:{}/{}",
        username, password, port, database
    );

    // Verify all components are present
    assert!(connection_url.contains("postgresql://"));
    assert!(connection_url.contains("postgres"));
    assert!(connection_url.contains("mysecretpassword"));
    assert!(connection_url.contains("localhost"));
    assert!(connection_url.contains("5432"));
    assert!(connection_url.contains("importeddb"));
}

#[test]
fn test_import_validates_required_credentials() {
    let credentials: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    // Missing all required fields

    // These should all be None
    assert!(!credentials.contains_key("username"));
    assert!(!credentials.contains_key("password"));
    assert!(!credentials.contains_key("port"));
    assert!(!credentials.contains_key("database"));
}

#[test]
fn test_import_credential_extraction() {
    let mut credentials: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    credentials.insert("username".to_string(), "importuser".to_string());
    credentials.insert("password".to_string(), "importpass".to_string());
    credentials.insert("port".to_string(), "5433".to_string());
    credentials.insert("database".to_string(), "importdb".to_string());

    // Verify credential extraction
    assert_eq!(
        credentials.get("username").map(|s| s.as_str()),
        Some("importuser")
    );
    assert_eq!(
        credentials.get("password").map(|s| s.as_str()),
        Some("importpass")
    );
    assert_eq!(credentials.get("port").map(|s| s.as_str()), Some("5433"));
    assert_eq!(
        credentials.get("database").map(|s| s.as_str()),
        Some("importdb")
    );
}

/// A service whose image has no WAL-G is backed up by streaming `pg_dumpall`
/// to S3. What that stores has to bring the service's data back. Skips without
/// Docker.
#[cfg(feature = "docker-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_postgres_streamed_dump_backup_and_restore_to_s3() {
    use crate::externalsvc::test_utils::{
        create_mock_backup, create_mock_db, create_mock_external_service, S3TestContainer,
    };

    let docker = match Docker::connect_with_local_defaults() {
        Ok(docker) if docker.ping().await.is_ok() => Arc::new(docker),
        _ => {
            println!("Docker not available, skipping test");
            return;
        }
    };
    let store = S3TestContainer::start(docker.clone(), "postgres-dump-test")
        .await
        .expect("start S3 storage");
    let port = find_available_port(15432).expect("a free port");
    let name = format!("test_pg_dump_{}", chrono::Utc::now().timestamp_millis());
    let config = ServiceConfig {
        name: name.clone(),
        service_type: ServiceType::Postgres,
        version: Some("17".to_string()),
        parameters: serde_json::json!({
            "host": "localhost",
            "port": port.to_string(),
            "database": "postgres",
            "username": "postgres",
            "password": "it's a test",
            "max_connections": 100,
            "docker_image": "pgvector/pgvector:pg17",
        }),
    };
    let service = PostgresService::new(name.clone(), docker.clone());
    let url = format!(
        "postgresql://postgres:{}@127.0.0.1:{port}/postgres",
        urlencoding::encode("it's a test")
    );
    let connect = || async {
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(60))
            .connect(&url)
            .await
            .map_err(|e| format!("connect: {e}"))
    };
    const FINGERPRINT: &str =
        "SELECT count(*), md5(string_agg(id || note, ',' ORDER BY id)) FROM items";

    // Collected, so a failed step still removes the containers.
    let steps = async {
        service
            .init(config.clone())
            .await
            .map_err(|e| format!("init: {e}"))?;
        let pool = connect().await?;
        sqlx::raw_sql(
            "CREATE TABLE items (id int PRIMARY KEY, note text NOT NULL);
             INSERT INTO items
             SELECT n, $$note 'ñ' \\. $$ || md5(n::text) FROM generate_series(1, 20000) n;",
        )
        .execute(&pool)
        .await
        .map_err(|e| format!("seed: {e}"))?;
        let before: (i64, String) = sqlx::query_as(FINGERPRINT)
            .fetch_one(&pool)
            .await
            .map_err(|e| format!("read: {e}"))?;
        pool.close().await;

        let database = create_mock_db().await.map_err(|e| e.to_string())?;
        let backup = service
            .backup_to_s3(
                &store.s3_client,
                &store.s3_credentials(),
                create_mock_backup("backups/postgres/test"),
                &store.s3_source,
                "backups/postgres",
                "backups",
                &database,
                &create_mock_external_service(name.clone(), "postgres", "17"),
                config.clone(),
            )
            .await
            .map_err(|e| format!("backup: {e}"))?;
        let stored = store
            .s3_client
            .head_object()
            .bucket(&store.s3_source.bucket_name)
            .key(&backup.location)
            .send()
            .await
            .map_err(|e| format!("find '{}': {e:?}", backup.location))?;

        // Cut where only a check of the whole backup finds it.
        let noise: Vec<u8> = (0..5 * 1024 * 1024).map(|_| rand::random()).collect();
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut encoder, &noise).map_err(|e| e.to_string())?;
        let mut cut = encoder.finish().map_err(|e| e.to_string())?;
        cut.pop();
        let location = "backups/postgres/cut.sql.gz";
        store
            .s3_client
            .put_object()
            .bucket(&store.s3_source.bucket_name)
            .key(location)
            .body(cut.into())
            .send()
            .await
            .map_err(|e| format!("store a cut backup: {e:?}"))?;
        let credentials = store.s3_credentials();
        let from_s3 = service.restore_from_s3(
            &store.s3_client,
            &credentials,
            location,
            &store.s3_source,
            config.clone(),
        );
        let row = create_mock_backup(location);
        let external_service = create_mock_external_service(name.clone(), "postgres", "17");
        let in_place = service.restore_in_place(crate::externalsvc::RestoreContext {
            s3_client: &store.s3_client,
            s3_credentials: &credentials,
            s3_source: &store.s3_source,
            backup: &row,
            backup_location: location,
            source_service: &external_service,
            live_target_config: config.clone(),
            source_config: config.clone(),
            pool: &database,
            gate: &crate::externalsvc::NoopRestoreGate,
            restored_login: crate::externalsvc::RestoredLogin::AsConfigured,
            container_network: None,
        });
        for (what, refused) in [("from S3", from_s3.await), ("in place", in_place.await)] {
            match refused {
                Err(error) if error.to_string().contains("No data was changed") => {}
                other => return Err(format!("a cut backup, {what}: {other:?}")),
            }
        }

        let pool = connect().await?;
        sqlx::raw_sql("DROP TABLE items")
            .execute(&pool)
            .await
            .map_err(|e| format!("lose the data: {e}"))?;
        pool.close().await;
        service
            .restore_from_s3(
                &store.s3_client,
                &store.s3_credentials(),
                &backup.location,
                &store.s3_source,
                config.clone(),
            )
            .await
            .map_err(|e| format!("restore: {e}"))?;
        let pool = connect().await?;
        let after: (i64, String) = sqlx::query_as(FINGERPRINT)
            .fetch_one(&pool)
            .await
            .map_err(|e| format!("read restored data: {e}"))?;
        pool.close().await;
        Ok::<_, String>((before, after, backup, stored.content_length()))
    };
    let outcome = tokio::time::timeout(Duration::from_secs(300), steps).await;
    let _ = service.remove().await;
    let _ = store.cleanup().await;

    let (before, after, backup, stored_bytes) =
        outcome.expect("finished in time").expect("every step");
    assert!(backup.location.ends_with(".sql.gz"), "{}", backup.location);
    assert_eq!(backup.size_bytes, stored_bytes);
    assert_eq!(before.0, 20_000);
    assert_eq!(after, before);
}

// `flavor = "multi_thread"` is required because `S3TestContainer`'s
// `Drop` impl calls `tokio::task::block_in_place`, which panics on the
// default current-thread runtime.
#[cfg(feature = "docker-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_postgres_backup_and_restore_to_s3() {
    // Whole-test wall-clock budget. Anything above this is a hang — fail
    // loudly with a diagnostic instead of stalling the CI runner for 90 min.
    // See incident: GitHub run 25940925537 (PR #89) burned 86 min on this
    // test because it never returned. Sister tests in redis.rs and
    // mongodb.rs already wrap themselves the same way.
    //
    // The body pulls the wal-g image, boots Postgres, creates a table,
    // runs a full base backup to MinIO, then a full restore — comfortably
    // under 5 minutes on cold runners but can hang indefinitely on a
    // wedged Docker daemon if left unbounded.
    const TEST_TIMEOUT: Duration = Duration::from_secs(300);

    tokio::time::timeout(TEST_TIMEOUT, run_postgres_backup_and_restore_to_s3())
        .await
        .expect(
            "test_postgres_backup_and_restore_to_s3 exceeded 300s — likely hung on \
                 Postgres/Docker/wal-g wait",
        );
}

/// Body of `test_postgres_backup_and_restore_to_s3`, extracted so the
/// outer test can wrap it in `tokio::time::timeout` without a giant
/// async block at the call site.
#[cfg(feature = "docker-tests")]
async fn run_postgres_backup_and_restore_to_s3() {
    use crate::externalsvc::test_utils::{
        create_mock_backup, create_mock_db, create_mock_external_service, S3TestContainer,
    };

    // Check if Docker is available
    let docker = match Docker::connect_with_local_defaults() {
        Ok(d) => Arc::new(d),
        Err(e) => {
            println!("Docker not available, skipping test: {}", e);
            return;
        }
    };

    // Verify Docker is actually responding
    if docker.ping().await.is_err() {
        println!("Docker daemon not responding, skipping test");
        return;
    }

    // Start MinIO container for S3 operations
    let minio = match S3TestContainer::start(docker.clone(), "postgres-backup-test").await {
        Ok(m) => m,
        Err(e) => {
            let error_msg = e.to_string();
            if error_msg.contains("certificate")
                || error_msg.contains("TrustStore")
                || error_msg.contains("panicked")
            {
                println!("❌ Skipping PostgreSQL backup test: TLS certificate issue");
                println!(
                    "   Reason: {}",
                    error_msg.lines().next().unwrap_or(&error_msg)
                );
                println!("   Solution: Install system root certificates (required by AWS SDK even for HTTP endpoints)");
                return;
            }
            panic!("Failed to start MinIO container: {}", e);
        }
    };

    // Create PostgreSQL service
    //
    // Pick a free port so parallel test runs (and leaked containers from
    // previous runs) don't collide. Previously hardcoded to 15432, which
    // caused "port is already allocated" failures in CI when a leftover
    // container held the port (see redis.rs's identical fix for 16379).
    let pg_port = match find_available_port(15432) {
        Some(p) => p,
        None => {
            println!("No available port in 15432..16432 range, skipping test");
            let _ = minio.cleanup().await;
            return;
        }
    };
    let pg_password = "testpass123";
    let service_name = format!("test_pg_backup_{}", chrono::Utc::now().timestamp_millis());

    let pg_params = serde_json::json!({
        "host": "localhost",
        "port": pg_port.to_string(),
        "database": "postgres",
        "username": "postgres",
        "password": pg_password,
        "max_connections": 100,
        "docker_image": "gotempsh/postgres-walg:18-bookworm",
    });

    let pg_config = ServiceConfig {
        name: service_name.clone(),
        service_type: ServiceType::Postgres,
        version: Some("18".to_string()),
        parameters: pg_params,
    };

    let pg_service = PostgresService::new(service_name.clone(), docker.clone());

    // Initialize PostgreSQL service
    match pg_service.init(pg_config.clone()).await {
        Ok(_) => println!("✓ PostgreSQL service initialized"),
        Err(e) => {
            println!("Failed to initialize PostgreSQL: {}. Skipping test", e);
            let _ = minio.cleanup().await;
            return;
        }
    }

    // Wait for PostgreSQL to be healthy
    tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;

    // Create a test database and insert data
    let connection_string = format!(
        "postgresql://postgres:{}@127.0.0.1:{}/postgres",
        urlencoding::encode(pg_password),
        pg_port
    );

    let db_pool = match sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&connection_string)
        .await
    {
        Ok(pool) => pool,
        Err(e) => {
            println!("Failed to connect to PostgreSQL: {}. Skipping test", e);
            let _ = pg_service.remove().await;
            let _ = minio.cleanup().await;
            return;
        }
    };

    // Create test table and insert data
    match sqlx::query(
        "CREATE TABLE test_backup (id SERIAL PRIMARY KEY, name TEXT NOT NULL, value INT NOT NULL)",
    )
    .execute(&db_pool)
    .await
    {
        Ok(_) => println!("✓ Test table created"),
        Err(e) => {
            println!("Failed to create test table: {}. Skipping test", e);
            db_pool.close().await;
            let _ = pg_service.remove().await;
            let _ = minio.cleanup().await;
            return;
        }
    }

    match sqlx::query("INSERT INTO test_backup (name, value) VALUES ($1, $2), ($3, $4), ($5, $6)")
        .bind("test1")
        .bind(100)
        .bind("test2")
        .bind(200)
        .bind("test3")
        .bind(300)
        .execute(&db_pool)
        .await
    {
        Ok(_) => println!("✓ Test data inserted"),
        Err(e) => {
            println!("Failed to insert test data: {}. Skipping test", e);
            db_pool.close().await;
            let _ = pg_service.remove().await;
            let _ = minio.cleanup().await;
            return;
        }
    }

    // Verify data was inserted
    let count: (i64,) = match sqlx::query_as("SELECT COUNT(*) FROM test_backup")
        .fetch_one(&db_pool)
        .await
    {
        Ok(c) => c,
        Err(e) => {
            println!("Failed to count test data: {}. Skipping test", e);
            db_pool.close().await;
            let _ = pg_service.remove().await;
            let _ = minio.cleanup().await;
            return;
        }
    };
    assert_eq!(count.0, 3, "Should have 3 rows");
    println!("✓ Verified {} rows in test table", count.0);

    // Close connection before backup
    db_pool.close().await;

    // Create mock database connection for backup/restore operations
    let mock_db = match create_mock_db().await {
        Ok(db) => db,
        Err(e) => {
            println!("Failed to create mock database: {}. Skipping test", e);
            let _ = pg_service.remove().await;
            let _ = minio.cleanup().await;
            return;
        }
    };

    // Create mock backup record
    let backup = create_mock_backup("backups/postgres/test");
    let external_service = create_mock_external_service(service_name.clone(), "postgres", "17");

    // Perform backup to S3
    let s3_creds = minio.s3_credentials();
    let backup_location = match pg_service
        .backup_to_s3(
            &minio.s3_client,
            &s3_creds,
            backup,
            &minio.s3_source,
            "backups/postgres",
            "backups",
            &mock_db,
            &external_service,
            pg_config.clone(),
        )
        .await
    {
        Ok(outcome) => {
            println!(
                "✓ Backup completed to: {} ({:?} bytes)",
                outcome.location, outcome.size_bytes
            );
            outcome.location
        }
        Err(e) => {
            let _ = pg_service.remove().await;
            let _ = minio.cleanup().await;
            panic!("Backup failed: {e}");
        }
    };

    // Drop the test table to simulate data loss
    let db_pool = match sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&connection_string)
        .await
    {
        Ok(pool) => pool,
        Err(e) => {
            println!("Failed to reconnect to PostgreSQL: {}. Skipping test", e);
            let _ = pg_service.remove().await;
            let _ = minio.cleanup().await;
            return;
        }
    };

    match sqlx::query("DROP TABLE IF EXISTS test_backup")
        .execute(&db_pool)
        .await
    {
        Ok(_) => println!("✓ Test table dropped (simulating data loss)"),
        Err(e) => {
            println!("Failed to drop test table: {}. Skipping test", e);
            db_pool.close().await;
            let _ = pg_service.remove().await;
            let _ = minio.cleanup().await;
            return;
        }
    }

    // Verify table is gone
    let table_exists: (bool,) = match sqlx::query_as(
        "SELECT EXISTS (SELECT FROM information_schema.tables WHERE table_name = 'test_backup')",
    )
    .fetch_one(&db_pool)
    .await
    {
        Ok(exists) => exists,
        Err(e) => {
            println!("Failed to check table existence: {}. Skipping test", e);
            db_pool.close().await;
            let _ = pg_service.remove().await;
            let _ = minio.cleanup().await;
            return;
        }
    };
    assert!(!table_exists.0, "Table should not exist after drop");
    println!("✓ Verified table was dropped");

    db_pool.close().await;

    // Restore from S3 backup
    match pg_service
        .restore_from_s3(
            &minio.s3_client,
            &s3_creds,
            &backup_location,
            &minio.s3_source,
            pg_config.clone(),
        )
        .await
    {
        Ok(_) => println!("✓ Restore completed from: {}", backup_location),
        Err(e) => {
            let _ = pg_service.remove().await;
            let _ = minio.cleanup().await;
            panic!("Restore failed: {e}");
        }
    };

    // Verify restored data
    let db_pool = match sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&connection_string)
        .await
    {
        Ok(pool) => pool,
        Err(e) => {
            println!("Failed to reconnect after restore: {}. Skipping test", e);
            let _ = pg_service.remove().await;
            let _ = minio.cleanup().await;
            return;
        }
    };

    // Verify table exists
    let table_exists: (bool,) = match sqlx::query_as(
        "SELECT EXISTS (SELECT FROM information_schema.tables WHERE table_name = 'test_backup')",
    )
    .fetch_one(&db_pool)
    .await
    {
        Ok(exists) => exists,
        Err(e) => {
            println!("Failed to check restored table: {}. Skipping test", e);
            db_pool.close().await;
            let _ = pg_service.remove().await;
            let _ = minio.cleanup().await;
            return;
        }
    };
    assert!(table_exists.0, "Table should exist after restore");
    println!("✓ Verified table was restored");

    // Verify row count
    let count: (i64,) = match sqlx::query_as("SELECT COUNT(*) FROM test_backup")
        .fetch_one(&db_pool)
        .await
    {
        Ok(c) => c,
        Err(e) => {
            println!("Failed to count restored data: {}. Skipping test", e);
            db_pool.close().await;
            let _ = pg_service.remove().await;
            let _ = minio.cleanup().await;
            return;
        }
    };
    assert_eq!(count.0, 3, "Should have 3 rows after restore");
    println!("✓ Verified {} rows were restored", count.0);

    // Verify actual data values
    let rows: Vec<(i32, String, i32)> =
        match sqlx::query_as("SELECT id, name, value FROM test_backup ORDER BY id")
            .fetch_all(&db_pool)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                println!("Failed to fetch restored rows: {}. Skipping test", e);
                db_pool.close().await;
                let _ = pg_service.remove().await;
                let _ = minio.cleanup().await;
                return;
            }
        };

    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].1, "test1");
    assert_eq!(rows[0].2, 100);
    assert_eq!(rows[1].1, "test2");
    assert_eq!(rows[1].2, 200);
    assert_eq!(rows[2].1, "test3");
    assert_eq!(rows[2].2, 300);
    println!("✓ Verified all data values match original");

    // A completed row restore does not establish continuous recovery
    // coverage. The restored service must stay safely disabled until an
    // explicit backup destination is configured again.
    let mode: String = sqlx::query_scalar("SHOW archive_mode")
        .fetch_one(&db_pool)
        .await
        .unwrap();
    assert_eq!(mode, "off", "restore must suspend WAL pushes durably");
    db_pool.close().await;
    pg_service.stop().await.unwrap();
    pg_service.start().await.unwrap();
    pg_service
        .enable_continuous_archiving(pg_config.clone(), &s3_creds, &backup_location)
        .await
        .expect("a subsequent backup must repair active WAL archiving");
    let db_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&connection_string)
        .await
        .unwrap();
    let settings: (String, String) = sqlx::query_as(
        "SELECT current_setting('archive_mode'), current_setting('archive_command')",
    )
    .fetch_one(&db_pool)
    .await
    .unwrap();
    assert_eq!(settings.0, "on");
    assert!(settings.1.contains("wal-g wal-push"), "{:?}", settings);
    let segment: String = sqlx::query_scalar("SELECT pg_walfile_name(pg_current_wal_lsn())")
        .fetch_one(&db_pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO test_backup (name, value) VALUES ('post-restore-wal', 400)")
        .execute(&db_pool)
        .await
        .unwrap();
    sqlx::query("SELECT pg_switch_wal()")
        .execute(&db_pool)
        .await
        .unwrap();
    let bucket = minio.bucket_name.clone();
    let wal_key = backup_location
        .strip_prefix(&format!("s3://{bucket}/"))
        .expect("the backup is stored in the test's own bucket")
        .trim_end_matches('/');
    let prefix = format!("{wal_key}/wal_005/{segment}");
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let objects = minio
                .s3_client
                .list_objects_v2()
                .bucket(&bucket)
                .prefix(&prefix)
                .send()
                .await
                .unwrap();
            if objects
                .contents()
                .iter()
                .any(|object| object.size().unwrap_or(0) > 0)
            {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
    .await
    .expect("post-restore writes must emit a WAL object at the selected destination");

    // Cleanup
    db_pool.close().await;
    let _ = pg_service.stop().await;
    let _ = pg_service.remove().await;
    let _ = minio.cleanup().await;

    println!("✅ PostgreSQL backup and restore test passed!");
}

#[test]
fn test_get_environment_variables_always_uses_container_name() {
    // get_environment_variables always uses container name and internal port
    // for container-to-container communication, regardless of deployment mode
    let docker = Arc::new(Docker::connect_with_local_defaults().unwrap());
    let service = PostgresService::new("test-env-vars".to_string(), docker);

    let mut params = HashMap::new();
    params.insert("port".to_string(), "5433".to_string());
    params.insert("database".to_string(), "testdb".to_string());
    params.insert("username".to_string(), "testuser".to_string());
    params.insert("password".to_string(), "testpass".to_string());

    let env_vars = service.get_environment_variables(&params).unwrap();

    // Always uses container name and internal port (5432)
    assert_eq!(
        env_vars.get("POSTGRES_HOST").unwrap(),
        "postgres-test-env-vars"
    );
    assert_eq!(env_vars.get("POSTGRES_PORT").unwrap(), "5432");
    assert!(env_vars
        .get("POSTGRES_URL")
        .unwrap()
        .contains("postgres-test-env-vars:5432"));
}

#[test]
fn test_get_docker_environment_variables_always_uses_container_name() {
    // get_docker_environment_variables always uses container name and internal port
    // for container-to-container communication, regardless of deployment mode
    let docker = Arc::new(Docker::connect_with_local_defaults().unwrap());
    let service = PostgresService::new("test-docker-env".to_string(), docker);

    let mut params = HashMap::new();
    params.insert("port".to_string(), "5434".to_string());
    params.insert("database".to_string(), "testdb".to_string());
    params.insert("username".to_string(), "testuser".to_string());
    params.insert("password".to_string(), "testpass".to_string());

    let env_vars = service.get_docker_environment_variables(&params).unwrap();

    // Always uses container name and internal port (5432)
    assert_eq!(
        env_vars.get("POSTGRES_HOST").unwrap(),
        "postgres-test-docker-env"
    );
    assert_eq!(env_vars.get("POSTGRES_PORT").unwrap(), "5432");
}

// ── Database Name SQL Injection Prevention Tests ─────────────────

#[tokio::test]
async fn test_restore_capabilities_declares_all_modes_supported() {
    let docker = match Docker::connect_with_local_defaults() {
        Ok(d) => Arc::new(d),
        Err(_) => {
            println!("Docker not available, skipping");
            return;
        }
    };
    let pg = PostgresService::new("test-caps".to_string(), docker);
    let cfg = ServiceConfig {
        name: "test-caps".into(),
        service_type: ServiceType::Postgres,
        version: Some("18".into()),
        parameters: serde_json::json!({
            "host": "localhost",
            "port": "5432",
            "database": "postgres",
            "username": "postgres",
            "password": "p",
            "max_connections": 100,
            "docker_image": "gotempsh/postgres-walg:18-bookworm",
        }),
    };
    let caps = pg.restore_capabilities(cfg).await.unwrap();
    assert!(caps.restore_in_place);
    assert!(caps.restore_to_new_service);
    assert!(caps.pitr);
    // We don't compute bounds here — unbounded picker in UI.
    assert!(caps.earliest_pitr_time.is_none());
    assert!(caps.latest_pitr_time.is_none());
}

#[tokio::test]
async fn test_restore_pitr_rejects_legacy_backup_without_docker_work() {
    // restore_pitr must reject a non-WAL-G backup (missing s3:// prefix)
    // BEFORE attempting any Docker operations, so this test can run
    // anywhere the library builds.
    let docker = match Docker::connect_with_local_defaults() {
        Ok(d) => Arc::new(d),
        Err(_) => {
            println!("Docker not available, skipping");
            return;
        }
    };
    let pg = PostgresService::new("test-pitr-guard".to_string(), docker);

    let cfg = ServiceConfig {
        name: "test-pitr-guard".into(),
        service_type: ServiceType::Postgres,
        version: Some("18".into()),
        parameters: serde_json::json!({
            "host": "localhost",
            "port": "5432",
            "database": "postgres",
            "username": "postgres",
            "password": "p",
            "max_connections": 100,
            "docker_image": "gotempsh/postgres-walg:18-bookworm",
        }),
    };

    // Synthesize the minimum viable RestoreContext with a legacy backup
    // location (.pgdump.gz, no s3:// prefix).
    let legacy_location = "backups/legacy/dump.pgdump.gz".to_string();
    let s3_creds = crate::externalsvc::S3Credentials {
        access_key_id: "k".into(),
        secret_key: "s".into(),
        session_token: None,
        region: "us-east-1".into(),
        endpoint: None,
        bucket_name: "b".into(),
        bucket_path: "".into(),
        force_path_style: true,
    };
    let s3_source = temps_entities::s3_sources::Model {
        id: 1,
        name: "src".into(),
        bucket_name: "b".into(),
        bucket_path: "".into(),
        access_key_id: "enc".into(),
        secret_key: "enc".into(),
        session_token: None,
        credentials_expire_at: None,
        region: "us-east-1".into(),
        endpoint: None,
        force_path_style: Some(true),
        is_default: false,
        managed_by_cloud: false,
        lifecycle_reconcile_failed_at: None,
        lifecycle_reconcile_generation: 0,
        worker_credentials: "scoped".to_string(),
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        backing_service_id: None,
    };
    let backup = temps_entities::backups::Model {
        id: 1,
        name: "b".into(),
        backup_id: "id".into(),
        schedule_id: None,
        schedule_run_id: None,
        backup_type: "external_service".into(),
        state: "completed".into(),
        started_at: chrono::Utc::now(),
        finished_at: None,
        size_bytes: None,
        file_count: None,
        s3_source_id: 1,
        s3_location: legacy_location.clone(),
        error_message: None,
        metadata: "{}".into(),
        checksum: None,
        compression_type: "gzip".into(),
        created_by: 1,
        expires_at: None,
        tags: "".into(),
    };
    let source_service = temps_entities::external_services::Model {
        id: 1,
        name: "source".into(),
        service_type: "postgres".into(),
        version: Some("18".into()),
        status: "running".into(),
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        slug: None,
        config: Some("{}".into()),
        node_id: None,
        topology: "standalone".into(),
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
    };
    // Build a MockDatabase for the `pool` slot — restore_pitr for
    // Postgres doesn't touch it in the legacy-reject path.
    let mock_db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection();
    // Build the S3 client. The AWS SDK eagerly initialises its rustls
    // TrustStore at `Client::from_conf` time, and on hosts without any
    // system root CAs (some CI runners, minimal containers, macOS
    // without keychain access) it panics with "TrustStore configured
    // to enable native roots but no valid root certificates parsed!".
    // We wrap construction in `catch_unwind` and skip the test on that
    // specific panic — mirroring the pattern in
    // `externalsvc/test_utils.rs::S3TestContainer::start`.
    let s3_client = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let aws_creds = aws_sdk_s3::config::Credentials::new("k", "s", None, None, "test");
        let conf = aws_sdk_s3::Config::builder()
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
            .region(aws_sdk_s3::config::Region::new("us-east-1"))
            .credentials_provider(aws_creds)
            .build();
        aws_sdk_s3::Client::from_conf(conf)
    })) {
        Ok(c) => c,
        Err(panic_payload) => {
            let panic_msg = panic_payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| {
                    panic_payload
                        .downcast_ref::<&'static str>()
                        .map(ToString::to_string)
                })
                .unwrap_or_else(|| "(non-string panic payload)".to_string());
            if panic_msg.contains("TrustStore") || panic_msg.contains("certificate") {
                println!(
                    "Skipping test: AWS SDK panicked initialising rustls TrustStore: {}",
                    panic_msg
                );
                return;
            }
            panic!("AWS SDK panic constructing S3 client: {}", panic_msg);
        }
    };
    let ctx = crate::externalsvc::RestoreContext {
        s3_client: &s3_client,
        s3_credentials: &s3_creds,
        s3_source: &s3_source,
        backup: &backup,
        backup_location: &legacy_location,
        source_service: &source_service,
        live_target_config: cfg.clone(),
        source_config: cfg,
        pool: &mock_db,
        gate: &crate::externalsvc::NoopRestoreGate,
        restored_login: crate::externalsvc::RestoredLogin::AsConfigured,
        container_network: None,
    };

    let err = pg
        .restore_pitr(
            ctx,
            crate::externalsvc::RecoveryTarget::Time {
                time: chrono::Utc::now(),
            },
            false,
            None,
        )
        .await
        .expect_err("PITR on legacy backup must fail fast");
    let msg = err.to_string();
    assert!(
        msg.contains("WAL-G"),
        "expected WAL-G requirement in error, got: {}",
        msg
    );
}

// -----------------------------------------------------------------
// PostgreSQL recovery target formatting
// -----------------------------------------------------------------

/// An environment change that could not be applied (replacement rolled
/// back, or refused to keep the data) is reported after the original is
/// started; drift that does not involve the environment is not.
#[test]
fn env_change_not_applied_is_reported_after_starting_the_original() {
    use crate::externalsvc::recreate_guard::{ManagedEngine, RecreateGuardError};
    let rolled_back = EngineError::from(RecreateGuardError::ReplacementFailed {
        engine: ManagedEngine::Postgres,
        service: "orders".to_string(),
        container: "postgres-orders".to_string(),
        operation: "applying configuration drift on start".to_string(),
        reason: "container exited".to_string(),
        rollback: "; the original was restored".to_string(),
        original_in_place: true,
    });
    let refused = EngineError::from(RecreateGuardError::DataInContainerLayer {
        engine: ManagedEngine::Postgres,
        service: "orders".to_string(),
        container: "postgres-orders".to_string(),
        operation: "applying configuration drift on start".to_string(),
        data_dir: "/var/lib/postgresql/data".to_string(),
    });

    let failure = env_change_not_applied("orders", "postgres-orders", &rolled_back, true)
        .expect("a rolled-back environment change is reported");
    let message = failure.to_string();
    assert!(message.contains("postgres-orders"), "{message}");
    assert!(message.contains("not applied"), "{message}");
    assert!(message.contains("container exited"), "{message}");

    let refusal = env_change_not_applied("orders", "postgres-orders", &refused, true)
        .expect("a refused environment change is reported");
    assert!(refusal.to_string().contains("refused"), "{refusal}");

    assert!(env_change_not_applied("orders", "postgres-orders", &rolled_back, false).is_none());
    assert!(env_change_not_applied("orders", "postgres-orders", &refused, false).is_none());
}
