// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Tests for [`super`].

use super::*;
use crate::docker::test_support::create_test_docker_runtime;
use crate::docker::DockerRuntime;
use crate::BuilderError;
use crate::{
    ContainerLogConfig, DeployRequest, PortMapping, Protocol, ResourceLimits, RestartPolicy,
};
use serial_test::serial;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

/// Removing a deployment container keeps its anonymous volumes (an image's
/// `VOLUME /data` can hold application data an operator recovers) and
/// removes only the volume its uploaded secrets lived in, when it carries
/// Temps' secrets label.
#[tokio::test]
async fn removal_keeps_data_volumes_and_removes_only_the_secrets_volume() {
    for (labelled, removed) in [(true, true), (false, false)] {
        let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/app-1/json",
            200,
            serde_json::json!({
                "Id": "app-1-id",
                "Name": "/app-1",
                "Mounts": [
                    { "Type": "volume", "Name": "secretsvol", "Destination": "/run/secrets" },
                    { "Type": "volume", "Name": "datavol", "Destination": "/data" },
                ],
            }),
        );
        let labels = if labelled {
            serde_json::json!({ temps_workload_docker::secrets::SECRETS_VOLUME_LABEL: "true" })
        } else {
            serde_json::json!({})
        };
        fake.respond(
            temps_docker_capture::Method::GET,
            "/volumes/secretsvol",
            200,
            serde_json::json!({
                "Name": "secretsvol", "Driver": "local", "Mountpoint": "/x", "Scope": "local",
                "Labels": labels, "Options": {},
            }),
        );
        fake.respond(
            temps_docker_capture::Method::DELETE,
            "/volumes/secretsvol",
            204,
            serde_json::Value::Null,
        );
        fake.respond(
            temps_docker_capture::Method::DELETE,
            "/containers/app-1",
            204,
            serde_json::Value::Null,
        );
        let runtime =
            DockerRuntime::new(Arc::new(fake.docker()), false, "test-network".to_string());

        crate::ContainerDeployer::remove_container(&runtime, "app-1")
            .await
            .unwrap();

        let calls = fake.calls();
        let delete = calls
            .iter()
            .find(|call| call.method == "DELETE" && call.path == "/containers/app-1")
            .expect("the container was removed");
        assert!(!delete.query.contains("v=true"), "{delete}");
        let deleted: Vec<&str> = calls
            .iter()
            .filter(|call| call.method == "DELETE" && call.path.starts_with("/volumes/"))
            .map(|call| call.path.as_str())
            .collect();
        if removed {
            assert_eq!(deleted, vec!["/volumes/secretsvol"]);
        } else {
            assert!(deleted.is_empty(), "{deleted:?}");
        }
    }
}

/// A removal whose inspect fails (other than "no such container") removes
/// nothing: once the container is gone, nothing names its secrets volume.
#[tokio::test]
async fn a_failed_inspect_removes_nothing() {
    let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
    fake.respond(
        temps_docker_capture::Method::GET,
        "/containers/app-1/json",
        500,
        serde_json::json!({ "message": "daemon busy" }),
    );
    let runtime = DockerRuntime::new(Arc::new(fake.docker()), false, "test-network".to_string());

    let error = crate::ContainerDeployer::remove_container(&runtime, "app-1")
        .await
        .expect_err("not removed");

    assert!(error.to_string().contains("retry the removal"), "{error}");
    assert!(
        !fake.calls().iter().any(|call| call.method == "DELETE"),
        "{:?}",
        fake.calls()
    );
}

/// Removing a deployment also removes the secrets directories its earlier,
/// interrupted attempts left; never one a container mounts, one written
/// moments ago, or another deployment's whose name starts with this one's.
#[tokio::test]
async fn removal_clears_secret_dirs_interrupted_attempts_left() {
    let root = tempfile::tempdir().unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let dir = |name: &str, aged: bool| {
        let path = root.path().join(name);
        std::fs::create_dir(&path).unwrap();
        if aged {
            std::fs::File::open(&path)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        path
    };
    let stranded = dir("app-1-creating-aa01", true);
    let mounted = dir("app-1-creating-bb02", true);
    let fresh = dir("app-1-creating-cc03", false);
    let other = dir("app-1-creating-worker-creating-dd04", true);
    // The removed deployment's own secrets, which its container mounts.
    let own = dir("app-1-creating-ee05", false);

    let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
    fake.respond(
        temps_docker_capture::Method::GET,
        "/containers/app-1/json",
        200,
        serde_json::json!({
            "Id": "app-1-id",
            "Name": "/app-1",
            "Mounts": [{ "Type": "bind", "Source": own.display().to_string(), "Destination": "/run/secrets" }],
        }),
    );
    fake.respond(
        temps_docker_capture::Method::GET,
        "/containers/json",
        200,
        serde_json::json!([{
            "Id": "another",
            "Names": ["/app-1-next"],
            "Mounts": [{ "Source": mounted.display().to_string(), "Destination": "/run/secrets" }],
        }]),
    );
    fake.respond(
        temps_docker_capture::Method::DELETE,
        "/containers/app-1",
        204,
        serde_json::Value::Null,
    );
    let runtime = DockerRuntime::new(Arc::new(fake.docker()), false, "test-network".to_string())
        .with_secrets_root(root.path());

    crate::ContainerDeployer::remove_container(&runtime, "app-1")
        .await
        .unwrap();

    assert!(
        !stranded.exists(),
        "the interrupted attempt's directory goes"
    );
    assert!(mounted.exists(), "a mounted directory stays");
    assert!(fresh.exists(), "a directory written moments ago stays");
    assert!(other.exists(), "another deployment's directory stays");
    assert!(!own.exists(), "the removed deployment's own secrets go");
}

/// Only Docker's 404 reports a container as gone. Callers record
/// `ContainerNotFound` as confirmed removal, so any other inspect failure
/// has to stay an error.
fn blkio(op: &str, value: u64) -> bollard::models::ContainerBlkioStatEntry {
    bollard::models::ContainerBlkioStatEntry {
        major: Some(8),
        minor: Some(0),
        op: Some(op.to_string()),
        value: Some(value),
    }
}

#[test]
fn block_io_sums_reads_and_writes_across_devices_and_cgroup_versions() {
    // cgroup v1 capitalises the operation, v2 does not; two devices.
    let entries = [
        blkio("Read", 100),
        blkio("Write", 40),
        blkio("read", 11),
        blkio("write", 2),
        blkio("Sync", 999),
        blkio("Total", 999),
    ];
    assert_eq!(block_io_bytes(&entries), (111, 42));
    assert_eq!(block_io_bytes(&[]), (0, 0));
}

#[test]
fn block_io_saturates_instead_of_wrapping() {
    let entries = [blkio("Read", u64::MAX), blkio("Read", 5)];
    assert_eq!(block_io_bytes(&entries).0, u64::MAX);
}

/// A daemon that records each request line and answers `204 No Content`,
/// after `delay` for a container stop (the daemon only answers a stop once the
/// container has exited).
async fn recording_stop_daemon(
    delay: std::time::Duration,
    client_timeout_secs: u64,
) -> (bollard::Docker, Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let recorder = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let recorder = recorder.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buffer = [0_u8; 4096];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match socket.read(&mut buffer).await {
                        Ok(0) | Err(_) => return,
                        Ok(read) => request.extend_from_slice(&buffer[..read]),
                    }
                }
                let line = String::from_utf8_lossy(&request)
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_string();
                if line.contains("/stop") {
                    tokio::time::sleep(delay).await;
                }
                recorder.lock().unwrap().push(line);
                let _ = socket
                    .write_all(b"HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n")
                    .await;
            });
        }
    });
    let docker = bollard::Docker::connect_with_http(
        &format!("http://{address}"),
        client_timeout_secs,
        bollard::API_DEFAULT_VERSION,
    )
    .unwrap();
    (docker, seen)
}

/// #1806: the project's stop timeout reaches Docker as the stop's `t`, and a
/// stop that names none keeps the 10 s it always had.
#[tokio::test]
async fn graceful_stop_sends_the_requested_grace_period_to_docker() {
    let (docker, seen) = recording_stop_daemon(std::time::Duration::ZERO, 120).await;
    let runtime = DockerRuntime::new(Arc::new(docker), false, "temps-test-network".to_string());

    runtime
        .stop_container_with_grace("old-replica", std::time::Duration::from_secs(45))
        .await
        .expect("stop succeeds");
    runtime
        .stop_container("other-replica")
        .await
        .expect("stop succeeds");

    let seen = seen.lock().unwrap().clone();
    assert!(
        seen.iter()
            .any(|line| line.contains("/containers/old-replica/stop") && line.contains("t=45")),
        "{seen:?}"
    );
    assert!(
        seen.iter()
            .any(|line| line.contains("/containers/other-replica/stop") && line.contains("t=10")),
        "{seen:?}"
    );
}

/// A container that drains for longer than the client's own timeout must not
/// fail the stop while it is still finishing requests.
#[tokio::test]
async fn graceful_stop_outlasts_the_shared_client_timeout() {
    // A 1 s client timeout stands in for bollard's 120 s default.
    let (docker, _) = recording_stop_daemon(std::time::Duration::from_secs(2), 1).await;
    let runtime = DockerRuntime::new(Arc::new(docker), false, "temps-test-network".to_string());

    runtime
        .stop_container_with_grace("draining", std::time::Duration::from_secs(5))
        .await
        .expect("a stop within its grace period must not hit the client timeout");
}

#[test]
fn stop_request_client_covers_the_grace_period_and_leaves_the_shared_client_alone() {
    let docker =
        bollard::Docker::connect_with_http("http://127.0.0.1:9", 120, bollard::API_DEFAULT_VERSION)
            .unwrap();
    let short = stop_request_client(&docker, std::time::Duration::from_secs(10));
    assert_eq!(short.timeout(), std::time::Duration::from_secs(120));
    let long = stop_request_client(&docker, std::time::Duration::from_secs(1800));
    assert_eq!(long.timeout(), std::time::Duration::from_secs(1860));
    assert_eq!(docker.timeout(), std::time::Duration::from_secs(120));
    assert_eq!(
        stop_grace_seconds(std::time::Duration::from_secs(u64::MAX)),
        i32::MAX
    );
}

#[test]
fn only_a_docker_404_makes_a_failed_stop_read_as_not_found() {
    let missing = stop_error(
        "abc123",
        bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            message: "No such container: abc123".to_string(),
        },
    );
    assert!(
        matches!(&missing, DeployerError::ContainerNotFound(message) if message.contains("abc123")),
        "{missing:?}"
    );

    for error in [
        bollard::errors::Error::DockerResponseServerError {
            status_code: 500,
            message: "context deadline exceeded".to_string(),
        },
        bollard::errors::Error::RequestTimeoutError,
    ] {
        let failed = stop_error("abc123", error);
        assert!(
            matches!(&failed, DeployerError::Other(message) if message.contains("abc123")),
            "{failed:?}"
        );
    }
}

#[test]
fn only_a_docker_404_reports_a_container_as_not_found() {
    let missing = inspect_error(
        "abc123",
        bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            message: "No such container: abc123".to_string(),
        },
    );
    assert!(
        matches!(&missing, DeployerError::ContainerNotFound(message) if message.contains("abc123")),
        "{missing:?}"
    );

    for error in [
        bollard::errors::Error::DockerResponseServerError {
            status_code: 500,
            message: "context deadline exceeded".to_string(),
        },
        bollard::errors::Error::RequestTimeoutError,
    ] {
        let failed = inspect_error("abc123", error);
        assert!(
            matches!(&failed, DeployerError::Other(message) if message.contains("abc123")),
            "{failed:?}"
        );
    }
}

#[test]
fn inspected_ports_preserve_every_interface_binding() {
    let ports = HashMap::from([(
        "3000/tcp".to_string(),
        Some(vec![
            bollard::models::PortBinding {
                host_ip: Some("127.0.0.1".to_string()),
                host_port: Some("32001".to_string()),
            },
            bollard::models::PortBinding {
                host_ip: Some("0.0.0.0".to_string()),
                host_port: Some("32002".to_string()),
            },
        ]),
    )]);

    let mappings = parse_inspected_port_mappings(ports);

    assert_eq!(mappings.len(), 2);
    assert!(mappings.iter().any(|mapping| {
        mapping.host_ip.as_deref() == Some("127.0.0.1") && mapping.host_port == 32001
    }));
    assert!(mappings.iter().any(|mapping| {
        mapping.host_ip.as_deref() == Some("0.0.0.0") && mapping.host_port == 32002
    }));
}

#[tokio::test]
#[serial]
async fn test_container_lifecycle() {
    match create_test_docker_runtime().await {
        Ok(runtime) => {
            // First ensure we have an image to work with (alpine is usually available)
            let deploy_request = DeployRequest {
                image_name: "alpine:latest".to_string(),
                container_name: "lifecycle-test".to_string(),
                environment_vars: {
                    let mut env = HashMap::new();
                    env.insert("TEST_VAR".to_string(), "test_value".to_string());
                    env
                },
                secrets: HashMap::new(),
                port_mappings: vec![],
                network_name: None,
                extra_networks: Vec::new(),
                resource_limits: ResourceLimits {
                    cpu_limit: Some(0.5),
                    memory_limit_mb: Some(64),
                    disk_limit_mb: Some(256),
                },
                restart_policy: RestartPolicy::Never,
                log_path: PathBuf::from("/tmp/lifecycle-test.log"),
                command: Some(vec!["sleep".to_string(), "30".to_string()]),
                entrypoint: None,
                log_config: Some(ContainerLogConfig::app_default()),
                labels: HashMap::new(),
                project_slug: None,
                control_plane_grants_socket: false,
                allowed_capabilities: Vec::new(),
            };

            let deploy_result = runtime.deploy_container(deploy_request).await;

            match deploy_result {
                Ok(deploy_info) => {
                    println!("✅ Container deployed: {}", deploy_info.container_name);

                    // Test container operations
                    let container_id = &deploy_info.container_id;

                    // Test getting container info
                    if let Ok(info) = runtime.get_container_info(container_id).await {
                        println!("📋 Container info: {:?}", info.status);
                    }

                    // Test pause/resume
                    if let Ok(()) = runtime.pause_container(container_id).await {
                        println!("⏸️  Container paused");
                    }

                    if let Ok(()) = runtime.resume_container(container_id).await {
                        println!("▶️  Container resumed");
                    }

                    // Test stop
                    if let Ok(()) = runtime.stop_container(container_id).await {
                        println!("⏹️  Container stopped");
                    }

                    // Test remove
                    if let Ok(()) = runtime.remove_container(container_id).await {
                        println!("🗑️  Container removed");
                    }

                    println!("✅ Container lifecycle test completed");
                }
                Err(e) => {
                    println!("🔧 Container deployment failed (may be expected): {}", e);
                }
            }
        }
        Err(e) => {
            println!("🔧 Docker not available: {}", e);
        }
    }
}

/// Empirical proof of the "no limit unless opted in" contract: a deploy
/// with `cpu_limit: None` / `memory_limit_mb: None` must produce a Docker
/// container whose `HostConfig.NanoCpus` and `Memory` are 0 (unset =
/// uncapped), and an explicit limit must actually reach Docker. Inspects
/// the live container via bollard rather than trusting the request struct.
#[tokio::test]
#[serial]
async fn test_resource_limits_none_means_uncapped() {
    let runtime = match create_test_docker_runtime().await {
        Ok(r) => r,
        Err(e) => {
            println!("🔧 Docker not available, skipping: {}", e);
            return;
        }
    };
    let docker = match Docker::connect_with_local_defaults() {
        Ok(d) => d,
        Err(e) => {
            println!("🔧 Docker not available, skipping: {}", e);
            return;
        }
    };
    if docker.ping().await.is_err() {
        println!("🔧 Docker ping failed, skipping");
        return;
    }

    let base = |name: &str, limits: ResourceLimits| DeployRequest {
        image_name: "alpine:latest".to_string(),
        container_name: name.to_string(),
        environment_vars: HashMap::new(),
        secrets: HashMap::new(),
        port_mappings: vec![],
        network_name: None,
        extra_networks: Vec::new(),
        resource_limits: limits,
        restart_policy: RestartPolicy::Never,
        log_path: PathBuf::from(format!("/tmp/{}.log", name)),
        command: Some(vec!["sleep".to_string(), "30".to_string()]),
        entrypoint: None,
        log_config: Some(ContainerLogConfig::app_default()),
        labels: HashMap::new(),
        project_slug: None,
        control_plane_grants_socket: false,
        allowed_capabilities: Vec::new(),
    };

    let inspect_caps = |id: String| {
        let docker = docker.clone();
        async move {
            let i = docker
                .inspect_container(
                    &id,
                    None::<bollard::query_parameters::InspectContainerOptions>,
                )
                .await
                .expect("inspect");
            let hc = i.host_config.expect("host_config");
            (hc.nano_cpus.unwrap_or(0), hc.memory.unwrap_or(0))
        }
    };

    // --- Case 1: no limits configured -> container must be UNCAPPED ---
    let uncapped_name = "temps-rl-uncapped-test";
    let _ = runtime.remove_container(uncapped_name).await;
    let info = runtime
        .deploy_container(base(
            uncapped_name,
            ResourceLimits {
                cpu_limit: None,
                memory_limit_mb: None,
                disk_limit_mb: None,
            },
        ))
        .await
        .expect("deploy uncapped");
    let (nano_cpus, memory) = inspect_caps(info.container_id.clone()).await;
    let _ = runtime.remove_container(&info.container_id).await;
    println!(
        "UNCAPPED deploy -> NanoCpus={} Memory={} (both must be 0)",
        nano_cpus, memory
    );
    assert_eq!(
        nano_cpus, 0,
        "None cpu_limit leaked a CPU cap into the container ({})",
        nano_cpus
    );
    assert_eq!(
        memory, 0,
        "None memory_limit_mb leaked a memory cap into the container ({})",
        memory
    );

    // --- Case 2 (control): explicit limits MUST reach Docker ---
    let capped_name = "temps-rl-capped-test";
    let _ = runtime.remove_container(capped_name).await;
    let info = runtime
        .deploy_container(base(
            capped_name,
            ResourceLimits {
                cpu_limit: Some(0.5),
                memory_limit_mb: Some(64),
                disk_limit_mb: None,
            },
        ))
        .await
        .expect("deploy capped");
    let (nano_cpus, memory) = inspect_caps(info.container_id.clone()).await;
    let _ = runtime.remove_container(&info.container_id).await;
    println!(
        "CAPPED deploy -> NanoCpus={} Memory={} (expect 500000000 / 67108864)",
        nano_cpus, memory
    );
    assert_eq!(nano_cpus, 500_000_000, "explicit 0.5 CPU not applied");
    assert_eq!(memory, 64 * 1024 * 1024, "explicit 64MB not applied");
}

fn labelled_request(container_name: &str, deploy_id: Option<&str>) -> DeployRequest {
    DeployRequest {
        image_name: "alpine:latest".to_string(),
        container_name: container_name.to_string(),
        environment_vars: HashMap::new(),
        secrets: HashMap::new(),
        port_mappings: vec![],
        network_name: None,
        extra_networks: Vec::new(),
        resource_limits: ResourceLimits {
            cpu_limit: None,
            memory_limit_mb: None,
            disk_limit_mb: None,
        },
        restart_policy: RestartPolicy::Never,
        log_path: PathBuf::from(format!("/tmp/{container_name}.log")),
        command: Some(vec!["sleep".to_string(), "30".to_string()]),
        entrypoint: None,
        log_config: Some(ContainerLogConfig::app_default()),
        labels: deploy_id
            .map(|id| HashMap::from([(TEMPS_DEPLOY_ID_LABEL.to_string(), id.to_string())]))
            .unwrap_or_default(),
        project_slug: None,
        control_plane_grants_socket: false,
        allowed_capabilities: Vec::new(),
    }
}

fn existing(deploy_id: Option<&str>) -> NamedContainer {
    NamedContainer {
        id: "existing-container".to_string(),
        labels: deploy_id
            .map(|id| HashMap::from([(TEMPS_DEPLOY_ID_LABEL.to_string(), id.to_string())]))
            .unwrap_or_default(),
    }
}

/// Two deployments given the same name must not remove each other's
/// containers: only a retry of the same deployment, or a container no
/// deployment owns, may be replaced.
#[test]
fn only_the_same_deployment_may_replace_a_named_container() {
    let request = labelled_request("app-5", Some("42"));

    assert!(ensure_replaceable(&request, &existing(Some("42"))).is_ok());
    assert!(ensure_replaceable(&request, &existing(Some(" 42 "))).is_ok());
    assert!(ensure_replaceable(&request, &existing(None)).is_ok());
    assert!(ensure_replaceable(&request, &existing(Some("  "))).is_ok());

    let error = ensure_replaceable(&request, &existing(Some("41")))
        .expect_err("another deployment's container must not be replaced");
    assert!(
        matches!(
            &error,
            DeployerError::ContainerNameOwnedByAnotherDeployment(conflict)
                if **conflict == ContainerNameConflict {
                    container_name: "app-5".to_string(),
                    existing_container_id: "existing-container".to_string(),
                    existing_deployment_id: "41".to_string(),
                    requested_deployment: "42".to_string(),
                }
        ),
        "{error:?}"
    );
    let message = error.to_string();
    assert!(
        message.contains("app-5") && message.contains("41") && message.contains("42"),
        "{message}"
    );

    // A request that names no deployment cannot claim a deployment's container.
    let unlabelled = labelled_request("app-5", None);
    let error = ensure_replaceable(&unlabelled, &existing(Some("41")))
        .expect_err("an unlabelled request must not replace a deployment's container");
    assert!(error.to_string().contains("<none>"), "{error}");
}

/// End to end against Docker: a deploy for one deployment that reuses another
/// deployment's container name fails and leaves that container in place; a
/// retry of the owning deployment still replaces its own stale container.
#[tokio::test]
#[serial]
async fn deploy_refuses_to_replace_another_deployments_container() {
    let runtime = match create_test_docker_runtime().await {
        Ok(runtime) => runtime,
        Err(e) => {
            println!("Docker not available, skipping: {e}");
            return;
        }
    };
    let name = format!("temps-name-owner-test-{}", uuid::Uuid::new_v4().simple());

    let first = runtime
        .deploy_container(labelled_request(&name, Some("1001")))
        .await
        .expect("deploy the first deployment's container");

    let refused = runtime
        .deploy_container(labelled_request(&name, Some("1002")))
        .await;
    let still_there = runtime.find_container_by_name(&name).await;

    // Retrying the owning deployment replaces its own container as before.
    let retried = runtime
        .deploy_container(labelled_request(&name, Some("1001")))
        .await;

    // Clean up before asserting so a failure leaves nothing behind.
    if let Ok(retried) = &retried {
        let _ = runtime.remove_container(&retried.container_id).await;
    }
    let _ = runtime.remove_container(&first.container_id).await;

    let error = refused.expect_err("another deployment's container must not be replaced");
    assert!(
        matches!(
            &error,
            DeployerError::ContainerNameOwnedByAnotherDeployment(conflict)
                if conflict.existing_deployment_id == "1001"
        ),
        "{error:?}"
    );
    assert_eq!(
        still_there.expect("look up the first container"),
        Some(first.container_id.clone()),
        "the first deployment's container must survive the refused deploy"
    );
    let retried = retried.expect("a retry of the same deployment replaces its container");
    assert_ne!(retried.container_id, first.container_id);
}

#[tokio::test]
async fn test_list_containers() {
    match create_test_docker_runtime().await {
        Ok(runtime) => match runtime.list_containers().await {
            Ok(containers) => {
                println!("✅ Found {} containers", containers.len());
                for container in containers.iter().take(3) {
                    println!("  📦 {}: {:?}", container.container_name, container.status);
                }
            }
            Err(e) => {
                println!("🔧 Failed to list containers: {}", e);
            }
        },
        Err(e) => {
            println!("🔧 Docker not available: {}", e);
        }
    }
}

#[tokio::test]
async fn test_resource_limits_validation() {
    let resource_limits = ResourceLimits {
        cpu_limit: Some(2.0),
        memory_limit_mb: Some(512),
        disk_limit_mb: Some(1024),
    };

    // Test that resource limits are properly structured
    assert!(resource_limits.cpu_limit.unwrap() > 0.0);
    assert!(resource_limits.memory_limit_mb.unwrap() > 0);
    assert!(resource_limits.disk_limit_mb.unwrap() > 0);

    println!("✅ Resource limits validation passed");
}

#[tokio::test]
async fn test_port_mapping_validation() {
    let port_mapping = PortMapping {
        host_port: 8080,
        container_port: 80,
        protocol: Protocol::Tcp,
        host_ip: None,
    };

    assert_eq!(port_mapping.host_port, 8080);
    assert_eq!(port_mapping.container_port, 80);
    assert!(matches!(port_mapping.protocol, Protocol::Tcp));

    println!("✅ Port mapping validation passed");
}

#[tokio::test]
async fn test_restart_policy_enum() {
    let policies = [
        RestartPolicy::Never,
        RestartPolicy::Always,
        RestartPolicy::OnFailure,
        RestartPolicy::UnlessStopped,
    ];

    // Just test that all enum variants exist and can be created
    assert_eq!(policies.len(), 4);
    println!("✅ Restart policy enum validation passed");
}

#[tokio::test]
async fn test_error_types() {
    // Test that error types can be created and match properly
    let build_error = BuilderError::BuildFailed("test error".to_string());
    let deploy_error = DeployerError::DeploymentFailed("test deploy error".to_string());

    assert!(matches!(build_error, BuilderError::BuildFailed(_)));
    assert!(matches!(deploy_error, DeployerError::DeploymentFailed(_)));

    println!("✅ Error types validation passed");
}

// ── Container stats helpers ──────────────────────────────────────────────

fn cpu_sample(
    total: u64,
    system: u64,
    online_cpus: u32,
) -> bollard::models::ContainerStatsResponse {
    bollard::models::ContainerStatsResponse {
        cpu_stats: Some(bollard::models::ContainerCpuStats {
            cpu_usage: Some(bollard::models::ContainerCpuUsage {
                total_usage: Some(total),
                ..Default::default()
            }),
            system_cpu_usage: Some(system),
            online_cpus: Some(online_cpus),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// 50% on a 2-CPU host: cpu_delta=1e9 (1s of cpu-time), system_delta=4e9
/// (wall_ticks * cpus). (cpu_delta/system_delta)*online_cpus = 0.25*2 = 50%.
#[test]
fn cpu_percent_50pct_two_cpus() {
    let prev = cpu_sample(0, 0, 2);
    let curr = cpu_sample(1_000_000_000, 4_000_000_000, 2);
    let pct = cpu_percent_from_samples(&curr, &prev).unwrap();
    assert!((pct - 50.0).abs() < 0.01, "expected ~50%, got {pct}");
}

/// A 2-core container fully pinned reads as 200% — we intentionally
/// don't clamp to 100, since the UI shows "x.x% / N cores".
#[test]
fn cpu_percent_fully_pinned_two_cpus_reads_200pct() {
    let prev = cpu_sample(0, 0, 2);
    let curr = cpu_sample(2_000_000_000, 2_000_000_000, 2);
    let pct = cpu_percent_from_samples(&curr, &prev).unwrap();
    assert!((pct - 200.0).abs() < 0.01, "expected ~200%, got {pct}");
}

/// Identical samples (container idle or clock didn't advance) must
/// produce None rather than 0% — the old code returned a spurious
/// near-zero value here, which is what made the UI read "CPU 0.0%".
#[test]
fn cpu_percent_identical_samples_returns_none() {
    let prev = cpu_sample(5_000_000_000, 10_000_000_000, 4);
    let same = cpu_sample(5_000_000_000, 10_000_000_000, 4);
    assert!(cpu_percent_from_samples(&same, &prev).is_none());
}

#[test]
fn cpu_percent_missing_counters_returns_none() {
    let prev = bollard::models::ContainerStatsResponse {
        cpu_stats: Some(bollard::models::ContainerCpuStats {
            cpu_usage: None,
            system_cpu_usage: Some(0),
            online_cpus: Some(1),
            ..Default::default()
        }),
        ..Default::default()
    };
    let curr = cpu_sample(1_000_000_000, 1_000_000_000, 1);
    assert!(cpu_percent_from_samples(&curr, &prev).is_none());
}

fn mem_stats(
    usage: u64,
    limit: u64,
    cache: Option<(&'static str, u64)>,
) -> bollard::models::ContainerMemoryStats {
    let mut stats_map = std::collections::HashMap::new();
    if let Some((key, val)) = cache {
        stats_map.insert(key.to_string(), val);
    }
    bollard::models::ContainerMemoryStats {
        usage: Some(usage),
        limit: Some(limit),
        stats: if cache.is_some() {
            Some(stats_map)
        } else {
            None
        },
        ..Default::default()
    }
}

/// cgroup v2 hosts (Docker Desktop, modern Linux) report reclaimable
/// file pages as `inactive_file`. Subtract it so the number matches
/// `docker stats`.
#[test]
fn memory_usage_subtracts_inactive_file_cgroup_v2() {
    let mem = mem_stats(
        16 * 1024 * 1024 * 1024,
        16 * 1024 * 1024 * 1024,
        Some(("inactive_file", 8 * 1024 * 1024 * 1024)),
    );
    assert_eq!(
        memory_usage_excluding_cache(&mem).unwrap(),
        8 * 1024 * 1024 * 1024
    );
}

/// cgroup v1 surfaces the same data as `cache`. Subtract it.
#[test]
fn memory_usage_subtracts_cache_cgroup_v1() {
    let mem = mem_stats(
        10 * 1024 * 1024 * 1024,
        16 * 1024 * 1024 * 1024,
        Some(("cache", 3 * 1024 * 1024 * 1024)),
    );
    assert_eq!(
        memory_usage_excluding_cache(&mem).unwrap(),
        7 * 1024 * 1024 * 1024
    );
}

/// Hosts that report both should prefer `inactive_file` — matches the
/// Docker CLI exactly and is the more accurate signal.
#[test]
fn memory_usage_prefers_inactive_file_when_both_present() {
    let mut stats_map = std::collections::HashMap::new();
    stats_map.insert("inactive_file".to_string(), 4 * 1024 * 1024 * 1024);
    stats_map.insert("cache".to_string(), 6 * 1024 * 1024 * 1024);
    let mem = bollard::models::ContainerMemoryStats {
        usage: Some(10 * 1024 * 1024 * 1024),
        limit: Some(16 * 1024 * 1024 * 1024),
        stats: Some(stats_map),
        ..Default::default()
    };
    assert_eq!(
        memory_usage_excluding_cache(&mem).unwrap(),
        6 * 1024 * 1024 * 1024
    );
}

/// Without cache info, return raw usage rather than crashing.
#[test]
fn memory_usage_returns_raw_when_no_cache_info() {
    let mem = mem_stats(5 * 1024 * 1024 * 1024, 16 * 1024 * 1024 * 1024, None);
    assert_eq!(
        memory_usage_excluding_cache(&mem).unwrap(),
        5u64 * 1024 * 1024 * 1024
    );
}

/// Defensive: if `cache` is somehow larger than `usage` (sentinel
/// values, stat skew), don't underflow — return raw usage.
#[test]
fn memory_usage_handles_cache_larger_than_usage() {
    let mem = mem_stats(
        1024 * 1024,
        16 * 1024 * 1024 * 1024,
        Some(("cache", 10 * 1024 * 1024 * 1024)),
    );
    assert_eq!(memory_usage_excluding_cache(&mem).unwrap(), 1024 * 1024);
}

mod health_probe_exec_tests {
    use super::*;
    use temps_test_containers::TestContainerExt;
    use testcontainers::{runners::AsyncRunner, GenericImage, ImageExt};

    #[tokio::test]
    async fn health_probe_local_exec_success_failure_output_limit_and_timeout(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let docker = match Docker::connect_with_local_defaults() {
            Ok(docker) => Arc::new(docker),
            Err(error) => {
                eprintln!("Skipping exec integration test: Docker unavailable: {error}");
                return Ok(());
            }
        };
        if docker.ping().await.is_err() {
            eprintln!("Skipping exec integration test: Docker unavailable");
            return Ok(());
        }
        let container = GenericImage::new("alpine", "3.21")
            .with_cmd(["sleep", "300"])
            .with_test_labels()
            .start()
            .await?;
        let runtime = DockerRuntime::new(
            docker.clone(),
            false,
            format!("health-probe-{}", uuid::Uuid::new_v4()),
        );
        let timeout = std::time::Duration::from_secs(5);
        let result = runtime
            .exec_in_container(container.id(), vec!["echo".into(), "ready".into()], timeout)
            .await?;
        assert_eq!(result.exit_code, 0);
        assert!(result.output.contains("ready"));
        assert!(!result.truncated);
        let result = runtime
            .exec_in_container(
                container.id(),
                vec![
                    "sh".into(),
                    "-c".into(),
                    "echo unhealthy >&2; exit 1".into(),
                ],
                timeout,
            )
            .await?;
        assert_eq!(result.exit_code, 1);
        assert!(result.output.contains("unhealthy"));
        let result = runtime
            .exec_in_container(
                container.id(),
                vec!["sh".into(), "-c".into(), "head -c 8192 /dev/zero".into()],
                timeout,
            )
            .await?;
        assert_eq!(result.output.len(), crate::MAX_EXEC_OUTPUT_BYTES);
        assert!(result.truncated);
        // Docker may report an exec launch failure through the API or as
        // exit 126/127. An API failure can stop the candidate for cleanup,
        // so keep it separate from the subsequent timeout assertion.
        let missing_command_container = GenericImage::new("alpine", "3.21")
            .with_cmd(["sleep", "300"])
            .with_test_labels()
            .start()
            .await?;
        match runtime
            .exec_in_container(
                missing_command_container.id(),
                vec!["missing-health-command".into()],
                timeout,
            )
            .await
        {
            Ok(result) => assert!(matches!(result.exit_code, 126 | 127)),
            Err(DeployerError::ExecFailed { .. }) => {}
            Err(error) => return Err(error.into()),
        }
        let result = runtime
            .exec_in_container(
                container.id(),
                vec!["sleep".into(), "60".into()],
                std::time::Duration::from_millis(100),
            )
            .await;
        assert!(matches!(result, Err(DeployerError::ExecTimeout { .. })));
        let mut running = true;
        for _ in 0..20 {
            let info = docker
                .inspect_container(container.id(), None::<InspectContainerOptions>)
                .await?;
            running = info.state.and_then(|state| state.running).unwrap_or(false);
            if !running {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(!running, "timed-out command must not be left running");
        Ok(())
    }
}

mod health_probe_docker_protocol_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const CANDIDATE_ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ProbeScript {
        Complete,
        StallStart,
        StallStream,
        BrokenStream,
        InspectFailed,
        InspectRunning,
        InspectUnknown,
        StartFailed,
        StopFailsOnce,
    }

    #[derive(Default)]
    struct ProbeDockerState {
        started: AtomicBool,
        stopped: AtomicBool,
        inspections: AtomicUsize,
        stop_calls: AtomicUsize,
        restart_calls: AtomicUsize,
        stop_notice: tokio::sync::Notify,
    }

    async fn runtime(
        output: Vec<u8>,
        exit_code: Option<i64>,
        stall: bool,
    ) -> (
        DockerRuntime,
        tokio::task::JoinHandle<()>,
        Arc<ProbeDockerState>,
    ) {
        scripted_runtime(
            output,
            exit_code,
            if stall {
                ProbeScript::StallStart
            } else {
                ProbeScript::Complete
            },
        )
        .await
    }

    async fn scripted_runtime(
        output: Vec<u8>,
        exit_code: Option<i64>,
        script: ProbeScript,
    ) -> (
        DockerRuntime,
        tokio::task::JoinHandle<()>,
        Arc<ProbeDockerState>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(ProbeDockerState::default());
        let state_server = state.clone();
        let task = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let output = output.clone();
                let state = state_server.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0; 1024];
                    loop {
                        let read = socket.read(&mut buffer).await.unwrap();
                        if read == 0 {
                            return;
                        }
                        request.extend_from_slice(&buffer[..read]);
                        if let Some(end) =
                            request.windows(4).position(|window| window == b"\r\n\r\n")
                        {
                            let head = String::from_utf8_lossy(&request[..end]);
                            let length = head
                                .lines()
                                .find_map(|line| {
                                    line.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .and_then(|value| value.trim().parse::<usize>().ok())
                                })
                                .unwrap_or(0);
                            if request.len() >= end + 4 + length {
                                break;
                            }
                        }
                    }
                    let path = String::from_utf8_lossy(&request)
                        .lines()
                        .next()
                        .unwrap()
                        .to_string();
                    if path.contains("/start") {
                        state.started.store(true, Ordering::SeqCst);
                        if matches!(script, ProbeScript::StallStart | ProbeScript::StopFailsOnce) {
                            state.stop_notice.notified().await;
                            return;
                        }
                        if script == ProbeScript::StartFailed {
                            let _ = socket.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").await;
                            return;
                        }
                        socket.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n").await.unwrap();
                        let mut frame = vec![1, 0, 0, 0];
                        if script == ProbeScript::BrokenStream {
                            frame.extend_from_slice(&1024_u32.to_be_bytes());
                            frame.extend_from_slice(b"incomplete output");
                        } else {
                            frame.extend_from_slice(&(output.len() as u32).to_be_bytes());
                            frame.extend_from_slice(&output);
                        }
                        let _ = socket.write_all(&frame).await;
                        if script == ProbeScript::StallStream {
                            state.stop_notice.notified().await;
                        }
                    } else {
                        let mut status = "200 OK";
                        let body = if path.contains("/stop") {
                            assert!(
                                path.contains(&format!("/containers/{CANDIDATE_ID}/stop")),
                                "cleanup must use the immutable ID: {path}"
                            );
                            let call = state.stop_calls.fetch_add(1, Ordering::SeqCst);
                            if script == ProbeScript::StopFailsOnce && call == 0 {
                                status = "500 Internal Server Error";
                                "{}".into()
                            } else {
                                state.stopped.store(true, Ordering::SeqCst);
                                state.stop_notice.notify_waiters();
                                String::new()
                            }
                        } else if path.contains("/restart") {
                            state.restart_calls.fetch_add(1, Ordering::SeqCst);
                            String::new()
                        } else if path.contains("/json") {
                            let prepared = state.inspections.fetch_add(1, Ordering::SeqCst) == 0;
                            if !prepared && script == ProbeScript::InspectFailed {
                                status = "500 Internal Server Error";
                                "{}".into()
                            } else {
                                let running = if !prepared && script == ProbeScript::InspectUnknown
                                {
                                    None
                                } else {
                                    Some(!prepared && script == ProbeScript::InspectRunning)
                                };
                                serde_json::json!({ "ContainerID": CANDIDATE_ID, "Running": running, "ExitCode": exit_code }).to_string()
                            }
                        } else {
                            "{\"Id\":\"health-exec\"}".into()
                        };
                        let response = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                        let _ = socket.write_all(response.as_bytes()).await;
                    }
                    let _ = socket.shutdown().await;
                });
            }
        });
        let docker =
            Arc::new(Docker::connect_with_http(&address, 5, bollard::API_DEFAULT_VERSION).unwrap());
        (
            DockerRuntime::new(docker, false, "unused-test-network".into()),
            task,
            state,
        )
    }

    async fn wait_for_flag(flag: &AtomicBool) {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !flag.load(Ordering::SeqCst) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn health_probe_local_cleanup_survives_outer_deadlines_and_task_cancellation() {
        for script in [
            ProbeScript::StallStart,
            ProbeScript::StallStream,
            ProbeScript::StopFailsOnce,
        ] {
            for abort_task in [false, true] {
                let (runtime, server, state) =
                    scripted_runtime(b"waiting".to_vec(), Some(0), script).await;
                let operation = async move {
                    runtime
                        .exec_in_container(
                            "candidate-alias",
                            vec!["check-worker".into()],
                            std::time::Duration::from_secs(30),
                        )
                        .await
                };
                if abort_task {
                    let task = tokio::spawn(operation);
                    wait_for_flag(&state.started).await;
                    task.abort();
                    assert!(task.await.unwrap_err().is_cancelled());
                } else {
                    assert!(
                        tokio::time::timeout(std::time::Duration::from_millis(50), operation)
                            .await
                            .is_err()
                    );
                }
                wait_for_flag(&state.stopped).await;
                assert_eq!(state.restart_calls.load(Ordering::SeqCst), 0);
                assert_eq!(
                    state.stop_calls.load(Ordering::SeqCst),
                    if script == ProbeScript::StopFailsOnce {
                        2
                    } else {
                        1
                    }
                );
                server.abort();
            }
        }
    }

    #[tokio::test]
    async fn health_probe_local_cleanup_runs_on_ambiguous_start_stream_and_inspect_errors() {
        for script in [
            ProbeScript::StartFailed,
            ProbeScript::BrokenStream,
            ProbeScript::InspectFailed,
            ProbeScript::InspectRunning,
            ProbeScript::InspectUnknown,
        ] {
            let (runtime, server, state) =
                scripted_runtime(b"output".to_vec(), Some(0), script).await;
            let error = runtime
                .exec_in_container(
                    "candidate-alias",
                    vec!["check-worker".into()],
                    std::time::Duration::from_secs(2),
                )
                .await
                .unwrap_err();
            assert!(matches!(error, DeployerError::ExecFailed { .. }));
            wait_for_flag(&state.stopped).await;
            assert_eq!(state.restart_calls.load(Ordering::SeqCst), 0);
            server.abort();
        }
    }

    #[tokio::test]
    async fn health_probe_local_docker_protocol_captures_exit_status_and_truncates_output() {
        for code in [0, 1, 127] {
            let (runtime, server, state) = runtime(vec![b'x'; 8192], Some(code), false).await;
            let result = runtime
                .exec_in_container(
                    "worker-container",
                    vec!["check-worker".into()],
                    std::time::Duration::from_secs(2),
                )
                .await
                .unwrap();
            assert_eq!(result.exit_code, code);
            assert_eq!(result.output.len(), crate::MAX_EXEC_OUTPUT_BYTES);
            assert!(result.truncated);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            assert_eq!(
                state.stop_calls.load(Ordering::SeqCst),
                0,
                "completed commands must disarm candidate cleanup, including nonzero exits"
            );
            server.abort();
        }
        let (runtime, server, _) = runtime(b"ready".to_vec(), None, false).await;
        assert!(runtime
            .exec_in_container(
                "worker-container",
                vec!["check-worker".into()],
                std::time::Duration::from_secs(2)
            )
            .await
            .is_err());
        server.abort();
    }

    #[tokio::test]
    async fn health_probe_local_docker_protocol_enforces_deadline_and_stops_candidate() {
        let (runtime, server, stopped) = runtime(Vec::new(), Some(0), true).await;
        let start = std::time::Instant::now();
        let result = runtime
            .exec_in_container(
                "worker-container",
                vec!["check-worker".into()],
                std::time::Duration::from_millis(50),
            )
            .await;
        assert!(matches!(result, Err(DeployerError::ExecTimeout { .. })));
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
        for _ in 0..20 {
            if stopped.stopped.load(Ordering::Relaxed) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            stopped.stopped.load(Ordering::Relaxed),
            "hung exec cleanup must target the candidate container"
        );
        server.abort();
    }
}

/// A Docker failure while listing or removing images keeps the daemon's own
/// error as the source, rather than flattening it into text.
#[tokio::test]
async fn image_inventory_failures_keep_the_docker_error_as_their_source() {
    use std::error::Error as _;
    let docker =
        bollard::Docker::connect_with_http("http://127.0.0.1:9", 5, bollard::API_DEFAULT_VERSION)
            .unwrap();
    let runtime = DockerRuntime::new(Arc::new(docker), false, "temps-test-network".to_string());

    let listing =
        crate::ContainerDeployer::list_owned_images(&runtime, "install-a.marker-b", 7, None)
            .await
            .expect_err("nothing listens on port 9");
    let DeployerError::ImageInventory { source, .. } = &listing else {
        panic!("expected an inventory error: {listing:?}");
    };
    assert!(
        matches!(
            **source,
            temps_docker_util::DockerUtilError::ImageInventory { .. }
        ),
        "{source:?}"
    );
    assert!(
        listing.source().and_then(|cause| cause.source()).is_some(),
        "the Docker client's error is still in the chain: {listing:?}"
    );

    let too_many: Vec<crate::ImageRemovalRequest> = (0..=crate::MAX_IMAGE_REMOVAL_BATCH)
        .map(|n| crate::ImageRemovalRequest::new(format!("app-{n}:latest"), None))
        .collect();
    let removal = crate::ContainerDeployer::remove_unused_images(&runtime, &too_many)
        .await
        .expect_err("over the batch limit");
    assert!(
        matches!(
            &removal,
            DeployerError::ImageInventory { source, .. }
                if matches!(**source, temps_docker_util::DockerUtilError::ImageBatchTooLarge { .. })
        ),
        "{removal:?}"
    );
}

#[test]
fn start_failure_preserves_container_and_daemon_cause() {
    for cause in ["permission denied", "request timed out"] {
        let error = start_error(
            "candidate-42",
            bollard::errors::Error::DockerResponseServerError {
                status_code: 500,
                message: cause.to_string(),
            },
        );
        let message = error.to_string();
        assert!(message.contains("Failed to start container candidate-42"));
        assert!(message.contains(cause));
    }
}

/// Reading an entrypoint's file capabilities follows its symlinks, and a
/// `..` in the path it is given, the way the kernel does: `..` leaves a
/// directory symlink from its target. The
/// layout only exists inside this test's own container; `/app/real` does
/// not, so a lexical `..` (`/app/entry -> dir/../real` read as `/app/real`)
/// fails instead of reaching `/opt/real`.
#[tokio::test]
async fn file_capabilities_follow_dotdot_through_a_directory_symlink() {
    let Ok(runtime) = create_test_docker_runtime().await else {
        println!("Docker or alpine:latest is unavailable, skipping");
        return;
    };
    let docker = Docker::connect_with_local_defaults().expect("local Docker client");
    let name = format!("temps-test-file-caps-{}", uuid::Uuid::new_v4().simple());
    let created = docker
        .create_container(
            Some(
                bollard::query_parameters::CreateContainerOptionsBuilder::new()
                    .name(&name)
                    .build(),
            ),
            bollard::models::ContainerCreateBody {
                image: Some("alpine:latest".to_string()),
                cmd: Some(vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    "mkdir -p /opt/bin /app && touch /opt/real && ln -s /opt/bin /app/dir \
                     && ln -s dir/../real /app/entry && ln -s ../../app/entry /usr/bin/entry"
                        .to_string(),
                ]),
                ..Default::default()
            },
        )
        .await
        .expect("create the test container");
    let id = created.id;
    let outcome = async {
        docker
            .start_container(&id, None::<StartContainerOptions>)
            .await
            .expect("start the test container");
        let mut wait =
            docker.wait_container(&id, None::<bollard::query_parameters::WaitContainerOptions>);
        while let Some(status) = wait.next().await {
            status.expect("the layout script succeeds");
        }
        (
            runtime.file_capabilities(&id, "/app/entry").await,
            runtime.file_capabilities(&id, "/usr/bin/entry").await,
            runtime.file_capabilities(&id, "/app/dir/../real").await,
            runtime.file_capabilities(&id, "/app/real").await,
        )
    }
    .await;
    let _ = docker
        .remove_container(
            &id,
            Some(
                bollard::query_parameters::RemoveContainerOptionsBuilder::new()
                    .force(true)
                    .build(),
            ),
        )
        .await;

    let (entry, through_two_links, dotdot_path, lexical) = outcome;
    assert_eq!(entry.expect("/app/entry resolves to /opt/real"), None);
    assert_eq!(
        through_two_links.expect("/usr/bin/entry resolves to /opt/real"),
        None
    );
    // The path an exec error names can hold `..` itself.
    assert_eq!(
        dotdot_path.expect("/app/dir/../real resolves to /opt/real"),
        None
    );
    assert!(lexical.is_err(), "/app/real must not exist: {lexical:?}");
}
