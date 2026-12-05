// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Removing a sandbox's data network with the sandbox: against a scripted
//! Docker daemon for every path (always runs), and once against a real one
//! with resources of its own (skips without Docker).

use super::*;
use serde_json::json;

const SANDBOX: &str = "temps-sandbox-abc123";
const SANDBOX_ID: &str = "sandbox-id";
const NETWORK: &str = "temps-sandbox-data-abc123";
/// The preview gateway of the provider under test: this instance.
const GATEWAY: &str = crate::preview_gateway::PREVIEW_GATEWAY_CONTAINER;

/// What the scripted daemon answers. A network or container it does not
/// list is "No such ...".
#[derive(Clone, Default)]
struct Daemon {
    /// `GET /containers/{SANDBOX_ID}/json`; `None` when the sandbox is gone.
    sandbox: Option<serde_json::Value>,
    /// `GET /networks/{name}`, by name.
    networks: HashMap<String, serde_json::Value>,
    /// `GET /containers/json`: the containers on the network asked about.
    members: Vec<serde_json::Value>,
}

/// A data network as Docker reports it, created at `created`. A labelled one
/// is labelled for this instance's gateway.
fn network(
    name: &str,
    labelled: bool,
    created: chrono::DateTime<chrono::Utc>,
) -> serde_json::Value {
    let labels = if labelled {
        json!({ SANDBOX_DATA_NETWORK_LABEL: "true", SANDBOX_PREVIEW_GATEWAY_LABEL: GATEWAY })
    } else {
        json!({})
    };
    json!({
        "Name": name,
        "Driver": "bridge",
        "Internal": true,
        "EnableIPv6": false,
        "Created": created.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "Labels": labels,
        "Containers": { "postgres-id": { "Name": "postgres-app" } },
    })
}

fn long_ago() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now() - chrono::Duration::days(3)
}

fn ours() -> serde_json::Value {
    network(NETWORK, true, long_ago())
}

/// `network` labelled for the preview gateway `gateway`, or for none: one
/// created before data networks carried the label.
fn for_gateway(mut network: serde_json::Value, gateway: Option<&str>) -> serde_json::Value {
    let labels = &mut network["Labels"];
    match gateway {
        Some(gateway) => labels[SANDBOX_PREVIEW_GATEWAY_LABEL] = json!(gateway),
        None => {
            if let Some(labels) = labels.as_object_mut() {
                labels.remove(SANDBOX_PREVIEW_GATEWAY_LABEL);
            }
        }
    }
    network
}

/// The sandbox container, on its data network.
fn sandbox_on_its_network() -> serde_json::Value {
    json!({
        "Id": SANDBOX_ID,
        "Name": format!("/{SANDBOX}"),
        "NetworkSettings": { "Networks": { NETWORK: {}, "temps-sandbox-net-v3-x": {} } },
    })
}

/// A data service on the network: running, or stopped (then it has an
/// endpoint configuration but is not in the network's own list).
fn service(id: &str) -> serde_json::Value {
    json!({ "Id": id, "Names": [format!("/{id}")], "Labels": {} })
}

/// A sandbox container on the network, such as a stopped one.
fn other_sandbox() -> serde_json::Value {
    json!({
        "Id": "other-sandbox-id",
        "Names": ["/temps-sandbox-other"],
        "Labels": { SANDBOX_CONTAINER_LABEL: "true" },
    })
}

/// Run a scripted daemon; returns a provider talking to it and the requests
/// it got, as `METHOD /path` without the API version or query, oldest first.
async fn provider_for(
    daemon: Daemon,
) -> (DockerSandboxProvider, Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a scripted daemon");
    let address = listener.local_addr().expect("scripted daemon address");
    let requests = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let recorder = requests.clone();
    let daemon = Arc::new(daemon);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let (recorder, daemon) = (recorder.clone(), daemon.clone());
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut chunk = [0; 4096];
                let line = loop {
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
                        break head.lines().next().unwrap_or_default().to_string();
                    }
                };
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap_or_default().to_string();
                let target = parts.next().unwrap_or_default();
                let path = target.split('?').next().unwrap_or_default();
                // Drop the `/v1.xx` API version prefix.
                let path = match path.strip_prefix("/v") {
                    Some(rest) => rest.find('/').map_or(path, |slash| &rest[slash..]),
                    None => path,
                }
                .to_string();
                let missing = |what: &str| {
                    (
                        404,
                        json!({ "message": format!("No such {what}") }).to_string(),
                    )
                };
                let (status, answer) = match (method.as_str(), path.as_str()) {
                    ("GET", "/containers/json") => (200, json!(daemon.members).to_string()),
                    ("GET", "/networks") => (
                        200,
                        json!(daemon.networks.values().collect::<Vec<_>>()).to_string(),
                    ),
                    ("GET", path) if path.starts_with("/containers/") => {
                        match (
                            &daemon.sandbox,
                            path == format!("/containers/{SANDBOX_ID}/json"),
                        ) {
                            (Some(sandbox), true) => (200, sandbox.to_string()),
                            _ => missing("container"),
                        }
                    }
                    ("GET", path) if path.starts_with("/networks/") => {
                        let name = path.trim_start_matches("/networks/");
                        match daemon.networks.get(name) {
                            Some(network) => (200, network.to_string()),
                            None => missing("network"),
                        }
                    }
                    ("DELETE", path) if path.starts_with("/networks/") => {
                        let name = path.trim_start_matches("/networks/");
                        if daemon.networks.contains_key(name) {
                            (204, String::new())
                        } else {
                            missing("network")
                        }
                    }
                    _ => (204, String::new()),
                };
                recorder
                    .lock()
                    .expect("requests")
                    .push(format!("{method} {path}"));
                let reason = match status {
                    200 => "OK",
                    204 => "No Content",
                    _ => "Not Found",
                };
                let answer = format!(
                    "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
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
    .expect("scripted daemon client");
    (
        DockerSandboxProvider::new(Arc::new(docker), DockerSandboxConfig::default()),
        requests,
    )
}

fn handle() -> SandboxHandle {
    SandboxHandle {
        node_id: None,
        sandbox_id: SANDBOX_ID.to_string(),
        sandbox_name: SANDBOX.to_string(),
        work_dir: std::path::PathBuf::from("/workspace"),
        backend: crate::SandboxBackend::Docker,
        image: "alpine:3.20".to_string(),
        conditions: Vec::new(),
    }
}

fn sent(requests: &Arc<std::sync::Mutex<Vec<String>>>) -> Vec<String> {
    requests.lock().expect("requests").clone()
}

/// Whether any request changed `network`: a disconnect, connect or removal.
fn touched(requests: &[String], network: &str) -> bool {
    requests.iter().any(|request| {
        !request.starts_with("GET ") && request.contains(&format!("/networks/{network}"))
    })
}

#[test]
fn a_data_network_is_named_after_its_sandbox_container_and_back() {
    assert_eq!(
        data_network_for_container(SANDBOX).as_deref(),
        Some(NETWORK)
    );
    assert_eq!(
        container_for_data_network(NETWORK).as_deref(),
        Some(SANDBOX)
    );
    assert_eq!(data_network_for_container("temps-sandbox-"), None);
    assert_eq!(data_network_for_container("postgres-app"), None);
    assert_eq!(container_for_data_network("temps-sandbox-data-"), None);
}

#[test]
fn only_data_networks_are_read_from_a_container() {
    let info: bollard::models::ContainerInspectResponse =
        serde_json::from_value(sandbox_on_its_network()).expect("an inspected container");
    assert_eq!(data_networks_of(&info), vec![NETWORK.to_string()]);
    assert!(data_networks_of(&Default::default()).is_empty());
}

#[test]
fn a_data_network_is_temps_only_when_labelled_and_named_as_one() {
    let temps = |value: serde_json::Value| {
        let network: bollard::models::Network = serde_json::from_value(value).expect("a network");
        is_temps_data_network(network.name.as_deref(), network.labels.as_ref())
    };
    assert!(temps(ours()));
    assert!(!temps(network(NETWORK, false, long_ago())));
    assert!(!temps(network("someone-elses", true, long_ago())));
    let request = sandbox_data_network_request(NETWORK, GATEWAY);
    let labels = request.labels.as_ref();
    assert!(
        is_temps_data_network(Some(&request.name), labels),
        "what Temps creates is what its cleanup recognises"
    );
    assert!(
        labelled_for_gateway(labels, GATEWAY),
        "and it says which instance created it"
    );
    assert!(!labelled_for_gateway(labels, "another-gateway"));
    assert_eq!(request.internal, Some(true));
}

/// Deleting a sandbox removes its data network after the container, taking
/// the services (running or stopped) off it first.
#[tokio::test]
async fn deleting_a_sandbox_removes_its_data_network() {
    let (provider, requests) = provider_for(Daemon {
        sandbox: Some(sandbox_on_its_network()),
        networks: HashMap::from([(NETWORK.to_string(), ours())]),
        members: vec![service("postgres-id"), service("stopped-redis-id")],
    })
    .await;

    provider.destroy(&handle(), true).await.expect("destroy");

    let requests = sent(&requests);
    let container_removed = requests
        .iter()
        .position(|request| request == &format!("DELETE /containers/{SANDBOX_ID}"))
        .expect("the container is removed");
    let network_removed = requests
        .iter()
        .position(|request| request == &format!("DELETE /networks/{NETWORK}"))
        .unwrap_or_else(|| panic!("the data network is removed: {requests:?}"));
    assert!(
        container_removed < network_removed,
        "the network goes after the container on it: {requests:?}"
    );
    let disconnects = requests
        .iter()
        .filter(|request| *request == &format!("POST /networks/{NETWORK}/disconnect"))
        .count();
    assert_eq!(disconnects, 2, "both services are taken off: {requests:?}");
}

/// A rebuild or restore replaces the container under the same id and keeps
/// the volumes: the data network and its services stay.
#[tokio::test]
async fn replacing_a_sandboxs_compute_keeps_its_data_network() {
    let (provider, requests) = provider_for(Daemon {
        sandbox: Some(sandbox_on_its_network()),
        networks: HashMap::from([(NETWORK.to_string(), ours())]),
        members: vec![service("postgres-id")],
    })
    .await;

    provider.destroy(&handle(), false).await.expect("destroy");

    let requests = sent(&requests);
    assert!(!touched(&requests, NETWORK), "{requests:?}");
}

/// A create that failed after the sandbox joined its services (or a
/// container removed behind Temps' back) leaves only the network; deleting
/// the sandbox then releases it, and doing it again is a no-op.
#[tokio::test]
async fn a_failed_create_releases_its_data_network() {
    let (provider, requests) = provider_for(Daemon {
        sandbox: None,
        networks: HashMap::from([(NETWORK.to_string(), ours())]),
        members: vec![service("postgres-id")],
    })
    .await;

    provider
        .release_orphaned_resources("abc123")
        .await
        .expect("release the failed create's leftovers");

    let requests = sent(&requests);
    assert!(
        requests.contains(&format!("DELETE /networks/{NETWORK}")),
        "{requests:?}"
    );
}

/// A data network that is already gone does not fail any removal path.
#[tokio::test]
async fn an_already_missing_data_network_does_not_fail_removal() {
    let (provider, requests) = provider_for(Daemon {
        sandbox: Some(sandbox_on_its_network()),
        networks: HashMap::new(),
        members: Vec::new(),
    })
    .await;

    assert_eq!(
        provider.remove_data_network_if_unused(NETWORK).await,
        DataNetworkRemoval::Absent
    );
    provider.destroy(&handle(), true).await.expect("destroy");
    provider
        .release_orphaned_resources("abc123")
        .await
        .expect("release");
    let requests = sent(&requests);
    assert!(!touched(&requests, NETWORK), "{requests:?}");
}

/// A network named like a data network but without Temps' label is never
/// disconnected from or removed, by a delete, a release or the sweep.
#[tokio::test]
async fn a_network_temps_did_not_create_is_never_touched() {
    let (provider, requests) = provider_for(Daemon {
        sandbox: Some(sandbox_on_its_network()),
        networks: HashMap::from([
            (NETWORK.to_string(), network(NETWORK, false, long_ago())),
            (
                "someone-elses".to_string(),
                network("someone-elses", true, long_ago()),
            ),
        ]),
        members: vec![service("postgres-id")],
    })
    .await;

    assert_eq!(
        provider.remove_data_network_if_unused(NETWORK).await,
        DataNetworkRemoval::NotManaged
    );
    assert_eq!(
        provider
            .remove_data_network_if_unused("someone-elses")
            .await,
        DataNetworkRemoval::NotManaged
    );
    provider.destroy(&handle(), true).await.expect("destroy");
    provider
        .release_orphaned_resources("abc123")
        .await
        .expect("release");
    assert_eq!(
        provider
            .reap_orphaned_data_networks(std::time::Duration::ZERO)
            .await,
        0
    );
    let requests = sent(&requests);
    assert!(!touched(&requests, NETWORK), "{requests:?}");
    assert!(!touched(&requests, "someone-elses"), "{requests:?}");
}

/// A data network another sandbox container (here a stopped one) is still on
/// stays, services and all: that sandbox gets its endpoint back when it
/// starts.
#[tokio::test]
async fn a_data_network_a_sandbox_is_still_on_is_left_alone() {
    let (provider, requests) = provider_for(Daemon {
        sandbox: Some(sandbox_on_its_network()),
        networks: HashMap::from([(NETWORK.to_string(), ours())]),
        members: vec![service("postgres-id"), other_sandbox()],
    })
    .await;

    assert_eq!(
        provider.remove_data_network_if_unused(NETWORK).await,
        DataNetworkRemoval::InUse(vec!["temps-sandbox-other".to_string()])
    );
    provider.destroy(&handle(), true).await.expect("destroy");
    let requests = sent(&requests);
    assert!(!touched(&requests, NETWORK), "{requests:?}");
}

/// Deleting a sandbox leaves a data network another Temps instance on the
/// same daemon labelled as its own.
#[tokio::test]
async fn a_data_network_of_another_instance_is_never_touched() {
    let (provider, requests) = provider_for(Daemon {
        sandbox: Some(sandbox_on_its_network()),
        networks: HashMap::from([(
            NETWORK.to_string(),
            for_gateway(ours(), Some("another-gateway")),
        )]),
        members: vec![service("postgres-id")],
    })
    .await;

    assert_eq!(
        provider.remove_data_network_if_unused(NETWORK).await,
        DataNetworkRemoval::OtherInstance("another-gateway".to_string())
    );
    provider.destroy(&handle(), true).await.expect("destroy");
    let requests = sent(&requests);
    assert!(!touched(&requests, NETWORK), "{requests:?}");
}

/// A change of who is on a sandbox's data network waits out a sweep of that
/// sandbox, as a create does: services are attached before the sandbox, so
/// a sweep in between would see no sandbox on the network.
#[tokio::test]
async fn a_membership_change_waits_out_a_sweep_of_its_sandbox() {
    let (provider, requests) = provider_for(Daemon {
        sandbox: Some(sandbox_on_its_network()),
        networks: HashMap::from([(NETWORK.to_string(), ours())]),
        members: vec![service("postgres-id")],
    })
    .await;
    let provider = Arc::new(provider);

    let claim = ReapClaim::try_new(&provider.creates_in_flight, SANDBOX).expect("no create");
    let change = tokio::spawn({
        let provider = provider.clone();
        async move {
            let _ = provider
                .configure_application_network(&handle(), NETWORK, &["postgres-id".to_string()])
                .await;
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        sent(&requests).is_empty(),
        "nothing changes while the sweep holds the sandbox"
    );
    drop(claim);
    tokio::time::timeout(std::time::Duration::from_secs(10), change)
        .await
        .expect("the change goes ahead once the sweep is done")
        .expect("the change task");
    assert!(!sent(&requests).is_empty());

    // A sweep that does not finish in time refuses the change with a
    // conflict instead of holding it forever, and nothing is sent.
    let before = sent(&requests).len();
    let claim = ReapClaim::try_new(&provider.creates_in_flight, SANDBOX).expect("no create");
    let refused = provider
        .claim_for_membership_change(SANDBOX, std::time::Duration::from_millis(200))
        .await;
    drop(claim);
    assert!(
        matches!(&refused, Err(AgentError::SandboxConflictOnNode { sandbox, .. }) if sandbox == SANDBOX),
        "{:?}",
        refused.err()
    );
    assert_eq!(sent(&requests).len(), before);

    // And a sweep skips a sandbox whose membership is changing.
    let changing = CreateInFlight::try_new(&provider.creates_in_flight, SANDBOX).expect("no reap");
    assert!(ReapClaim::try_new(&provider.creates_in_flight, SANDBOX).is_none());
    drop(changing);
}

/// The start-up sweep removes old data networks of this instance's sandboxes
/// that are gone, and leaves a young one (it may be being set up), one whose
/// sandbox is being created, one of another instance, one created before data
/// networks said which instance they belong to, and anything Temps did not
/// create.
#[tokio::test]
async fn the_sweep_removes_only_old_unused_data_networks_temps_created() {
    let young = "temps-sandbox-data-young";
    let creating = "temps-sandbox-data-creating";
    let unlabelled = "temps-sandbox-data-unlabelled";
    let elsewhere = "temps-sandbox-data-elsewhere";
    let unattributed = "temps-sandbox-data-unattributed";
    let (provider, requests) = provider_for(Daemon {
        sandbox: None,
        networks: HashMap::from([
            (NETWORK.to_string(), ours()),
            (
                elsewhere.to_string(),
                for_gateway(
                    network(elsewhere, true, long_ago()),
                    Some("another-gateway"),
                ),
            ),
            (
                unattributed.to_string(),
                for_gateway(network(unattributed, true, long_ago()), None),
            ),
            (young.to_string(), network(young, true, chrono::Utc::now())),
            (creating.to_string(), network(creating, true, long_ago())),
            (
                unlabelled.to_string(),
                network(unlabelled, false, long_ago()),
            ),
            (
                "someone-elses".to_string(),
                network("someone-elses", true, long_ago()),
            ),
        ]),
        members: vec![service("postgres-id")],
    })
    .await;

    let create = CreateInFlight::try_new(&provider.creates_in_flight, "temps-sandbox-creating")
        .expect("no reap is running");
    let reaped = provider
        .reap_orphaned_data_networks(std::time::Duration::from_secs(600))
        .await;
    drop(create);

    let requests = sent(&requests);
    assert_eq!(reaped, 1, "{requests:?}");
    assert!(requests.contains(&format!("DELETE /networks/{NETWORK}")));
    for left in [
        young,
        creating,
        unlabelled,
        elsewhere,
        unattributed,
        "someone-elses",
    ] {
        assert!(!touched(&requests, left), "{left}: {requests:?}");
    }
}

/// Against a real daemon, with a network and containers of its own only: a
/// data network survives while a stopped sandbox is still on it, and is
/// removed once the sandbox is gone, taking the running service off it
/// without stopping it. Removing it again is a no-op. Skips without Docker or
/// a small local image.
#[tokio::test]
async fn a_data_network_lives_exactly_as_long_as_a_sandbox_is_on_it() {
    use bollard::query_parameters::{CreateContainerOptionsBuilder, RemoveContainerOptions};
    let Ok(docker) = Docker::connect_with_local_defaults() else {
        println!("Docker not available, skipping");
        return;
    };
    if docker.ping().await.is_err() {
        println!("Docker not responding, skipping");
        return;
    }
    let mut image = None;
    for candidate in [
        "alpine:3.20",
        "alpine:latest",
        "alpine:3.22",
        "busybox:latest",
    ] {
        if docker.inspect_image(candidate).await.is_ok() {
            image = Some(candidate);
            break;
        }
    }
    let Some(image) = image else {
        println!("No small image present locally, skipping");
        return;
    };
    let docker = Arc::new(docker);
    let id = format!("test{:012x}", rand::random::<u64>() & 0xffff_ffff_ffff);
    let network = format!("{SANDBOX_DATA_NETWORK_PREFIX}{id}");
    let sandbox = format!("data-net-life-sandbox-{id}");
    let service = format!("data-net-life-service-{id}");
    let mut request = sandbox_data_network_request(&network, GATEWAY);
    // Pinned, so the test does not need a free default address pool.
    request.ipam = Some(bollard::models::Ipam {
        config: Some(vec![bollard::models::IpamConfig {
            subnet: Some(format!(
                "10.{}.{}.0/24",
                16 + rand::random::<u8>() % 200,
                rand::random::<u8>()
            )),
            ..Default::default()
        }]),
        ..Default::default()
    });
    if let Err(error) = docker.create_network(request).await {
        println!("Could not create a test network ({error}), skipping");
        return;
    }

    let outcome = tokio::spawn({
        let (docker, network, sandbox, service) = (
            docker.clone(),
            network.clone(),
            sandbox.clone(),
            service.clone(),
        );
        async move {
            let provider =
                DockerSandboxProvider::new(docker.clone(), DockerSandboxConfig::default());
            let create = |name: &str, labels: HashMap<String, String>| {
                docker.create_container(
                    Some(CreateContainerOptionsBuilder::new().name(name).build()),
                    bollard::models::ContainerCreateBody {
                        image: Some(image.to_string()),
                        cmd: Some(vec!["sleep".into(), "120".into()]),
                        labels: Some(labels),
                        host_config: Some(bollard::models::HostConfig {
                            network_mode: Some(network.clone()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )
            };
            create(&service, HashMap::new())
                .await
                .expect("create the service");
            docker
                .start_container(&service, None)
                .await
                .expect("start the service");
            // Created and never started: a stopped sandbox.
            create(
                &sandbox,
                HashMap::from([(SANDBOX_CONTAINER_LABEL.to_string(), "true".to_string())]),
            )
            .await
            .expect("create the sandbox");

            assert_eq!(
                provider.remove_data_network_if_unused(&network).await,
                DataNetworkRemoval::InUse(vec![sandbox.clone()]),
                "a stopped sandbox still needs its data network"
            );

            docker
                .remove_container(
                    &sandbox,
                    Some(RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await
                .expect("remove the sandbox");
            assert_eq!(
                provider.remove_data_network_if_unused(&network).await,
                DataNetworkRemoval::Removed
            );
            let gone = docker
                .inspect_network(
                    &network,
                    None::<bollard::query_parameters::InspectNetworkOptions>,
                )
                .await;
            assert!(
                gone.as_ref().is_err_and(docker_error_is_not_found),
                "{gone:?}"
            );
            let service_state = docker
                .inspect_container(
                    &service,
                    None::<bollard::query_parameters::InspectContainerOptions>,
                )
                .await
                .expect("the service still exists");
            assert_eq!(
                service_state.state.and_then(|state| state.running),
                Some(true),
                "the service keeps running"
            );
            assert_eq!(
                provider.remove_data_network_if_unused(&network).await,
                DataNetworkRemoval::Absent,
                "removing it again is a no-op"
            );
        }
    })
    .await;

    // Only what this test created, whatever the assertions said.
    for container in [&sandbox, &service] {
        let _ = docker
            .remove_container(
                container,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;
    }
    let _ = docker.remove_network(&network).await;
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic.into_panic());
    }
}
