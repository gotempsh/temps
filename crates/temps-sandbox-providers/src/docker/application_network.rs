// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Reconciling a sandbox's data network against a real Docker daemon, with
//! throwaway containers standing in for the sandbox and its services.

use super::*;
use bollard::exec::StartExecResults;
use bollard::models::{
    ContainerCreateBody, EndpointSettings, ExecConfig, HostConfig, Ipam, IpamConfig,
    NetworkConnectRequest, NetworkCreateRequest,
};
use bollard::query_parameters::{CreateContainerOptionsBuilder, RemoveContainerOptions};
use futures::StreamExt;

const IMAGE: &str = "alpine:3.20";

/// The containers this test created, for its cleanup.
type Created = Arc<std::sync::Mutex<Vec<String>>>;

async fn start(
    docker: &Docker,
    created_ids: &Created,
    name: &str,
) -> Result<String, bollard::errors::Error> {
    let created = docker
        .create_container(
            Some(CreateContainerOptionsBuilder::new().name(name).build()),
            ContainerCreateBody {
                image: Some(IMAGE.to_string()),
                cmd: Some(vec!["sleep".into(), "120".into()]),
                host_config: Some(HostConfig {
                    network_mode: Some("none".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await?;
    created_ids
        .lock()
        .expect("created containers")
        .push(created.id.clone());
    docker.start_container(name, None).await?;
    // `none` cannot be combined with another network.
    docker
        .disconnect_network(
            "none",
            bollard::models::NetworkDisconnectRequest {
                container: name.to_string(),
                force: Some(true),
            },
        )
        .await?;
    Ok(created.id)
}

/// The endpoint of `container` on `network`, if it is attached.
async fn endpoint(docker: &Docker, network: &str, container: &str) -> Option<EndpointSettings> {
    docker
        .inspect_container(container, None)
        .await
        .expect("inspect container")
        .network_settings
        .and_then(|settings| settings.networks)
        .and_then(|mut networks| networks.remove(network))
        .filter(|endpoint| {
            endpoint
                .endpoint_id
                .as_deref()
                .is_some_and(|id| !id.is_empty())
        })
}

async fn endpoint_id(docker: &Docker, network: &str, container: &str) -> Option<String> {
    endpoint(docker, network, container)
        .await
        .and_then(|endpoint| endpoint.endpoint_id)
}

/// Whether `container` resolves `host`, as an application would.
async fn resolves(docker: &Docker, container: &str, host: &str) -> bool {
    let exec = docker
        .create_exec(
            container,
            ExecConfig {
                attach_stdout: Some(true),
                cmd: Some(vec!["getent".into(), "hosts".into(), host.into()]),
                ..Default::default()
            },
        )
        .await
        .expect("create exec");
    if let StartExecResults::Attached { mut output, .. } =
        docker.start_exec(&exec.id, None).await.expect("start exec")
    {
        while output.next().await.is_some() {}
    }
    docker
        .inspect_exec(&exec.id)
        .await
        .expect("inspect exec")
        .exit_code
        == Some(0)
}

async fn exercise(
    docker: &Arc<Docker>,
    created: &Created,
    network: &str,
    sandbox: &str,
    database: &str,
    dotted: &str,
) -> Result<(), AgentError> {
    let provider = DockerSandboxProvider::new(docker.clone(), DockerSandboxConfig::default());
    let handle = SandboxHandle {
        node_id: None,
        sandbox_id: start(docker, created, sandbox)
            .await
            .expect("start the sandbox"),
        sandbox_name: sandbox.to_string(),
        work_dir: std::path::PathBuf::from("/workspace"),
        backend: crate::SandboxBackend::Docker,
        image: IMAGE.to_string(),
        conditions: Vec::new(),
    };
    for service in [database, dotted] {
        start(docker, created, service)
            .await
            .expect("start a service");
    }
    let both = [database.to_string(), dotted.to_string()];

    provider
        .configure_application_network(&handle, network, &both[..1])
        .await?;
    let first = endpoint_id(docker, network, sandbox).await;
    assert!(first.is_some(), "the sandbox is attached");

    // Attached before it was dialled by an alias.
    docker
        .connect_network(
            network,
            NetworkConnectRequest {
                container: dotted.to_string(),
                endpoint_config: None,
            },
        )
        .await
        .expect("attach without the alias");
    provider
        .configure_application_network(&handle, network, &both)
        .await?;
    assert_eq!(
        endpoint_id(docker, network, sandbox).await,
        first,
        "giving a service its alias keeps the connections to the others"
    );
    let alias = temps_core::sandbox_host_name(dotted);
    assert!(
        resolves(docker, sandbox, &alias).await,
        "a dotted service resolves by the host its credentials name"
    );
    assert!(resolves(docker, sandbox, database).await);
    let before = endpoint_id(docker, network, sandbox).await;
    let database_before = endpoint_id(docker, network, database).await;
    let dotted_before = endpoint_id(docker, network, dotted).await;

    provider
        .configure_application_network(&handle, network, &both)
        .await?;
    assert_eq!(
        endpoint_id(docker, network, sandbox).await,
        before,
        "nothing was revoked, so open connections must survive"
    );
    assert_eq!(
        endpoint_id(docker, network, database).await,
        database_before
    );
    assert_eq!(endpoint_id(docker, network, dotted).await, dotted_before);

    provider
        .configure_application_network(&handle, network, &both[1..])
        .await?;
    assert_eq!(endpoint_id(docker, network, database).await, None);
    let narrowed = endpoint_id(docker, network, sandbox).await;
    assert!(narrowed.is_some());
    assert_ne!(
        narrowed, before,
        "a revocation tears down the sandbox's open connections"
    );

    provider
        .configure_application_network(&handle, network, &both)
        .await?;
    assert_eq!(
        endpoint_id(docker, network, sandbox).await,
        narrowed,
        "adding a service keeps the sandbox's open connections"
    );
    assert!(endpoint_id(docker, network, database).await.is_some());

    docker
        .stop_container(
            database,
            Some(bollard::query_parameters::StopContainerOptions {
                t: Some(0),
                ..Default::default()
            }),
        )
        .await
        .expect("stop the database");
    provider
        .configure_application_network(&handle, network, &both[1..])
        .await?;
    docker
        .start_container(database, None)
        .await
        .expect("start the database");
    assert_eq!(
        endpoint_id(docker, network, database).await,
        None,
        "a service revoked while it was stopped must not rejoin when it starts"
    );
    let members = provider
        .application_network_containers(&handle, network)
        .await?
        .expect("the network exists");
    assert!(members.contains(&both[1]), "{members:?}");
    assert!(!members.contains(&both[0]), "{members:?}");
    assert!(provider
        .application_network_containers(&handle, &format!("{network}-absent"))
        .await?
        .is_none());
    Ok(())
}

#[tokio::test]
async fn only_a_revocation_drops_a_sandboxs_open_connections() {
    let Ok(docker) = Docker::connect_with_local_defaults() else {
        println!("Docker not available, skipping");
        return;
    };
    if docker.ping().await.is_err() {
        println!("Docker not responding, skipping");
        return;
    }
    if docker.inspect_image(IMAGE).await.is_err() {
        println!("{IMAGE} is not present locally, skipping");
        return;
    }
    let docker = Arc::new(docker);
    let id = format!("{:012x}", rand::random::<u64>() & 0xffff_ffff_ffff);
    let network = format!("temps-sandbox-data-test-{id}");
    let created = docker
        .create_network(NetworkCreateRequest {
            name: network.clone(),
            driver: Some("bridge".to_string()),
            internal: Some(true),
            enable_ipv6: Some(false),
            labels: Some(HashMap::from([(
                "sh.temps.sandbox-data-network".to_string(),
                "true".to_string(),
            )])),
            // Pinned, so the test does not need a free default address pool.
            ipam: Some(Ipam {
                config: Some(vec![IpamConfig {
                    subnet: Some(format!(
                        "10.{}.{}.0/24",
                        16 + rand::random::<u8>() % 200,
                        rand::random::<u8>()
                    )),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await;
    if let Err(error) = created {
        println!("Could not create a test network ({error}), skipping");
        return;
    }
    let sandbox = format!("data-net-sandbox-{id}");
    let database = format!("data-net-postgres-{id}");
    let dotted = format!("data-net-rustfs-{id}.prod");

    let created = Created::default();
    // In a task, so a failed assertion still reaches the cleanup below.
    let outcome = tokio::spawn({
        let (docker, network, created) = (docker.clone(), network.clone(), created.clone());
        async move { exercise(&docker, &created, &network, &sandbox, &database, &dotted).await }
    })
    .await;

    let created = created.lock().expect("created containers").clone();
    for container in created {
        let _ = docker
            .remove_container(
                &container,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;
    }
    let _ = docker.remove_network(&network).await;
    match outcome {
        Ok(result) => result.expect("every reconciliation is applied"),
        Err(panic) => std::panic::resume_unwind(panic.into_panic()),
    }
}

const FAKE_NETWORK: &str = "temps-sandbox-data-fake";
const DOTTED: &str = "rustfs-files.prod";
const OTHER_DOTTED: &str = "rustfs-media.prod";

/// What became of the dotted services since the network was read.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Dotted {
    /// Their containers were replaced by ones of the same names.
    Replaced,
    /// Their containers are gone.
    Absent,
    /// The daemon cannot inspect them.
    Uninspectable,
    /// The first one inspected has no alias, and no other can be inspected.
    OnlyFirstInspectable,
}

/// A Docker daemon whose data network holds the sandbox, a database and the
/// dotted services. Returns its client and the requests it was sent, oldest
/// first.
async fn fake_daemon(dotted: Dotted) -> (Docker, Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a fake daemon");
    let address = listener.local_addr().expect("fake daemon address");
    let requests = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let recorder = requests.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let recorder = recorder.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut chunk = [0; 4096];
                // Headers and the body, as long as they say it is.
                let (line, body) = loop {
                    let Ok(read) = socket.read(&mut chunk).await else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    request.extend_from_slice(&chunk[..read]);
                    let text = String::from_utf8_lossy(&request).to_string();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let length = head
                        .to_ascii_lowercase()
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:").map(str::to_string))
                        .and_then(|length| length.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if body.len() >= length {
                        let line = head.lines().next().unwrap_or_default().to_string();
                        break (line, body.to_string());
                    }
                };
                let no_container = (
                    "404 Not Found",
                    r#"{"message":"No such container"}"#.to_string(),
                );
                let (status, answer) = if line.contains("/containers/json") {
                    ("200 OK", "[]".to_string())
                } else if line.starts_with("GET") && line.contains("/containers/sandbox-id/json") {
                    // The sandbox itself, checked before its network changes.
                    ("200 OK", "{}".to_string())
                } else if line.starts_with("GET") && line.contains("/containers/") {
                    let inspected = recorder.lock().expect("requests").iter().any(|request| {
                        request.contains("-id/json") && !request.contains("/containers/sandbox-id/")
                    });
                    match dotted {
                        Dotted::Replaced | Dotted::Absent => no_container.clone(),
                        Dotted::OnlyFirstInspectable if !inspected => ("200 OK", "{}".to_string()),
                        Dotted::Uninspectable | Dotted::OnlyFirstInspectable => (
                            "500 Internal Server Error",
                            r#"{"message":"inspection failed"}"#.to_string(),
                        ),
                    }
                } else if line.contains("/connect") {
                    let request: serde_json::Value =
                        serde_json::from_str(&body).expect("a connect request");
                    let container = request["Container"].as_str().unwrap_or_default();
                    let known = container == "sandbox-id"
                        || ([DOTTED, OTHER_DOTTED].contains(&container)
                            && dotted != Dotted::Absent);
                    if known {
                        ("200 OK", String::new())
                    } else {
                        no_container.clone()
                    }
                } else if line.starts_with("GET")
                    && line.contains(&format!("/networks/{FAKE_NETWORK}"))
                {
                    (
                        "200 OK",
                        serde_json::json!({
                            "Name": FAKE_NETWORK, "Driver": "bridge",
                            "Internal": true, "EnableIPv6": false,
                            "Labels": {"sh.temps.sandbox-data-network": "true"},
                            "Containers": {
                                "sandbox-id": {"Name": "sandbox"},
                                "database-id": {"Name": "database"},
                                (format!("{DOTTED}-id")): {"Name": DOTTED},
                                (format!("{OTHER_DOTTED}-id")): {"Name": OTHER_DOTTED},
                            },
                        })
                        .to_string(),
                    )
                } else if line.starts_with("GET") {
                    (
                        "200 OK",
                        serde_json::json!([{"Name": FAKE_NETWORK}]).to_string(),
                    )
                } else {
                    ("200 OK", String::new())
                };
                recorder
                    .lock()
                    .expect("requests")
                    .push(format!("{line} {body}"));
                let answer = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                    answer.len()
                );
                let _ = socket.write_all(answer.as_bytes()).await;
            });
        }
    });
    let docker = Docker::connect_with_http(
        &format!("http://{address}"),
        5,
        bollard::API_DEFAULT_VERSION,
    )
    .expect("fake daemon client");
    (docker, requests)
}

/// The result of reconciling the fake daemon's network to `services`, and the
/// requests that took.
async fn reconcile_fake(dotted: Dotted, services: &[&str]) -> (bool, Vec<String>) {
    let (docker, requests) = fake_daemon(dotted).await;
    let provider = DockerSandboxProvider::new(Arc::new(docker), DockerSandboxConfig::default());
    let handle = SandboxHandle {
        node_id: None,
        sandbox_id: "sandbox-id".to_string(),
        sandbox_name: "sandbox".to_string(),
        work_dir: std::path::PathBuf::from("/workspace"),
        backend: crate::SandboxBackend::Docker,
        image: IMAGE.to_string(),
        conditions: Vec::new(),
    };
    let services = services
        .iter()
        .map(|name| name.to_string())
        .collect::<Vec<_>>();
    let applied = provider
        .configure_application_network(&handle, FAKE_NETWORK, &services)
        .await
        .is_ok();
    let requests = requests.lock().expect("requests").clone();
    (applied, requests)
}

/// Whether `request` connects `service` under the alias sandboxes dial it by.
fn connects_under_alias(request: &str, service: &str) -> bool {
    let alias = format!("\"{}\"", temps_core::sandbox_host_name(service));
    request.contains("/connect ")
        && request.contains(&format!("\"{service}\""))
        && request.contains(&alias)
}

/// A service that stays, but cannot be inspected, must not keep one that was
/// unlinked on the network. A replacement is attached under its alias; one that
/// is gone is reported.
#[tokio::test]
async fn a_failed_alias_inspection_does_not_delay_a_revocation() {
    for (dotted, applies) in [
        (Dotted::Replaced, true),
        (Dotted::Absent, false),
        (Dotted::Uninspectable, false),
    ] {
        let (applied, requests) = reconcile_fake(dotted, &[DOTTED, OTHER_DOTTED]).await;

        assert_eq!(applied, applies, "{dotted:?}: {requests:?}");
        for detached in ["sandbox-id", "database-id"] {
            assert!(
                requests
                    .iter()
                    .any(|request| request.contains("/disconnect") && request.contains(detached)),
                "{dotted:?}: {detached} is detached: {requests:?}"
            );
        }
        for service in [DOTTED, OTHER_DOTTED] {
            assert_eq!(
                requests
                    .iter()
                    .any(|request| connects_under_alias(request, service)),
                applies || (dotted == Dotted::Absent && service == DOTTED),
                "{dotted:?}: {service}: {requests:?}"
            );
        }
    }
}

/// A service detached to get its alias is back before the next is looked at.
#[tokio::test]
async fn a_failed_alias_inspection_does_not_leave_another_service_detached() {
    let (applied, requests) = reconcile_fake(
        Dotted::OnlyFirstInspectable,
        &["database", DOTTED, OTHER_DOTTED],
    )
    .await;

    assert!(!applied, "the failed inspection is reported: {requests:?}");
    let detached = requests
        .iter()
        .position(|request| request.contains("/disconnect"))
        .expect("the one without its alias is detached");
    let service = [DOTTED, OTHER_DOTTED]
        .into_iter()
        .find(|service| requests[detached].contains(&format!("{service}-id")))
        .expect("a dotted service");
    assert!(
        requests[detached..]
            .iter()
            .any(|request| connects_under_alias(request, service)),
        "{service} is attached again: {requests:?}"
    );
}
