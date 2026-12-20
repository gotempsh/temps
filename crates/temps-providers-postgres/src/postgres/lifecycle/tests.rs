// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
#[cfg(feature = "docker-tests")]
use crate::externalsvc::port_util::find_available_port;
use crate::externalsvc::port_util::find_available_port_async;
use crate::externalsvc::{ExternalService, ServiceConfig, ServiceType};
#[cfg(feature = "docker-tests")]
use bollard::query_parameters::InspectContainerOptions;
use bollard::query_parameters::StopContainerOptions;
use bollard::Docker;
use std::sync::Arc;
#[cfg(feature = "docker-tests")]
use std::time::Duration;

/// The reported bug (#2454) on PostgreSQL: editing a managed service's
/// `port` was stored but never applied, so the stored port and the
/// container's binding disagreed and the service was reported `down`
/// (`postgres connect to localhost:<new port> failed`). The engine now reads
/// the drift the same way it reads an image change.
#[test]
fn an_edited_port_reads_as_drift_on_the_port_postgres_publishes() {
    let bound_to_5433 = bollard::models::HostConfig {
        port_bindings: Some(crate::utils::local_port_binding(
            POSTGRES_CONTAINER_PORT,
            "5433",
        )),
        ..Default::default()
    };

    let drift = crate::externalsvc::port_util::host_port_drift(
        Some(&bound_to_5433),
        &[(POSTGRES_CONTAINER_PORT, "5599")],
    )
    .expect("the container is bound to 5433 while the service now says 5599");
    assert!(drift.contains("5433") && drift.contains("5599"), "{drift}");

    assert_eq!(
        crate::externalsvc::port_util::host_port_drift(
            Some(&bound_to_5433),
            &[(POSTGRES_CONTAINER_PORT, "5433")]
        ),
        None,
        "the port that is already applied must not replace the container"
    );
}

/// Applying an edited port recreates the container, and the recreate must
/// keep the data: the replacement mounts the service's own volume at the
/// same place, so the shared guard finds the data directory on it. A port
/// change does not touch either, which is why it is safe to apply.
#[test]
fn recreating_for_an_edited_port_keeps_the_data_volume() {
    use crate::externalsvc::recreate_guard::{
        check_storage, ContainerSnapshot, ManagedEngine, ObservedMount, StorageKind,
    };

    let service = PostgresService::new(
        "orders".to_string(),
        Arc::new(
            Docker::connect_with_http("http://127.0.0.1:1", 1, bollard::API_DEFAULT_VERSION)
                .expect("docker client value"),
        ),
    );
    let volume = postgres_volume_names("orders")[0].clone();
    let image = "gotempsh/postgres-walg:18-bookworm";
    let data_dir = PostgresService::get_pgdata_path(image).expect("the image's PGDATA");
    let original = ContainerSnapshot {
        id: "oldcontainerid".to_string(),
        name: "postgres-orders".to_string(),
        image: image.to_string(),
        env: vec![format!("PGDATA={data_dir}")],
        cmd: Vec::new(),
        mounts: vec![ObservedMount {
            kind: StorageKind::NamedVolume,
            source: volume.clone(),
            destination: "/var/lib/postgresql".to_string(),
        }],
        running: true,
        restart_policy: None,
    };

    // The replacement the engine would build for the same service with only
    // its port edited.
    let mut config = port_test_config(image, "5599");
    let replacement = service
        .replacement_storage(&config)
        .expect("the replacement storage of a managed service");

    let matched = check_storage(
        ManagedEngine::Postgres,
        "orders",
        "applying its edited host port",
        &original,
        &replacement,
    )
    .expect("the replacement carries the data over");
    assert_eq!(matched.volume, volume, "the same data volume is mounted");
    assert_eq!(matched.data_dir, data_dir);

    // And the port is the only thing that differs: the storage the engine
    // plans does not depend on it.
    config.port = "5433".to_string();
    assert_eq!(
        service
            .replacement_storage(&config)
            .expect("the replacement storage of a managed service"),
        replacement,
        "editing the port changes nothing about where the data lives"
    );
}

fn port_test_config(image: &str, port: &str) -> PostgresConfig {
    PostgresConfig {
        host: "localhost".to_string(),
        port: port.to_string(),
        database: "postgres".to_string(),
        username: "postgres".to_string(),
        password: "a-password".to_string(),
        max_connections: 100,
        ssl_mode: None,
        docker_image: image.to_string(),
        container_name: None,
        server_tls_mode: None,
        server_tls_material: None,
        env_overrides: std::collections::BTreeMap::new(),
    }
}

#[test]
fn a_long_accented_name_is_cut_on_a_character_boundary() {
    let name = format!("{}é-staging", "a".repeat(62));
    let normalized = PostgresService::normalize_database_name(&name);
    assert_eq!(normalized, "a".repeat(62));
    assert!(normalized.len() <= 63);
    // Names that already fit are unchanged, and ASCII still cuts at 63.
    assert_eq!(
        PostgresService::normalize_database_name("Shop-Prod"),
        "shop_prod"
    );
    assert_eq!(
        PostgresService::normalize_database_name(&"b".repeat(80)),
        "b".repeat(63)
    );
    assert_eq!(
        PostgresService::normalize_database_name("7days"),
        "db_7days"
    );
    assert_eq!(PostgresService::normalize_database_name(""), "");
}

#[test]
fn imported_restore_clone_uses_only_its_new_managed_container() {
    let source = PostgresConfig {
        host: "localhost".to_string(),
        port: "5432".to_string(),
        database: "app".to_string(),
        username: "app".to_string(),
        password: "test-password".to_string(),
        max_connections: 42,
        ssl_mode: Some("disable".to_string()),
        docker_image: "gotempsh/postgres-walg:18-bookworm".to_string(),
        container_name: Some("operator-owned-imported-workload".to_string()),
        server_tls_mode: Default::default(),
        server_tls_material: None,
        env_overrides: std::collections::BTreeMap::new(),
    };
    let clone = source.clone().for_managed_clone();
    let service = PostgresService::new(
        "new-managed".to_string(),
        Arc::new(
            Docker::connect_with_http("http://127.0.0.1:1", 1, bollard::API_DEFAULT_VERSION)
                .unwrap(),
        ),
    );
    assert_eq!(
        service.get_live_container_name(&source),
        "operator-owned-imported-workload"
    );
    assert_eq!(
        service.get_live_container_name(&clone),
        "postgres-new-managed"
    );
    assert_eq!(
        source.container_name.as_deref(),
        Some("operator-owned-imported-workload")
    );
    assert_eq!(clone.password, source.password);
    assert_eq!(clone.max_connections, source.max_connections);
    assert_eq!(clone.database, source.database);
    assert!(serde_json::to_value(clone)
        .unwrap()
        .get("container_name")
        .is_none());
}

#[test]
fn healthcheck_cmd_pins_database_when_it_differs_from_username() {
    let cmd = postgres_healthcheck_cmd("appuser", "appdb");
    assert_eq!(
        cmd,
        "exec pg_isready -h 127.0.0.1 -p 5432 -U 'appuser' -d 'appdb'"
    );
}

#[test]
fn healthcheck_cmd_escapes_single_quotes_in_username_and_database() {
    let cmd = postgres_healthcheck_cmd("a'user", "a'db");
    assert_eq!(
        cmd,
        "exec pg_isready -h 127.0.0.1 -p 5432 -U 'a'\\''user' -d 'a'\\''db'"
    );
}

#[test]
fn host_config_without_init_is_reported_as_missing_init() {
    // Created before the init process was required: Docker reports
    // `Init: null`.
    assert!(host_config_missing_init(
        &bollard::models::HostConfig::default()
    ));
    assert!(host_config_missing_init(&bollard::models::HostConfig {
        init: Some(false),
        ..Default::default()
    }));
}

#[test]
fn host_config_with_init_is_not_reported_as_missing_init() {
    assert!(!host_config_missing_init(&bollard::models::HostConfig {
        init: POSTGRES_CONTAINER_INIT,
        ..Default::default()
    }));
}

/// pgvector needs no preload library, but the WAL-G TimescaleDB variant is
/// still a TimescaleDB image and must keep `timescaledb` preloaded —
/// dropping it silently disables hypertable background workers.
#[test]
fn shared_preload_libraries_cover_new_allowlisted_images() {
    assert_eq!(
        PostgresService::shared_preload_libraries_for_image("pgvector/pgvector:pg18"),
        "pg_stat_statements"
    );
    assert_eq!(
        PostgresService::shared_preload_libraries_for_image("gotempsh/pgvector-walg:pg18"),
        "pg_stat_statements"
    );
    assert_eq!(
        PostgresService::shared_preload_libraries_for_image("gotempsh/timescaledb-walg:pg18"),
        "timescaledb,pg_stat_statements"
    );
}

/// PGDATA is derived from the image tag, so every allowlisted image must
/// yield a parseable major version — otherwise the container is created
/// with a broken data directory path.
#[test]
fn every_allowlisted_image_yields_a_pgdata_path() {
    for image in ALLOWED_POSTGRES_DOCKER_IMAGES {
        let version = PostgresService::extract_postgres_version(image)
            .unwrap_or_else(|e| panic!("no version for allowlisted image {image}: {e}"));
        assert!(
            (15..=18).contains(&version),
            "unexpected major version {version} for {image}"
        );
    }
}

/// Regression test for a bug where `init()` persisted the *requested*
/// host port even when `create_container`'s retry-on-conflict logic
/// bound the container to a *different* port. Reported symptom: the
/// service's stored config (and DB-persisted connection info) showed
/// port 5441, but `docker ps` showed the container published on 5446 —
/// any client using the stored port couldn't connect.
///
/// Reproduced deterministically by pre-occupying the requested port with
/// a plain `TcpListener` before calling `init()`, forcing Docker's own
/// bind to fail with "port is already allocated" and triggering the
/// exact retry path that used to lose track of the real port.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_init_persists_actual_port_after_conflict_retry() {
    let docker = match Docker::connect_with_local_defaults() {
        Ok(d) => d,
        Err(_) => {
            println!("Docker not available, skipping");
            return;
        }
    };
    if docker.ping().await.is_err() {
        println!("Docker not available, skipping");
        return;
    }

    let requested_port = find_available_port(5432).expect("an OS-bindable port should exist");

    // Hold the port so Docker's own bind fails with "port is already
    // allocated" — the exact race `create_container`'s retry handles.
    let _blocker = std::net::TcpListener::bind(("0.0.0.0", requested_port))
        .expect("failed to occupy the port for the test");

    let docker = Arc::new(docker);
    let service = PostgresService::new("test-port-conflict-retry".to_string(), docker);

    let config = ServiceConfig {
        name: "test-postgres-conflict".to_string(),
        service_type: crate::externalsvc::ServiceType::Postgres,
        version: None,
        parameters: serde_json::json!({
            "host": "localhost",
            "port": requested_port.to_string(),
            "database": "testdb",
            "username": "testuser",
            "password": "testpass123",
            "max_connections": 100,
            "ssl_mode": "disable",
            "docker_image": "gotempsh/postgres-walg:18-bookworm"
        }),
    };

    let inferred_params = service
        .init(config)
        .await
        .expect("init should succeed by retrying on a fresh port");

    let persisted_port: u16 = inferred_params
        .get("port")
        .expect("port should be present in inferred params")
        .parse()
        .expect("port should be numeric");

    assert_ne!(
        persisted_port, requested_port,
        "persisted port must differ from the occupied port that forced a retry"
    );

    // The in-memory config used by start()/health checks must agree too.
    let cached_port: u16 = service
        .config
        .read()
        .await
        .as_ref()
        .expect("config should be set after init")
        .port
        .parse()
        .expect("cached port should be numeric");
    assert_eq!(
        cached_port, persisted_port,
        "cached config port must match what was persisted"
    );

    // And it must match the port the container is actually bound to.
    let container_name = service.get_container_name();
    let inspect = service
        .docker
        .inspect_container(
            &container_name,
            None::<bollard::query_parameters::InspectContainerOptions>,
        )
        .await
        .expect("container should exist");
    let bound_ports: Vec<u16> = inspect
        .network_settings
        .and_then(|ns| ns.ports)
        .into_iter()
        .flatten()
        .filter_map(|(_, bindings)| bindings)
        .flatten()
        .filter_map(|b| b.host_port.and_then(|p| p.parse().ok()))
        .collect();
    assert!(
        bound_ports.contains(&persisted_port),
        "container's actual bound ports {:?} should include the persisted port {}",
        bound_ports,
        persisted_port
    );

    let _ = service.cleanup().await;
}

/// Regression test for a standalone service that reset every client
/// connection every few minutes. The postmaster ran as PID 1, so any
/// process orphaned inside the container was reparented to it; when one
/// exited with code 2 PostgreSQL 18 logged `untracked child process ...
/// exited with exit code 2` and ran crash recovery. The usual source was
/// the healthcheck itself: Docker kills only the `sh -c` wrapper of a
/// probe that exceeds its timeout, leaving `pg_isready` behind.
///
/// Covers both halves: a new container gets an init process that absorbs
/// such an orphan, and `start()` recreates a container that predates it.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_orphaned_process_does_not_crash_restart_postgres() {
    use futures::StreamExt;

    let docker = match Docker::connect_with_local_defaults() {
        Ok(d) => d,
        Err(_) => {
            println!("Docker not available, skipping");
            return;
        }
    };
    if docker.ping().await.is_err() {
        println!("Docker not available, skipping");
        return;
    }

    let port = find_available_port(5432).expect("an OS-bindable port should exist");
    let docker = Arc::new(docker);
    let service = PostgresService::new("test-orphan-reaping".to_string(), docker.clone());
    let config = ServiceConfig {
        name: "test-postgres-orphan".to_string(),
        service_type: crate::externalsvc::ServiceType::Postgres,
        version: None,
        parameters: serde_json::json!({
            "host": "localhost",
            "port": port.to_string(),
            "database": "testdb",
            "username": "testuser",
            "password": "testpass123",
            "max_connections": 100,
            "ssl_mode": "disable",
            "docker_image": "gotempsh/postgres-walg:18-bookworm"
        }),
    };
    service.init(config).await.expect("init should succeed");
    let container_name = service.get_container_name();

    let inspect = docker
        .inspect_container(&container_name, None::<InspectContainerOptions>)
        .await
        .expect("container should exist");
    assert!(
        inspect
            .host_config
            .as_ref()
            .is_some_and(|host_config| !host_config_missing_init(host_config)),
        "a new PostgreSQL container must run under an init process"
    );
    let healthcheck = inspect
        .config
        .and_then(|c| c.healthcheck)
        .and_then(|h| h.test)
        .unwrap_or_default();
    assert_eq!(
        healthcheck.last().map(String::as_str),
        Some("exec pg_isready -h 127.0.0.1 -p 5432 -U 'testuser' -d 'testdb'")
    );

    // The exec'd shell returns at once; its child outlives it and then
    // exits with the code that made the postmaster treat it as a crash.
    let exec = docker
        .create_exec(
            &container_name,
            bollard::exec::CreateExecOptions {
                cmd: Some(vec!["sh", "-c", "(sleep 1; exit 2) >/dev/null 2>&1 &"]),
                ..Default::default()
            },
        )
        .await
        .expect("exec should be created");
    docker
        .start_exec(&exec.id, None::<bollard::exec::StartExecOptions>)
        .await
        .expect("exec should start");
    tokio::time::sleep(Duration::from_secs(4)).await;

    let mut logs = String::new();
    let mut stream = docker.logs(
        &container_name,
        Some(bollard::query_parameters::LogsOptions {
            stdout: true,
            stderr: true,
            ..Default::default()
        }),
    );
    while let Some(Ok(chunk)) = stream.next().await {
        logs.push_str(&chunk.to_string());
    }
    assert!(
        !logs.contains("untracked child process")
            && !logs.contains("terminating any other active server processes"),
        "an orphaned process must be reaped by init, not by the postmaster:\n{logs}"
    );

    // Swap in a container shaped like one created before the init
    // process was required, then let `start()` reconcile it.
    docker
        .remove_container(
            &container_name,
            Some(bollard::query_parameters::RemoveContainerOptions {
                force: true,
                ..Default::default()
            }),
        )
        .await
        .expect("container should be removable");
    docker
        .create_container(
            Some(
                bollard::query_parameters::CreateContainerOptionsBuilder::new()
                    .name(&container_name)
                    .build(),
            ),
            bollard::models::ContainerCreateBody {
                image: Some("gotempsh/postgres-walg:18-bookworm".to_string()),
                cmd: Some(vec![
                    "postgres".to_string(),
                    "-c".to_string(),
                    "archive_mode=off".to_string(),
                    "-c".to_string(),
                    format!(
                        "shared_preload_libraries={}",
                        PostgresService::shared_preload_libraries_for_image(
                            "gotempsh/postgres-walg:18-bookworm"
                        )
                    ),
                ]),
                // Same data volume and PGDATA as the real container: the
                // recreate guard refuses to replace a container whose
                // data lives anywhere else (e.g. an anonymous volume),
                // and then `start()` would keep it as it is.
                env: Some(vec![format!(
                    "PGDATA={}",
                    PostgresService::get_pgdata_path("gotempsh/postgres-walg:18-bookworm")
                        .expect("PGDATA path for the test image")
                )]),
                host_config: Some(bollard::models::HostConfig {
                    mounts: Some(vec![bollard::models::Mount {
                        target: Some("/var/lib/postgresql".to_string()),
                        source: Some(format!("{container_name}_data")),
                        typ: Some(bollard::models::MountType::VOLUME),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .expect("legacy-shaped container should be created");

    service.start().await.expect("start should reconcile");

    let inspect = docker
        .inspect_container(&container_name, None::<InspectContainerOptions>)
        .await
        .expect("container should exist after reconcile");
    assert!(
        inspect
            .host_config
            .as_ref()
            .is_some_and(|host_config| !host_config_missing_init(host_config)),
        "start() must recreate a container that was created without an init process"
    );

    // `cleanup()` is a no-op, so remove what this test created.
    let _ = docker
        .remove_container(
            &container_name,
            Some(bollard::query_parameters::RemoveContainerOptions {
                force: true,
                v: true,
                ..Default::default()
            }),
        )
        .await;
    let _ = docker
        .remove_volume(
            &format!("{container_name}_data"),
            None::<bollard::query_parameters::RemoveVolumeOptions>,
        )
        .await;
}

#[test]
fn test_extract_postgres_version() {
    // Test various PostgreSQL image formats
    let test_cases = vec![
        ("gotempsh/postgres-walg:16-bookworm", 16),
        ("gotempsh/postgres-walg:18-bookworm", 18),
        ("postgres:16.0-alpine", 16),
        ("postgres:17.2-alpine", 17),
        ("timescale/timescaledb-ha:pg16", 16),
        ("timescale/timescaledb-ha:pg18", 18),
        ("postgres:15", 15),
        ("postgres:14.5", 14),
    ];

    for (image, expected_version) in test_cases {
        let result = PostgresService::extract_postgres_version(image);
        assert!(
            result.is_ok(),
            "Failed to extract version from image: {}",
            image
        );
        assert_eq!(
            result.unwrap(),
            expected_version,
            "Image {} should extract version {}",
            image,
            expected_version
        );
    }
}

#[test]
fn test_version_extraction_invalid_formats() {
    // Test invalid image formats
    let invalid_cases = vec![
        "postgres",            // No tag
        "postgres:latest",     // Non-numeric version
        "postgres:abc-alpine", // Non-numeric version
        "postgres:alpha",      // Non-numeric version
    ];

    for image in invalid_cases {
        let result = PostgresService::extract_postgres_version(image);
        assert!(
            result.is_err(),
            "Image {} should fail to extract version",
            image
        );
    }
}

#[test]
fn test_upgrade_version_check() {
    // Test that downgrade is prevented
    let old_config = PostgresInputConfig {
        host: "localhost".to_string(),
        port: Some("5432".to_string()),
        database: "testdb".to_string(),
        username: "testuser".to_string(),
        password: Some("testpass".to_string()),
        max_connections: 100,
        ssl_mode: Some("disable".to_string()),
        docker_image: Some("gotempsh/postgres-walg:18-bookworm".to_string()),
        container_name: None,
        server_tls_mode: Default::default(),
        server_tls_material: None,
        env: None,
    };

    let downgrade_config = PostgresInputConfig {
        host: "localhost".to_string(),
        port: Some("5432".to_string()),
        database: "testdb".to_string(),
        username: "testuser".to_string(),
        password: Some("testpass".to_string()),
        max_connections: 100,
        ssl_mode: Some("disable".to_string()),
        docker_image: Some("gotempsh/postgres-walg:17-bookworm".to_string()),
        container_name: None,
        server_tls_mode: Default::default(),
        server_tls_material: None,
        env: None,
    };

    let old_version =
        PostgresService::extract_postgres_version(&old_config.docker_image.clone().unwrap())
            .unwrap();
    let downgrade_version =
        PostgresService::extract_postgres_version(&downgrade_config.docker_image.clone().unwrap())
            .unwrap();

    // Verify that downgrade is detected (old >= new means no upgrade)
    assert!(
        old_version >= downgrade_version,
        "Downgrade should be detected: {} >= {}",
        old_version,
        downgrade_version
    );
}

#[test]
fn test_postgres_v17_to_v18_upgrade_config() {
    // Test the configuration for upgrading from PostgreSQL 17 to 18
    let v17_config = PostgresInputConfig {
        host: "localhost".to_string(),
        port: Some("5432".to_string()),
        database: "mydb".to_string(),
        username: "postgres".to_string(),
        password: Some("mysecretpass".to_string()),
        max_connections: 100,
        ssl_mode: Some("disable".to_string()),
        docker_image: Some("gotempsh/postgres-walg:17-bookworm".to_string()),
        container_name: None,
        server_tls_mode: Default::default(),
        server_tls_material: None,
        env: None,
    };

    let v18_config = PostgresInputConfig {
        host: "localhost".to_string(),
        port: Some("5432".to_string()),
        database: "mydb".to_string(),
        username: "postgres".to_string(),
        password: Some("mysecretpass".to_string()),
        max_connections: 100,
        ssl_mode: Some("disable".to_string()),
        docker_image: Some("gotempsh/postgres-walg:18-bookworm".to_string()),
        container_name: None,
        server_tls_mode: Default::default(),
        server_tls_material: None,
        env: None,
    };

    // Convert to runtime configs
    let v17_runtime: PostgresConfig = v17_config.into();
    let v18_runtime: PostgresConfig = v18_config.into();

    // Verify both configs are valid
    assert_eq!(
        v17_runtime.docker_image,
        "gotempsh/postgres-walg:17-bookworm"
    );
    assert_eq!(
        v18_runtime.docker_image,
        "gotempsh/postgres-walg:18-bookworm"
    );

    // Verify other parameters are preserved
    assert_eq!(v17_runtime.database, v18_runtime.database);
    assert_eq!(v17_runtime.username, v18_runtime.username);
    assert_eq!(v17_runtime.password, v18_runtime.password);
    assert_eq!(v17_runtime.max_connections, v18_runtime.max_connections);

    // Extract versions
    let v17_version = PostgresService::extract_postgres_version(&v17_runtime.docker_image)
        .expect("Should extract v17");
    let v18_version = PostgresService::extract_postgres_version(&v18_runtime.docker_image)
        .expect("Should extract v18");

    // Verify upgrade path is valid
    assert_eq!(v17_version, 17);
    assert_eq!(v18_version, 18);
    assert!(v18_version > v17_version, "v18 should be greater than v17");
}

#[test]
fn test_get_effective_address_baremetal_mode() {
    let docker = Arc::new(Docker::connect_with_local_defaults().unwrap());
    let service = PostgresService::new("test-effective-addr".to_string(), docker);

    let config = ServiceConfig {
        name: "test-postgres".to_string(),
        service_type: crate::externalsvc::ServiceType::Postgres,
        version: None,
        parameters: serde_json::json!({
            "host": "localhost",
            "port": "5432",
            "database": "testdb",
            "username": "postgres",
            "password": "testpass",
            "max_connections": 100,
        }),
    };

    let (host, port) = service
        .get_effective_address_for_environment(config, temps_core::ExecutionEnvironment::Host)
        .unwrap();

    // In baremetal mode, should return localhost with exposed port
    assert_eq!(host, "localhost");
    assert_eq!(port, "5432");
}

#[test]
fn test_get_effective_address_docker_mode() {
    let docker = Arc::new(Docker::connect_with_local_defaults().unwrap());
    let service = PostgresService::new("test-effective-addr-docker".to_string(), docker);

    let config = ServiceConfig {
        name: "test-postgres".to_string(),
        service_type: crate::externalsvc::ServiceType::Postgres,
        version: None,
        parameters: serde_json::json!({
            "host": "localhost",
            "port": "5432",
            "database": "testdb",
            "username": "postgres",
            "password": "testpass",
            "max_connections": 100,
        }),
    };

    let (host, port) = service
        .get_effective_address_for_environment(config, temps_core::ExecutionEnvironment::Docker)
        .unwrap();

    // In Docker mode, should return container name with internal port
    assert_eq!(host, "postgres-test-effective-addr-docker");
    assert_eq!(port, "5432"); // Internal port
}

#[test]
fn test_get_effective_address_docker_mode_uses_imported_container_name() {
    let docker = Arc::new(Docker::connect_with_local_defaults().unwrap());
    let service = PostgresService::new("imported-svc".to_string(), docker);

    let config = ServiceConfig {
        name: "imported-svc".to_string(),
        service_type: crate::externalsvc::ServiceType::Postgres,
        version: None,
        parameters: serde_json::json!({
            "host": "localhost",
            "port": "5432",
            "database": "testdb",
            "username": "postgres",
            "password": "testpass",
            "max_connections": 100,
            "container_name": "legacy-postgres",
        }),
    };

    let (host, port) = service
        .get_effective_address_for_environment(config, temps_core::ExecutionEnvironment::Docker)
        .unwrap();
    // The imported container name wins over the derived `postgres-{name}`.
    assert_eq!(host, "legacy-postgres");
    assert_eq!(port, "5432");
}

#[tokio::test]
async fn identical_image_upgrade_rejected_before_contacting_docker() {
    // An unreachable daemon makes any pull or lifecycle mutation fail;
    // the typed rejection must precede all of them.
    let docker = Arc::new(
        Docker::connect_with_http("http://127.0.0.1:1", 1, bollard::API_DEFAULT_VERSION).unwrap(),
    );
    let service = PostgresService::new("same-image-test".to_string(), docker);
    let config = ServiceConfig {
        name: "same-image-test".to_string(),
        service_type: ServiceType::Postgres,
        version: None,
        parameters: serde_json::json!({
            "docker_image": "gotempsh/postgres-walg:18-bookworm",
            "database": "app",
            "username": "app",
            "password": "test-password",
            "port": "5432",
        }),
    };
    let error = service.upgrade(config.clone(), config).await.unwrap_err();
    assert!(
        matches!(
            &error,
            EngineError::UpgradeRejected(PostgresUpgradeRejected::AlreadySelected { image })
                if image == "gotempsh/postgres-walg:18-bookworm"
        ),
        "{error}"
    );
    assert!(error.to_string().contains("already uses the selected"));
}

#[test]
fn postgres_upgrade_rejected_stays_typed_in_the_engine_error() {
    // `ExternalServiceManager::upgrade_service` matches this variant to answer
    // HTTP 400; if it stopped being typed the response would degrade to 500.
    let mv = EngineError::from(PostgresUpgradeRejected::MajorVersionChange { from: 17, to: 18 });
    assert!(matches!(
        &mv,
        EngineError::UpgradeRejected(PostgresUpgradeRejected::MajorVersionChange {
            from: 17,
            to: 18
        })
    ));
    assert!(mv
        .to_string()
        .contains("Cannot change PostgreSQL major version"));

    let dg = EngineError::from(PostgresUpgradeRejected::Downgrade { from: 18, to: 17 });
    assert!(matches!(
        &dg,
        EngineError::UpgradeRejected(PostgresUpgradeRejected::Downgrade { .. })
    ));
    assert!(dg.to_string().contains("Cannot downgrade PostgreSQL"));
}

#[test]
fn test_validate_database_name_valid_names() {
    assert!(PostgresService::validate_database_name("mydb").is_ok());
    assert!(PostgresService::validate_database_name("project_1_production").is_ok());
    assert!(PostgresService::validate_database_name("db_test_env").is_ok());
    assert!(PostgresService::validate_database_name("a").is_ok());
    assert!(PostgresService::validate_database_name("_private").is_ok());
}

#[test]
fn test_validate_database_name_rejects_empty() {
    assert!(PostgresService::validate_database_name("").is_err());
}

#[test]
fn test_validate_database_name_rejects_sql_injection_single_quote() {
    // Classic SQL injection: ' OR 1=1 --
    assert!(PostgresService::validate_database_name("test'; DROP TABLE users--").is_err());
}

#[test]
fn test_validate_database_name_rejects_sql_injection_semicolon() {
    assert!(PostgresService::validate_database_name("mydb; DROP DATABASE production").is_err());
}

#[test]
fn test_validate_database_name_rejects_spaces() {
    assert!(PostgresService::validate_database_name("my database").is_err());
}

#[test]
fn test_validate_database_name_rejects_special_chars() {
    assert!(PostgresService::validate_database_name("db-name").is_err());
    assert!(PostgresService::validate_database_name("db.name").is_err());
    assert!(PostgresService::validate_database_name("db/name").is_err());
    assert!(PostgresService::validate_database_name("db\\name").is_err());
    assert!(PostgresService::validate_database_name("db\"name").is_err());
    assert!(PostgresService::validate_database_name("db`name").is_err());
}

#[test]
fn test_validate_database_name_rejects_uppercase() {
    // Uppercase is rejected to enforce consistency (normalize_database_name lowercases)
    assert!(PostgresService::validate_database_name("MyDatabase").is_err());
}

#[test]
fn test_validate_database_name_rejects_leading_digit() {
    assert!(PostgresService::validate_database_name("1database").is_err());
    assert!(PostgresService::validate_database_name("123").is_err());
}

#[test]
fn test_validate_database_name_rejects_too_long() {
    let long_name = "a".repeat(64);
    assert!(PostgresService::validate_database_name(&long_name).is_err());
}

#[test]
fn test_validate_database_name_accepts_max_length() {
    let max_name = "a".repeat(63);
    assert!(PostgresService::validate_database_name(&max_name).is_ok());
}

#[test]
fn test_normalize_then_validate_is_always_safe() {
    // Any input passed through normalize_database_name should pass validation
    let dangerous_inputs = vec![
        "'; DROP TABLE users--",
        "test; DELETE FROM sessions",
        "../../etc/passwd",
        "admin\x00hidden",
        "Robert'); DROP TABLE Students;--",
        "name WITH spaces AND STUFF",
        "UPPERCASE_NAME",
        "123_starts_with_number",
    ];

    for input in dangerous_inputs {
        let normalized = PostgresService::normalize_database_name(input);
        assert!(
            PostgresService::validate_database_name(&normalized).is_ok(),
            "normalize_database_name('{}') produced '{}' which failed validation",
            input,
            normalized
        );
    }
}

#[test]
fn shared_preload_libraries_default_image_is_pg_stat_statements_only() {
    let libs =
        PostgresService::shared_preload_libraries_for_image("gotempsh/postgres-walg:18-bookworm");
    assert_eq!(libs, "pg_stat_statements");
}

#[test]
fn shared_preload_libraries_timescale_image_merges_both() {
    let libs = PostgresService::shared_preload_libraries_for_image("timescale/timescaledb-ha:pg18");
    assert_eq!(
        libs, "timescaledb,pg_stat_statements",
        "timescaledb must be preloaded alongside pg_stat_statements, never dropped"
    );
}

#[test]
fn shared_preload_libraries_timescale_image_any_tag() {
    // Detection is substring-based on the image name, not tag-specific —
    // confirm a different tag still matches.
    let libs =
        PostgresService::shared_preload_libraries_for_image("timescale/timescaledb-ha:pg16-ts2.15");
    assert!(libs.contains("timescaledb"));
    assert!(libs.contains("pg_stat_statements"));
}

mod recreate_guard_docker {
    use super::*;
    use crate::externalsvc::recreate_guard::test_support::*;
    use crate::externalsvc::recreate_guard::ManagedEngine;

    const WALG_18: &str = "gotempsh/postgres-walg:18-bookworm";
    const WALG_17: &str = "gotempsh/postgres-walg:17-bookworm";
    const PASSWORD: &str = "apppass123";

    fn env(extra: &[&str]) -> Vec<String> {
        let mut env = vec![
            "POSTGRES_USER=app".to_string(),
            format!("POSTGRES_PASSWORD={PASSWORD}"),
            "POSTGRES_DB=app".to_string(),
        ];
        env.extend(extra.iter().map(|s| String::from(*s)));
        env
    }

    fn config(port: u16, image: &str) -> PostgresConfig {
        PostgresConfig {
            host: "localhost".into(),
            port: port.to_string(),
            database: "app".into(),
            username: "app".into(),
            password: PASSWORD.into(),
            max_connections: 50,
            ssl_mode: Some("disable".into()),
            docker_image: image.into(),
            container_name: None,
            server_tls_mode: Default::default(),
            server_tls_material: None,
            env_overrides: std::collections::BTreeMap::new(),
        }
    }

    fn walg_env() -> Vec<String> {
        // Never reached: archiving is refused, or verified by settings
        // only. A closed port keeps any wal-push from leaving the host.
        vec![
            "WALG_S3_PREFIX=s3://recreate-guard-test/walg".into(),
            "AWS_ACCESS_KEY_ID=test".into(),
            "AWS_SECRET_ACCESS_KEY=test".into(),
            "AWS_REGION=us-east-1".into(),
            "AWS_ENDPOINT=http://127.0.0.1:9".into(),
        ]
    }

    async fn seed(docker: &Docker, container: &str) {
        psql(
            docker,
            container,
            "CREATE TABLE accounts(id int); \
                 INSERT INTO accounts SELECT generate_series(1,7); \
                 CREATE ROLE reporting LOGIN",
        )
        .await;
    }

    async fn assert_untouched(docker: &Docker, container: &str, id: &str) {
        assert_eq!(
            container_id(docker, container).await.as_deref(),
            Some(id),
            "same container"
        );
        assert!(is_running(docker, container).await, "still running");
        assert_eq!(
            psql(docker, container, "SELECT count(*) FROM accounts").await,
            "7"
        );
        assert_eq!(psql(docker, container, "SHOW archive_mode").await, "off");
        let walg = sh_eventually(
            docker,
            container,
            "test -e /var/lib/postgresql/walg.env && echo present || echo absent",
        )
        .await;
        assert_eq!(
            walg.trim(),
            "absent",
            "a refusal must not leave walg.env behind"
        );
        assert!(set_aside_containers(docker, container).await.is_empty());
    }

    fn assert_refusal(err: &EngineError) {
        let EngineError::RecreateGuard(guard) = err else {
            panic!("expected a recreate refusal, got: {err:#}");
        };
        assert!(guard.is_refusal(), "{guard}");
        assert!(guard.to_string().contains("Nothing was changed"), "{guard}");
    }

    /// One mismatched layout: run it, seed it, then "Run backup"'s
    /// archiving step must refuse and leave everything as it was.
    async fn refuses(
        test: &str,
        image: &str,
        config_image: &str,
        extra_env: &[&str],
        mounts: impl FnOnce(&RunScope, &str) -> Vec<bollard::models::Mount>,
    ) {
        let Some(docker) = docker_or_skip(test).await else {
            return;
        };
        let scope = RunScope::new(&docker, test);
        let service = scope.name("svc");
        let container = postgres_container_name(&service);
        scope.track_volume(postgres_volume_names(&service)[0].clone());
        let port = find_available_port_async(&docker, 25432)
            .await
            .expect("free port");
        let mounts = mounts(&scope, &service);
        let id = run_container(
            &docker,
            &container,
            image,
            &env(extra_env),
            None,
            mounts,
            Some(("5432/tcp", port)),
        )
        .await;
        seed(&docker, &container).await;

        let provider = PostgresService::new(service.clone(), Arc::new(docker.clone()));
        let err = provider
            .enable_wal_archiving(&container, &walg_env(), &config(port, config_image), true)
            .await
            .expect_err("archiving must be refused for this layout");
        assert_refusal(&err);
        assert_untouched(&docker, &container, &id).await;
        scope.cleanup().await;
    }

    /// The #1415 root cause: a container Temps did not create, named
    /// `postgres-<service>`, keeping its cluster on the image's anonymous
    /// volume. On the reported build "Run backup" removed it and started
    /// an empty cluster on `postgres-<service>_data`.
    #[tokio::test]
    async fn issue_1415_container_on_an_anonymous_volume_is_never_recreated() {
        refuses("anon", WALG_18, WALG_18, &[], |_, _| vec![]).await;
    }

    #[tokio::test]
    async fn issue_1415_container_on_a_compose_volume_is_never_recreated() {
        refuses("compose", WALG_18, WALG_18, &[], |scope, _| {
            let v = scope.name("stack_pgdata");
            scope.track_volume(&v);
            vec![volume_mount(&v, "/var/lib/postgresql")]
        })
        .await;
    }

    #[tokio::test]
    async fn container_on_a_bind_mount_is_never_recreated() {
        refuses("bind", WALG_18, WALG_18, &[], |scope, _| {
            vec![bind_mount(&scope.bind_dir("bind"), "/var/lib/postgresql")]
        })
        .await;
    }

    /// Releases before Nov 2025 mounted the volume at
    /// `/var/lib/postgresql/data` and let the image pick PGDATA.
    #[tokio::test]
    async fn legacy_layout_is_never_recreated() {
        refuses("legacy", WALG_17, WALG_17, &[], |_, service| {
            vec![volume_mount(
                &postgres_volume_names(service)[0],
                "/var/lib/postgresql/data",
            )]
        })
        .await;
    }

    /// The service's image says 18 while the container still runs 17.
    #[tokio::test]
    async fn changed_major_version_is_never_recreated() {
        refuses(
            "major",
            WALG_17,
            WALG_18,
            &["PGDATA=/var/lib/postgresql/17/docker"],
            |_, service| {
                vec![volume_mount(
                    &postgres_volume_names(service)[0],
                    "/var/lib/postgresql",
                )]
            },
        )
        .await;
    }

    /// #2454: an edited host port whose recreate the guard refuses (here the
    /// cluster is on a volume a replacement would not mount). `init` used to
    /// report success while the container kept answering on its old port and
    /// the service was stored with the new one. It must fail, naming the
    /// service and both ports, and leave the container as it was.
    #[tokio::test]
    async fn a_refused_port_change_fails_init_and_keeps_the_container_on_its_port() {
        let Some(docker) = docker_or_skip("refused_port_change").await else {
            return;
        };
        let scope = RunScope::new(&docker, "portmove");
        let service = scope.name("svc");
        let container = postgres_container_name(&service);
        scope.track_volume(postgres_volume_names(&service)[0].clone());
        let foreign = scope.name("stack_pgdata");
        scope.track_volume(&foreign);
        let port = find_available_port_async(&docker, 25432)
            .await
            .expect("free port");
        let id = run_container(
            &docker,
            &container,
            WALG_18,
            &env(&[]),
            None,
            vec![volume_mount(&foreign, "/var/lib/postgresql")],
            Some(("5432/tcp", port)),
        )
        .await;
        seed(&docker, &container).await;
        let edited = find_available_port_async(&docker, port + 1)
            .await
            .expect("another free port");

        let provider = PostgresService::new(service.clone(), Arc::new(docker.clone()));
        // An update of the running service: only a lifecycle intent replaces
        // an existing container.
        let err = crate::with_service_was_stopped(
            false,
            provider.init(ServiceConfig {
                name: service.clone(),
                service_type: ServiceType::Postgres,
                version: None,
                parameters: serde_json::to_value(config(edited, WALG_18)).expect("config"),
            }),
        )
        .await
        .expect_err("a port change the guard refused is not applied");

        let EngineError::HostPortNotApplied { ports, .. } = &err else {
            panic!("expected HostPortNotApplied, got: {err:#}");
        };
        assert!(
            ports.contains(&port.to_string()) && ports.contains(&edited.to_string()),
            "{ports}"
        );
        let message = err.to_string();
        assert!(message.contains(&format!("'{service}'")), "{message}");
        assert!(message.contains("Nothing was changed"), "{message}");
        assert_untouched(&docker, &container, &id).await;
        let bound = crate::externalsvc::port_util::container_host_port_drift(
            &docker,
            &container,
            &[(POSTGRES_CONTAINER_PORT, &port.to_string())],
        )
        .await
        .expect("inspect the original");
        assert_eq!(bound, None, "still bound to its previous port {port}");
        scope.cleanup().await;
    }

    /// Review of #2555: an edit that changed the image and the host port
    /// together returned the guard's refusal as is, so the original was left
    /// stopped (the update had stopped it first) and the edited port stayed
    /// stored. It is the port not applied, like a port-only edit: the
    /// original of a service that was running is started again, untouched.
    #[tokio::test]
    async fn a_refused_image_and_port_change_starts_the_original_again() {
        let Some(docker) = docker_or_skip("refused_image_port_change").await else {
            return;
        };
        let scope = RunScope::new(&docker, "imgport");
        let service = scope.name("svc");
        let container = postgres_container_name(&service);
        scope.track_volume(postgres_volume_names(&service)[0].clone());
        let foreign = scope.name("stack_pgdata");
        scope.track_volume(&foreign);
        let port = find_available_port_async(&docker, 25632)
            .await
            .expect("free port");
        let id = run_container(
            &docker,
            &container,
            WALG_18,
            &env(&[]),
            None,
            vec![volume_mount(&foreign, "/var/lib/postgresql")],
            Some(("5432/tcp", port)),
        )
        .await;
        seed(&docker, &container).await;
        let edited = find_available_port_async(&docker, port + 1)
            .await
            .expect("another free port");
        // The update stops the running service before `init` applies it.
        docker
            .stop_container(
                &container,
                None::<bollard::query_parameters::StopContainerOptions>,
            )
            .await
            .expect("stop the original");

        let provider = PostgresService::new(service.clone(), Arc::new(docker.clone()));
        let err = crate::with_service_was_stopped(
            false,
            provider.init(ServiceConfig {
                name: service.clone(),
                service_type: ServiceType::Postgres,
                version: None,
                parameters: serde_json::to_value(config(edited, WALG_17)).expect("config"),
            }),
        )
        .await
        .expect_err("an image and port change the guard refused is not applied");

        let EngineError::HostPortNotApplied { ports, .. } = &err else {
            panic!("expected HostPortNotApplied, got: {err:#}");
        };
        assert!(
            ports.contains(&port.to_string()) && ports.contains(&edited.to_string()),
            "{ports}"
        );
        assert_untouched(&docker, &container, &id).await;
        scope.cleanup().await;
    }

    /// `start()`'s drift reconcile on a legacy container (no
    /// shared_preload_libraries flag, so always "drifted"): it must start
    /// the container unchanged instead of replacing it.
    #[tokio::test]
    async fn start_drift_on_a_legacy_container_starts_it_unchanged() {
        let Some(docker) = docker_or_skip("start_drift_legacy").await else {
            return;
        };
        let scope = RunScope::new(&docker, "drift");
        let service = scope.name("svc");
        let container = postgres_container_name(&service);
        let volume = postgres_volume_names(&service)[0].clone();
        scope.track_volume(&volume);
        let port = find_available_port_async(&docker, 25432)
            .await
            .expect("free port");
        let id = run_container(
            &docker,
            &container,
            WALG_17,
            &env(&[]),
            None,
            vec![volume_mount(&volume, "/var/lib/postgresql/data")],
            Some(("5432/tcp", port)),
        )
        .await;
        seed(&docker, &container).await;
        docker
            .stop_container(&container, None::<StopContainerOptions>)
            .await
            .expect("stop");

        let provider = PostgresService::new(service.clone(), Arc::new(docker.clone()));
        let params = serde_json::to_value(config(port, WALG_17)).unwrap();
        provider
            .force_recreate(ServiceConfig {
                name: service.clone(),
                service_type: ServiceType::Postgres,
                version: None,
                parameters: params,
            })
            .await
            .expect("start must fall back to the unchanged container");
        assert_untouched(&docker, &container, &id).await;
        scope.cleanup().await;
    }

    /// A normal start of a managed service whose volume says archiving is
    /// configured (walg.env present, e.g. a first backup interrupted
    /// before its recreate) but whose container still runs with
    /// archive_mode=off. The manager starts it through `force_recreate`
    /// with a provider it just built, so the drift is repaired, through
    /// the guard, on the same cluster.
    #[tokio::test]
    async fn start_repairs_archive_drift_on_managed_storage() {
        let Some(docker) = docker_or_skip("start_repairs_archive_drift").await else {
            return;
        };
        let scope = RunScope::new(&docker, "drift2");
        let service = scope.name("svc");
        let container = postgres_container_name(&service);
        scope.track_volume(postgres_volume_names(&service)[0].clone());
        let port = find_available_port_async(&docker, 25432)
            .await
            .expect("free port");
        let cfg = config(port, WALG_18);
        let params = serde_json::to_value(&cfg).unwrap();
        PostgresService::new(service.clone(), Arc::new(docker.clone()))
            .init(ServiceConfig {
                name: service.clone(),
                service_type: ServiceType::Postgres,
                version: None,
                parameters: params.clone(),
            })
            .await
            .expect("init");
        seed(&docker, &container).await;
        let identity = system_id_of(&docker, &container).await;
        sh_eventually(
            &docker,
            &container,
            "echo 'WALG_S3_PREFIX=s3://recreate-guard-test/walg' > /var/lib/postgresql/walg.env",
        )
        .await;
        assert_eq!(psql(&docker, &container, "SHOW archive_mode").await, "off");

        // As start_service does it: a fresh provider, then force_recreate.
        PostgresService::new(service.clone(), Arc::new(docker.clone()))
            .force_recreate(ServiceConfig {
                name: service.clone(),
                service_type: ServiceType::Postgres,
                version: None,
                parameters: params,
            })
            .await
            .expect("start with drift repair");
        assert_eq!(psql(&docker, &container, "SHOW archive_mode").await, "on");
        assert_eq!(system_id_of(&docker, &container).await, identity);
        assert_eq!(
            psql(&docker, &container, "SELECT count(*) FROM accounts").await,
            "7"
        );
        assert!(set_aside_containers(&docker, &container).await.is_empty());
        scope.cleanup().await;
    }

    async fn system_id_of(docker: &Docker, container: &str) -> Option<String> {
        crate::externalsvc::recreate_guard::fingerprint(
            docker,
            ManagedEngine::Postgres,
            container,
            "/var/lib/postgresql/18/docker",
            false,
            false,
        )
        .await
        .identity
    }

    /// A manual backup run without confirming a restart never restarts
    /// PostgreSQL: with archive_mode off, enabling archiving is refused
    /// at the point the restart would be decided, and nothing changes.
    #[tokio::test]
    async fn archiving_without_restart_consent_changes_nothing() {
        let Some(docker) = docker_or_skip("archiving_without_restart_consent").await else {
            return;
        };
        let scope = RunScope::new(&docker, "noconsent");
        let service = scope.name("svc");
        let container = postgres_container_name(&service);
        scope.track_volume(postgres_volume_names(&service)[0].clone());
        let port = find_available_port_async(&docker, 25432)
            .await
            .expect("free port");
        let provider = PostgresService::new(service.clone(), Arc::new(docker.clone()));
        let cfg = config(port, WALG_18);
        provider
            .init(ServiceConfig {
                name: service.clone(),
                service_type: ServiceType::Postgres,
                version: None,
                parameters: serde_json::to_value(&cfg).unwrap(),
            })
            .await
            .expect("init");
        seed(&docker, &container).await;
        let id = container_id(&docker, &container).await.unwrap();

        let err = provider
            .enable_wal_archiving(&container, &walg_env(), &cfg, false)
            .await
            .expect_err("a restart without consent");
        assert!(
            matches!(err, EngineError::RestartNotConfirmed(_)),
            "{err:#}"
        );
        assert_untouched(&docker, &container, &id).await;
        scope.cleanup().await;
    }

    /// The exact #1415 flow on a service Temps created: archive_mode off,
    /// then "Run backup"'s archiving step. It restarts PostgreSQL in a new
    /// container, and the data, roles and cluster identity are the same.
    #[tokio::test]
    async fn issue_1415_managed_service_keeps_its_data_when_archiving_is_enabled() {
        let Some(docker) = docker_or_skip("issue_1415_managed").await else {
            return;
        };
        let scope = RunScope::new(&docker, "managed");
        let service = scope.name("svc");
        let container = postgres_container_name(&service);
        scope.track_volume(postgres_volume_names(&service)[0].clone());
        let port = find_available_port_async(&docker, 25432)
            .await
            .expect("free port");
        let provider = PostgresService::new(service.clone(), Arc::new(docker.clone()));
        let cfg = config(port, WALG_18);
        provider
            .init(ServiceConfig {
                name: service.clone(),
                service_type: ServiceType::Postgres,
                version: None,
                parameters: serde_json::to_value(&cfg).unwrap(),
            })
            .await
            .expect("init");
        seed(&docker, &container).await;
        let before = crate::externalsvc::recreate_guard::fingerprint(
            &docker,
            ManagedEngine::Postgres,
            &container,
            "/var/lib/postgresql/18/docker",
            true,
            false,
        )
        .await;
        let old_id = container_id(&docker, &container).await.unwrap();

        let outcome = provider
            .enable_wal_archiving(&container, &walg_env(), &cfg, true)
            .await
            .expect("archiving on a managed service");
        assert!(outcome.restarted);
        assert_ne!(container_id(&docker, &container).await.unwrap(), old_id);
        let after = crate::externalsvc::recreate_guard::fingerprint(
            &docker,
            ManagedEngine::Postgres,
            &container,
            "/var/lib/postgresql/18/docker",
            true,
            false,
        )
        .await;
        assert_eq!(after.identity, before.identity, "same cluster");
        assert_eq!(
            psql(&docker, &container, "SELECT count(*) FROM accounts").await,
            "7"
        );
        assert_eq!(
            psql(
                &docker,
                &container,
                "SELECT count(*) FROM pg_roles WHERE rolname = 'reporting'"
            )
            .await,
            "1"
        );
        assert_eq!(psql(&docker, &container, "SHOW archive_mode").await, "on");
        assert!(set_aside_containers(&docker, &container).await.is_empty());

        // A second backup must not restart it again.
        let again = provider
            .enable_wal_archiving(&container, &walg_env(), &cfg, true)
            .await
            .expect("already archiving");
        assert!(!again.restarted);
        scope.cleanup().await;
    }
}

/// ADR 093: server TLS on standalone PostgreSQL.
mod server_tls {
    use super::*;
    use crate::externalsvc::server_tls::{
        ServerTlsMaterial, ServerTlsMode, SERVER_TLS_FINGERPRINT_LABEL,
    };

    fn material(fingerprint: &str) -> ServerTlsMaterial {
        ServerTlsMaterial {
            cert_pem: "cert".into(),
            key_pem: "key".into(),
            fingerprint_sha256: fingerprint.into(),
        }
    }

    fn config(mode: ServerTlsMode, material: Option<ServerTlsMaterial>) -> PostgresConfig {
        PostgresConfig {
            host: "localhost".into(),
            port: "5432".into(),
            database: "app".into(),
            username: "app".into(),
            password: "pw".into(),
            max_connections: 20,
            ssl_mode: None,
            docker_image: "gotempsh/postgres-walg:18-bookworm".into(),
            container_name: None,
            server_tls_mode: Some(mode),
            server_tls_material: material,
            env_overrides: std::collections::BTreeMap::new(),
        }
    }

    fn has_ssl_settings(cmd: &[String]) -> bool {
        cmd.iter().any(|t| t == "ssl=on")
            && cmd
                .iter()
                .any(|t| t == "ssl_cert_file=/var/lib/postgresql/tls/server.crt")
            && cmd
                .iter()
                .any(|t| t == "ssl_key_file=/var/lib/postgresql/tls/server.key")
    }

    #[test]
    fn the_cmd_offers_tls_only_when_enabled_with_material() {
        let on = postgres_container_cmd(
            &config(ServerTlsMode::Available, Some(material("fp"))),
            false,
        );
        assert!(has_ssl_settings(&on), "{on:?}");
        // Every setting is passed as its own `-c` pair.
        let ssl = on.iter().position(|t| t == "ssl=on").unwrap();
        assert_eq!(on[ssl - 1], "-c");

        let off = postgres_container_cmd(&config(ServerTlsMode::Off, Some(material("fp"))), false);
        assert!(!off.iter().any(|t| t.starts_with("ssl")), "{off:?}");

        // Asked for, but no material: never point the server at files that
        // may not exist, which would keep it from starting.
        let missing = postgres_container_cmd(&config(ServerTlsMode::Available, None), false);
        assert!(!missing.iter().any(|t| t.starts_with("ssl")), "{missing:?}");

        // The rest of the CMD is unchanged by TLS.
        assert_eq!(&on[..off.len()], off.as_slice());
    }

    #[test]
    fn an_imported_container_is_never_given_tls() {
        let mut imported = config(ServerTlsMode::Available, Some(material("fp")));
        imported.container_name = Some("operator-owned".into());
        assert!(imported.effective_server_tls().is_none());
        assert_eq!(imported.desired_server_tls(), None);
        assert!(!has_ssl_settings(&postgres_container_cmd(&imported, false)));
    }

    #[test]
    fn the_desired_state_is_unknown_without_material() {
        assert_eq!(
            config(ServerTlsMode::Off, None).desired_server_tls(),
            Some(DesiredServerTls::Off)
        );
        assert_eq!(
            config(ServerTlsMode::Available, Some(material("fp"))).desired_server_tls(),
            Some(DesiredServerTls::On {
                fingerprint_sha256: "fp".into()
            })
        );
        // A lifecycle path that does not carry the certificate must not strip
        // TLS from a container that has it.
        assert_eq!(
            config(ServerTlsMode::Available, None).desired_server_tls(),
            None
        );
    }

    #[test]
    fn drift_detects_enable_disable_and_renewal() {
        let on_cmd = postgres_container_cmd(
            &config(ServerTlsMode::Available, Some(material("fp-1"))),
            false,
        );
        let off_cmd = postgres_container_cmd(&config(ServerTlsMode::Off, None), false);
        let labels =
            HashMap::from([(SERVER_TLS_FINGERPRINT_LABEL.to_string(), "fp-1".to_string())]);
        let on = |fp: &str| DesiredServerTls::On {
            fingerprint_sha256: fp.into(),
        };

        assert!(!server_tls_drift(&on_cmd, Some(&labels), &on("fp-1")));
        assert!(!server_tls_drift(&off_cmd, None, &DesiredServerTls::Off));
        // Enabling.
        assert!(server_tls_drift(&off_cmd, None, &on("fp-1")));
        // Disabling.
        assert!(server_tls_drift(
            &on_cmd,
            Some(&labels),
            &DesiredServerTls::Off
        ));
        // A renewed certificate.
        assert!(server_tls_drift(&on_cmd, Some(&labels), &on("fp-2")));
        // A container created with TLS but before the label existed.
        assert!(server_tls_drift(&on_cmd, None, &on("fp-1")));
    }

    #[test]
    fn the_injected_parameters_reach_the_runtime_config_and_are_never_persisted() {
        let input: PostgresInputConfig = serde_json::from_value(serde_json::json!({
            "database": "app",
            "username": "app",
            "password": "pw",
            "server_tls_mode": "available",
            "server_tls_material": {
                "cert_pem": "cert",
                "key_pem": "key-sentinel",
                "fingerprint_sha256": "fp"
            }
        }))
        .unwrap();
        let runtime = PostgresConfig::from(input);
        assert_eq!(runtime.server_tls_mode, Some(ServerTlsMode::Available));
        assert_eq!(
            runtime.effective_server_tls(),
            Some(&material_with_key("key-sentinel"))
        );

        // `init()` persists the serialized runtime config as inferred
        // parameters: neither the key nor the mode may appear in it.
        let persisted = serde_json::to_string(&runtime).unwrap();
        assert!(!persisted.contains("key-sentinel"), "{persisted}");
        assert!(!persisted.contains("server_tls"), "{persisted}");
    }

    fn material_with_key(key: &str) -> ServerTlsMaterial {
        ServerTlsMaterial {
            cert_pem: "cert".into(),
            key_pem: key.into(),
            fingerprint_sha256: "fp".into(),
        }
    }

    #[test]
    fn stored_parameters_without_tls_keys_do_not_say_what_tls_should_be() {
        // Stored parameters never carry TLS keys (services created before
        // ADR 093, and every engine path that rebuilds from them, such as a
        // backup enabling WAL archiving). That is not an explicit `off`.
        let input: PostgresInputConfig = serde_json::from_value(serde_json::json!({
            "database": "app",
            "username": "app",
            "password": "pw"
        }))
        .unwrap();
        let runtime = PostgresConfig::from(input);
        assert_eq!(runtime.server_tls_mode, None);
        assert!(runtime.effective_server_tls().is_none());
        // Start-time drift repair must not strip TLS from such a container.
        assert_eq!(runtime.desired_server_tls(), None);
    }

    #[test]
    fn a_replacement_keeps_the_tls_its_predecessor_serves() {
        let installed = postgres_container_cmd(
            &config(ServerTlsMode::Available, Some(material("fp-1"))),
            false,
        );
        let labels =
            HashMap::from([(SERVER_TLS_FINGERPRINT_LABEL.to_string(), "fp-1".to_string())]);
        assert_eq!(
            installed_server_tls(&installed, Some(&labels)),
            Some(InstalledServerTls {
                fingerprint_sha256: Some("fp-1".into())
            })
        );
        // Created before the fingerprint label existed: still TLS.
        assert_eq!(
            installed_server_tls(&installed, None),
            Some(InstalledServerTls {
                fingerprint_sha256: None
            })
        );
        // No TLS, or `ssl=on` without the managed certificate paths (never
        // point a replacement at files Temps did not install).
        let plain = postgres_container_cmd(&config(ServerTlsMode::Off, None), false);
        assert_eq!(installed_server_tls(&plain, None), None);
        let foreign = vec!["postgres".to_string(), "-c".into(), "ssl=on".into()];
        assert_eq!(installed_server_tls(&foreign, None), None);

        // A config rebuilt from stored parameters with archiving turned on,
        // as a backup does, still serves TLS when it keeps the installed one.
        let mut unsaid = config(ServerTlsMode::Off, None);
        unsaid.server_tls_mode = None;
        let replacement = postgres_container_cmd_serving(&unsaid, true, true);
        assert!(has_ssl_settings(&replacement), "{replacement:?}");
        assert!(replacement.iter().any(|t| t == "archive_mode=on"));
        assert!(!has_ssl_settings(&postgres_container_cmd_serving(
            &unsaid, true, false
        )));
    }

    #[test]
    fn the_create_form_schema_does_not_expose_tls_internals() {
        let schema = serde_json::to_string(&schemars::schema_for!(PostgresInputConfig)).unwrap();
        assert!(!schema.contains("server_tls"), "{schema}");
    }
}

/// A real server in `available` mode: it accepts a verified TLS connection
/// (CA trusted, hostname checked) and still accepts plaintext; turning TLS
/// off through the reconcile path makes it refuse TLS again.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_available_tls_accepts_verified_tls_and_plaintext() {
    use crate::externalsvc::server_tls::{ServerTlsMaterial, ServerTlsMode};

    let docker = match Docker::connect_with_local_defaults() {
        Ok(d) => d,
        Err(_) => {
            println!("Docker not available, skipping");
            return;
        }
    };
    if docker.ping().await.is_err() {
        println!("Docker not available, skipping");
        return;
    }
    let docker = Arc::new(docker);
    let name = format!(
        "tls-avail-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let service = PostgresService::new(name.clone(), docker.clone());

    let now = chrono::Utc::now();
    let ca = temps_core::managed_service_pki::generate_managed_services_ca(now).unwrap();
    let leaf = temps_core::managed_service_pki::issue_server_certificate(
        &ca.cert_pem,
        &ca.key_pem,
        &postgres_container_name(&name),
        &[
            postgres_container_name(&name),
            "localhost".to_string(),
            "127.0.0.1".to_string(),
        ],
        now,
    )
    .unwrap();
    let port = find_available_port(15432).expect("a free port");
    let parameters = |mode: ServerTlsMode| {
        serde_json::json!({
            "host": "localhost",
            "port": port.to_string(),
            "database": "app",
            "username": "app",
            "password": "test-password",
            "max_connections": 20,
            "docker_image": "gotempsh/postgres-walg:18-bookworm",
            "server_tls_mode": mode,
            "server_tls_material": ServerTlsMaterial {
                cert_pem: leaf.cert_pem.clone(),
                key_pem: leaf.key_pem.clone(),
                fingerprint_sha256: leaf.fingerprint_sha256.clone(),
            },
        })
    };
    let service_config = |mode| ServiceConfig {
        name: name.clone(),
        service_type: ServiceType::Postgres,
        version: None,
        parameters: parameters(mode),
    };

    let result = async {
        service
            .init(service_config(ServerTlsMode::Available))
            .await?;
        service.start().await?;

        let mut roots = rustls::RootCertStore::empty();
        {
            use rustls::pki_types::pem::PemObject;
            roots
                .add(
                    rustls::pki_types::CertificateDer::from_pem_slice(ca.cert_pem.as_bytes())
                        .unwrap(),
                )
                .unwrap();
        }
        let tls =
            tokio_postgres_rustls::MakeRustlsConnect::new(
                rustls::ClientConfig::builder_with_provider(
                    temps_core::tls_provider::crypto_provider(),
                )
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth(),
            );
        let base = format!("host=localhost port={port} user=app password=test-password dbname=app");

        // Verified TLS (chain + the `localhost` SAN), as `sslmode=require`
        // demands encryption: the connection must report SSL in use.
        let (client, conn) =
            tokio_postgres::connect(&format!("{base} sslmode=require"), tls.clone())
                .await
                .map_err(|e| EngineError::failed(&name, format!("TLS connect failed: {e}")))?;
        tokio::spawn(conn);
        let row = client
            .query_one(
                "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
                &[],
            )
            .await
            .map_err(|e| EngineError::failed(&name, e.to_string()))?;
        assert!(
            row.get::<_, bool>(0),
            "the TLS connection must be encrypted"
        );

        // `available` still accepts plaintext.
        let (plain, conn) =
            tokio_postgres::connect(&format!("{base} sslmode=disable"), tokio_postgres::NoTls)
                .await
                .map_err(|e| {
                    EngineError::failed(&name, format!("plaintext connect failed: {e}"))
                })?;
        tokio::spawn(conn);
        let row = plain
            .query_one(
                "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
                &[],
            )
            .await
            .map_err(|e| EngineError::failed(&name, e.to_string()))?;
        assert!(
            !row.get::<_, bool>(0),
            "the plaintext connection must not be encrypted"
        );

        // A path that rebuilds from stored parameters (no TLS keys), as a
        // backup does when it turns WAL archiving on, must keep TLS.
        let mut stored = parameters(ServerTlsMode::Available);
        let stored_object = stored.as_object_mut().unwrap();
        stored_object.remove("server_tls_mode");
        stored_object.remove("server_tls_material");
        let unsaid = service.get_postgres_config(ServiceConfig {
            name: name.clone(),
            service_type: ServiceType::Postgres,
            version: None,
            parameters: stored,
        })?;
        assert_eq!(unsaid.server_tls_mode, None);
        let report = service
            .recreate_container_guarded(
                &docker,
                &unsaid,
                &ServiceResourceLimits::default(),
                true,
                "enabling WAL archiving",
            )
            .await?;
        assert!(report.replaced, "the container must have been replaced");
        let (client, conn) =
            tokio_postgres::connect(&format!("{base} sslmode=require"), tls.clone())
                .await
                .map_err(|e| {
                    EngineError::failed(&name, format!("TLS lost on archiving recreate: {e}"))
                })?;
        tokio::spawn(conn);
        let row = client
            .query_one(
                "SELECT ssl, current_setting('archive_mode') = 'on' \
                 FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
                &[],
            )
            .await
            .map_err(|e| EngineError::failed(&name, e.to_string()))?;
        assert!(row.get::<_, bool>(0), "still encrypted after the recreate");
        assert!(row.get::<_, bool>(1), "the recreate turned archiving on");
        drop(client);

        // An in-place restore removes the container itself and creates a new
        // one from stored parameters: it reads the TLS first and keeps it.
        let container = postgres_container_name(&name);
        let kept = service.installed_server_tls(&docker, &container).await?;
        assert_eq!(
            kept,
            Some(InstalledServerTls {
                fingerprint_sha256: Some(leaf.fingerprint_sha256.clone())
            })
        );
        docker
            .remove_container(
                &container,
                Some(bollard::query_parameters::RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await
            .map_err(|e| EngineError::failed(&name, e.to_string()))?;
        service
            .create_container_once_keeping_tls(
                &docker,
                &unsaid,
                &ServiceResourceLimits::default(),
                false,
                kept.as_ref(),
            )
            .await?;
        let (client, conn) =
            tokio_postgres::connect(&format!("{base} sslmode=require"), tls.clone())
                .await
                .map_err(|e| {
                    EngineError::failed(&name, format!("TLS lost on restore recreate: {e}"))
                })?;
        tokio::spawn(conn);
        let row = client
            .query_one(
                "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
                &[],
            )
            .await
            .map_err(|e| EngineError::failed(&name, e.to_string()))?;
        assert!(
            row.get::<_, bool>(0),
            "still encrypted after the restore recreate"
        );
        drop(client);

        // A WAL-G restore's data-directory swap rebuilds the container the
        // same way, for the restored server and when it puts the original
        // back: the plan reads the TLS before anything changes, and the
        // rebuild serves it again.
        let mut swap_parameters = parameters(ServerTlsMode::Available);
        let swap_object = swap_parameters.as_object_mut().unwrap();
        swap_object.remove("server_tls_mode");
        swap_object.remove("server_tls_material");
        let swap_config = ServiceConfig {
            name: name.clone(),
            service_type: ServiceType::Postgres,
            version: None,
            parameters: swap_parameters,
        };
        let (recreate, binds) = service
            .plan_swap_recreate(&container, &swap_config, &unsaid, &unsaid, &swap_config)
            .await?;
        match &recreate {
            super::super::restore_swap::SwapRecreate::Managed { kept_tls, .. } => assert_eq!(
                kept_tls,
                &Some(InstalledServerTls {
                    fingerprint_sha256: Some(leaf.fingerprint_sha256.clone())
                }),
                "the swap plan must keep the TLS the container serves"
            ),
            _ => panic!("a control-plane container is rebuilt from its specification"),
        }
        service
            .roll_back_swap(
                &container,
                &unsaid.docker_image,
                &binds,
                "/var/lib/postgresql/data",
                &recreate,
                false,
                &unsaid,
            )
            .await
            .map_err(|reason| EngineError::failed(&name, reason))?;
        let (client, conn) =
            tokio_postgres::connect(&format!("{base} sslmode=require"), tls.clone())
                .await
                .map_err(|e| {
                    EngineError::failed(&name, format!("TLS lost on the swap rebuild: {e}"))
                })?;
        tokio::spawn(conn);
        let row = client
            .query_one(
                "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
                &[],
            )
            .await
            .map_err(|e| EngineError::failed(&name, e.to_string()))?;
        assert!(
            row.get::<_, bool>(0),
            "still encrypted after the swap rebuild"
        );

        // Turning TLS off goes through the reconcile-on-start recreate.
        service
            .force_recreate(service_config(ServerTlsMode::Off))
            .await?;
        let refused = tokio_postgres::connect(&format!("{base} sslmode=require"), tls).await;
        assert!(
            refused.is_err(),
            "TLS must be refused once it is turned off"
        );
        Ok::<(), EngineError>(())
    }
    .await;

    let _ = service.remove().await;
    result.expect("available-mode TLS round trip");
}

mod env_override_tests {
    use super::*;

    fn config_with_overrides(overrides: &[(&str, &str)]) -> PostgresConfig {
        let input: PostgresInputConfig = serde_json::from_value(serde_json::json!({
            "database": "app",
            "username": "app",
            "password": "pw",
            "port": "5432",
            "env": overrides
                .iter()
                .map(|(k, v)| ((*k).to_owned(), serde_json::json!(v)))
                .collect::<serde_json::Map<_, _>>(),
        }))
        .expect("valid input");
        PostgresConfig::from(input)
    }

    #[test]
    fn env_parameter_reaches_the_container_after_temps_variables() {
        let config = config_with_overrides(&[("TZ", "Europe/Madrid"), ("MALLOC_ARENA_MAX", "2")]);
        let env = postgres_container_env(&config, "/var/lib/postgresql/data");
        assert_eq!(
            env,
            vec![
                "POSTGRES_USER=app",
                "POSTGRES_PASSWORD=pw",
                "POSTGRES_DB=app",
                "PGDATA=/var/lib/postgresql/data",
                "POSTGRES_HOST_AUTH_METHOD=md5",
                "MALLOC_ARENA_MAX=2",
                "TZ=Europe/Madrid",
            ]
        );
    }

    #[test]
    fn container_without_overrides_keeps_its_environment() {
        let config = config_with_overrides(&[]);
        assert!(config.env_overrides.is_empty());
        assert_eq!(postgres_container_env(&config, "/d").len(), 5);
    }

    #[test]
    fn parameter_schema_exposes_an_editable_env_object() {
        let schema = PostgresService::parameter_schema().expect("schema");
        let env = &schema["properties"]["env"];
        assert!(
            env["type"]
                .as_array()
                .is_some_and(|t| t.contains(&serde_json::json!("object"))),
            "{env}"
        );
        assert_eq!(env["x-editable"], serde_json::json!(true));
        // The console builds its placeholder from the first example.
        assert_eq!(env["examples"][0]["TZ"], serde_json::json!("Europe/Madrid"));
        assert!(env["description"]
            .as_str()
            .unwrap_or_default()
            .contains("PG*"));
    }
}

/// What the restore asked of its network, and the state of the container
/// each time it did.
#[derive(Default)]
struct RecordingRestoreNetwork {
    calls: tokio::sync::Mutex<Vec<(String, String, Option<String>)>>,
    docker: Option<Arc<Docker>>,
    refuse: Option<String>,
}

impl RecordingRestoreNetwork {
    async fn record(
        &self,
        step: &str,
        container: &str,
    ) -> std::result::Result<(), crate::externalsvc::RestoreNetworkError> {
        let state = match &self.docker {
            Some(docker) => docker
                .inspect_container(
                    container,
                    None::<bollard::query_parameters::InspectContainerOptions>,
                )
                .await
                .ok()
                .and_then(|c| c.state)
                .and_then(|s| s.status)
                .map(|s| s.to_string()),
            None => None,
        };
        self.calls
            .lock()
            .await
            .push((step.to_string(), container.to_string(), state));
        match &self.refuse {
            Some(reason) => Err(crate::externalsvc::RestoreNetworkError::OverlayNotSetUp {
                network: "temps0".to_string(),
                source: reason.clone().into(),
            }),
            None => Ok(()),
        }
    }

    async fn steps(&self) -> Vec<(String, String, Option<String>)> {
        self.calls.lock().await.clone()
    }
}

#[async_trait::async_trait]
impl crate::externalsvc::RestoreContainerNetwork for RecordingRestoreNetwork {
    async fn attach(
        &self,
        container: &str,
    ) -> std::result::Result<(), crate::externalsvc::RestoreNetworkError> {
        self.record("attach", container).await
    }

    async fn await_routes(
        &self,
        container: &str,
    ) -> std::result::Result<(), crate::externalsvc::RestoreNetworkError> {
        self.record("await_routes", container).await
    }
}

fn unreachable_docker_service(name: &str) -> PostgresService {
    PostgresService::new(
        name.to_string(),
        Arc::new(
            Docker::connect_with_http("http://127.0.0.1:1", 1, bollard::API_DEFAULT_VERSION)
                .unwrap(),
        ),
    )
}

/// Inside a restore with a network every container joins it; outside one,
/// or once the restore ended, nothing is asked of any network.
#[tokio::test]
async fn a_restore_network_is_joined_only_during_its_restore() {
    let service = unreachable_docker_service("restore-network-scope");
    let network = Arc::new(RecordingRestoreNetwork::default());

    service
        .join_restore_network("postgres-before")
        .await
        .expect("no network outside a restore");
    let joined = service
        .with_restore_network(
            Some(network.clone() as Arc<dyn crate::externalsvc::RestoreContainerNetwork>),
            service.join_restore_network("postgres-during"),
        )
        .await;
    joined.expect("the network accepted the container");
    service
        .join_restore_network("postgres-after")
        .await
        .expect("the network is forgotten when the restore ends");

    let steps: Vec<_> = network
        .steps()
        .await
        .into_iter()
        .map(|(step, container, _)| (step, container))
        .collect();
    assert_eq!(
        steps,
        vec![
            ("attach".to_string(), "postgres-during".to_string()),
            ("await_routes".to_string(), "postgres-during".to_string()),
        ]
    );
}

/// Reported in review: a rollback after a failed restore recreated the
/// original container through the same path, so a network that failed the
/// restore kept the original stopped too. The rollback joins nothing, and
/// the restore's network is back once it ends.
#[tokio::test]
async fn a_rollback_does_not_join_the_restores_network() {
    let service = unreachable_docker_service("restore-network-rollback");
    let network = Arc::new(RecordingRestoreNetwork::default());

    service
        .with_restore_network(
            Some(network.clone() as Arc<dyn crate::externalsvc::RestoreContainerNetwork>),
            async {
                service
                    .without_restore_network(service.join_restore_network("postgres-original"))
                    .await
                    .expect("nothing to join during a rollback");
                service
                    .join_restore_network("postgres-restored")
                    .await
                    .expect("the restore's network is back");
            },
        )
        .await;

    let containers: Vec<_> = network
        .steps()
        .await
        .into_iter()
        .map(|(_, container, _)| container)
        .collect();
    assert_eq!(
        containers,
        vec![
            "postgres-restored".to_string(),
            "postgres-restored".to_string()
        ]
    );
}

/// A container that cannot join fails the restore with the container and
/// the reason, and the network is still forgotten afterwards.
#[tokio::test]
async fn a_container_that_cannot_join_fails_the_restore_saying_why() {
    let service = unreachable_docker_service("restore-network-refused");
    let network = Arc::new(RecordingRestoreNetwork {
        refuse: Some("no such network".to_string()),
        ..Default::default()
    });

    let error = service
        .with_restore_network(
            Some(network.clone() as Arc<dyn crate::externalsvc::RestoreContainerNetwork>),
            service.attach_restore_network("postgres-copy"),
        )
        .await
        .expect_err("the attach was refused");

    let message = error.to_string();
    assert!(message.contains("postgres-copy"), "{message}");
    assert!(message.contains("overlay network"), "{message}");
    assert!(message.contains("is not set up on this host"), "{message}");
    service
        .attach_restore_network("postgres-copy")
        .await
        .expect("forgotten after a failed restore too");
    assert_eq!(network.steps().await.len(), 1);
}

/// Reported: the container a new-service restore created on the control
/// plane was never attached to the overlay, so it could not reach the
/// backup's store on a worker. It is attached once created and before it
/// starts (a container rebuilt after the data swap starts straight into
/// recovery, which fetches WAL from the store), and the restore waits for
/// its routes once it runs.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn a_restore_container_joins_its_network_before_it_starts() {
    let docker = match Docker::connect_with_local_defaults() {
        Ok(d) => d,
        Err(_) => {
            println!("Docker not available, skipping");
            return;
        }
    };
    if docker.ping().await.is_err() {
        println!("Docker not available, skipping");
        return;
    }
    let docker = Arc::new(docker);
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let service = PostgresService::new(format!("restore-net-{}", &suffix[..8]), docker.clone());
    let network = Arc::new(RecordingRestoreNetwork {
        docker: Some(docker.clone()),
        ..Default::default()
    });
    let port = find_available_port(5432).expect("an OS-bindable port should exist");
    let config = ServiceConfig {
        name: service.name.clone(),
        service_type: ServiceType::Postgres,
        version: None,
        parameters: serde_json::json!({
            "host": "localhost",
            "port": port.to_string(),
            "database": "testdb",
            "username": "testuser",
            "password": "testpass123",
            "max_connections": 100,
            "ssl_mode": "disable",
            "docker_image": "gotempsh/postgres-walg:18-bookworm"
        }),
    };

    let created = service
        .with_restore_network(
            Some(network.clone() as Arc<dyn crate::externalsvc::RestoreContainerNetwork>),
            service.init(config),
        )
        .await;
    let steps = network.steps().await;
    let container = service.get_container_name();
    let _ = service.remove().await;
    created.expect("the restore's container is created");

    assert_eq!(
        steps,
        vec![
            (
                "attach".to_string(),
                container.clone(),
                Some("created".to_string())
            ),
            (
                "await_routes".to_string(),
                container,
                Some("running".to_string())
            ),
        ],
        "attached while created, routes awaited once running"
    );
}

/// CodeRabbit on #2305: an imported container is started again, not
/// rebuilt, after the data swap. It starts straight into recovery too, so
/// it joins the restore's network before it starts and its routes (and the
/// marker its recovery waits for) are confirmed before Temps waits for its
/// health.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn an_imported_container_restarted_by_a_restore_rejoins_its_network() {
    let docker = match Docker::connect_with_local_defaults() {
        Ok(d) => d,
        Err(_) => {
            println!("Docker not available, skipping");
            return;
        }
    };
    if docker.ping().await.is_err() {
        println!("Docker not available, skipping");
        return;
    }
    let docker = Arc::new(docker);
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let service = PostgresService::new(format!("restore-imp-{}", &suffix[..8]), docker.clone());
    let port = find_available_port(5432).expect("an OS-bindable port should exist");
    let config = ServiceConfig {
        name: service.name.clone(),
        service_type: ServiceType::Postgres,
        version: None,
        parameters: serde_json::json!({
            "host": "localhost",
            "port": port.to_string(),
            "database": "testdb",
            "username": "testuser",
            "password": "testpass123",
            "max_connections": 100,
            "ssl_mode": "disable",
            "docker_image": "gotempsh/postgres-walg:18-bookworm"
        }),
    };

    let outcome = async {
        service
            .init(config)
            .await
            .map_err(|e| format!("init: {e}"))?;
        let container = service.get_container_name();
        // From here on the service treats the container as imported: the
        // operator's, started again rather than rebuilt.
        if let Some(config) = service.config.write().await.as_mut() {
            config.container_name = Some(container.clone());
        }
        docker
            .stop_container(
                &container,
                None::<bollard::query_parameters::StopContainerOptions>,
            )
            .await
            .map_err(|e| format!("stop: {e}"))?;

        let network = Arc::new(RecordingRestoreNetwork {
            docker: Some(docker.clone()),
            ..Default::default()
        });
        service
            .with_restore_network(
                Some(network.clone() as Arc<dyn crate::externalsvc::RestoreContainerNetwork>),
                service.start(),
            )
            .await
            .map_err(|e| format!("start: {e}"))?;
        Ok::<_, String>((container, network.steps().await))
    }
    .await;
    if let Some(config) = service.config.write().await.as_mut() {
        config.container_name = None;
    }
    let _ = service.remove().await;
    let (container, steps) = outcome.expect("the imported container restarts");

    assert_eq!(
        steps,
        vec![
            (
                "attach".to_string(),
                container.clone(),
                Some("exited".to_string())
            ),
            (
                "await_routes".to_string(),
                container,
                Some("running".to_string())
            ),
        ],
        "attached while stopped, routes awaited once running"
    );
}

/// A restore whose container could not join its network leaves that
/// container created but never started. Removing the service (what a failed
/// restore does) must remove it and its volume all the same: Docker answers
/// "already stopped" to the stop that comes first.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn a_container_that_never_started_is_removed_with_its_volume() {
    let docker = match Docker::connect_with_local_defaults() {
        Ok(d) => d,
        Err(_) => {
            println!("Docker not available, skipping");
            return;
        }
    };
    if docker.ping().await.is_err() {
        println!("Docker not available, skipping");
        return;
    }
    let docker = Arc::new(docker);
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let service = PostgresService::new(format!("restore-gone-{}", &suffix[..8]), docker.clone());
    let network = Arc::new(RecordingRestoreNetwork {
        refuse: Some("no such network".to_string()),
        ..Default::default()
    });
    let port = find_available_port(5432).expect("an OS-bindable port should exist");
    let config = ServiceConfig {
        name: service.name.clone(),
        service_type: ServiceType::Postgres,
        version: None,
        parameters: serde_json::json!({
            "host": "localhost",
            "port": port.to_string(),
            "database": "testdb",
            "username": "testuser",
            "password": "testpass123",
            "max_connections": 100,
            "ssl_mode": "disable",
            "docker_image": "gotempsh/postgres-walg:18-bookworm"
        }),
    };

    let created = service
        .with_restore_network(
            Some(network as Arc<dyn crate::externalsvc::RestoreContainerNetwork>),
            service.init(config),
        )
        .await;
    assert!(created.is_err(), "the attach was refused");
    let container = service.get_container_name();
    let state = docker
        .inspect_container(&container, None::<InspectContainerOptions>)
        .await
        .ok()
        .and_then(|c| c.state)
        .and_then(|s| s.status)
        .map(|s| s.to_string());
    let removed = service.remove().await;
    let container_left = docker
        .inspect_container(&container, None::<InspectContainerOptions>)
        .await
        .is_ok();
    let [volume] = postgres_volume_names(&service.name);
    let volume_left = docker.inspect_volume(&volume).await.is_ok();
    if container_left || volume_left {
        let _ = docker
            .remove_container(
                &container,
                Some(bollard::query_parameters::RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;
        let _ = docker
            .remove_volume(
                &volume,
                None::<bollard::query_parameters::RemoveVolumeOptions>,
            )
            .await;
    }

    assert_eq!(state.as_deref(), Some("created"), "it never started");
    removed.expect("removing a container that never started succeeds");
    assert!(!container_left, "the container {container} was left behind");
    assert!(!volume_left, "the volume {volume} was left behind");
}

#[test]
fn a_failed_health_wait_carries_the_containers_state_and_last_log_lines() {
    let stopped = crate::externalsvc::restore_container_state::StoppedContainer {
        status: "restarting".to_string(),
        exit_code: Some(1),
        restarts: 3,
    };
    let message = container_health_message(
        "PostgreSQL container 'orders' health check timed out after 90s".to_string(),
        Some((
            stopped,
            "FATAL:  could not load server certificate file \"/missing/server.crt\"".to_string(),
        )),
    );
    assert_eq!(
        message,
        "PostgreSQL container 'orders' health check timed out after 90s: the container is \
         restarting, last exit code 1, restarted 3 times while Temps waited for it; its last \
         log lines:\nFATAL:  could not load server certificate file \"/missing/server.crt\""
    );
    // A container that is serving but not healthy yet adds nothing.
    assert_eq!(
        container_health_message("timed out".to_string(), None),
        "timed out"
    );
}

/// A PostgreSQL container that refuses to start (here: TLS on, naming a
/// certificate that is not there) under a restart policy never exits: the
/// health wait used to end with a bare timeout. It now reports the
/// server's own error.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn a_crash_looping_container_fails_the_health_wait_with_its_startup_error() {
    use bollard::models::{
        ContainerCreateBody, HealthConfig, HostConfig, RestartPolicy, RestartPolicyNameEnum,
    };
    use bollard::query_parameters::{
        CreateContainerOptionsBuilder, CreateImageOptionsBuilder, RemoveContainerOptions,
        StartContainerOptions,
    };
    use futures::StreamExt;

    let docker = match Docker::connect_with_local_defaults() {
        Ok(d) => d,
        Err(_) => {
            println!("Docker not available, skipping");
            return;
        }
    };
    if docker.ping().await.is_err() {
        println!("Docker not available, skipping");
        return;
    }
    let Some(image) = super::super::config::default_docker_image() else {
        panic!("no default image");
    };
    if docker.inspect_image(&image).await.is_err() {
        let (repo, tag) = image.rsplit_once(':').unwrap_or((&image, "latest"));
        let mut pull = docker.create_image(
            Some(
                CreateImageOptionsBuilder::new()
                    .from_image(repo)
                    .tag(tag)
                    .build(),
            ),
            None,
            None,
        );
        while let Some(step) = pull.next().await {
            if let Err(e) = step {
                println!("Cannot pull {image}, skipping: {e}");
                return;
            }
        }
    }

    let name = format!(
        "health-crash-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let docker = Arc::new(docker);
    struct Remove(Arc<Docker>, String);
    impl Drop for Remove {
        fn drop(&mut self) {
            let docker = self.0.clone();
            let name = self.1.clone();
            let _ = std::thread::spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                runtime.block_on(async move {
                    let _ = docker
                        .remove_container(
                            &name,
                            Some(RemoveContainerOptions {
                                force: true,
                                v: true,
                                ..Default::default()
                            }),
                        )
                        .await;
                });
            })
            .join();
        }
    }
    let _remove = Remove(docker.clone(), name.clone());
    docker
        .create_container(
            Some(CreateContainerOptionsBuilder::new().name(&name).build()),
            ContainerCreateBody {
                image: Some(image.clone()),
                cmd: Some(
                    [
                        "postgres",
                        "-c",
                        "ssl=on",
                        "-c",
                        "ssl_cert_file=/var/lib/postgresql/missing/server.crt",
                        "-c",
                        "ssl_key_file=/var/lib/postgresql/missing/server.key",
                    ]
                    .map(String::from)
                    .to_vec(),
                ),
                env: Some(vec!["POSTGRES_PASSWORD=health-crash-test".to_string()]),
                healthcheck: Some(HealthConfig {
                    test: Some(
                        ["CMD-SHELL", "pg_isready -U postgres"]
                            .map(String::from)
                            .to_vec(),
                    ),
                    interval: Some(1_000_000_000),
                    timeout: Some(1_000_000_000),
                    retries: Some(3),
                    ..Default::default()
                }),
                host_config: Some(HostConfig {
                    restart_policy: Some(RestartPolicy {
                        name: Some(RestartPolicyNameEnum::ALWAYS),
                        maximum_retry_count: None,
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    docker
        .start_container(&name, None::<StartContainerOptions>)
        .await
        .unwrap();

    let service = PostgresService::new("health-crash-test".to_string(), docker.clone());
    let error = service
        .wait_for_container_health_within(&docker, &name, Duration::from_secs(30))
        .await
        .expect_err("a server that cannot start is never healthy")
        .to_string();
    assert!(error.contains("its last log lines"), "{error}");
    assert!(
        error.contains("could not load server certificate file"),
        "{error}"
    );
}
