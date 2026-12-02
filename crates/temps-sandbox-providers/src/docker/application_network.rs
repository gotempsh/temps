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
    assert!(provider.has_application_network(&handle, network).await?);
    assert!(
        !provider
            .has_application_network(&handle, &format!("{network}-absent"))
            .await?
    );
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
