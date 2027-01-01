// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Claimed public ports (ADR-143) of an image deployment.

use bollard::Docker;
use temps_core::public_ports::PublicPortsHost;

use super::*;
use crate::public_port_client::{docker, game_script, Endpoint, IMAGE};

/// The container's own port for the proxy, and one public port on both
/// transports.
fn game(name: &str, version: &str, endpoint: Endpoint) -> DeployRequest {
    let mut request = labelled_request(name, None);
    request.image_name = IMAGE.to_string();
    request.command = Some(vec![
        "sh".to_string(),
        "-c".to_string(),
        game_script(version, ":").join("\n"),
    ]);
    request.port_mappings = vec![PortMapping {
        host_port: 0,
        container_port: 9000,
        protocol: Protocol::Tcp,
        host_ip: None,
    }];
    request
        .port_mappings
        .extend([Protocol::Tcp, Protocol::Udp].map(|protocol| PortMapping {
            host_port: endpoint.port,
            container_port: 7777,
            protocol,
            host_ip: Some(endpoint.address.to_string()),
        }));
    request
}

#[test]
fn a_host_that_opens_no_ports_refuses_the_container() {
    let endpoint = Endpoint {
        address: std::net::Ipv4Addr::new(192, 0, 2, 7),
        port: 7777,
    };
    let request = game("game-1", "v1", endpoint);
    let refused = ensure_public_ports_allowed(&PublicPortsHost::default(), &request).unwrap_err();
    assert!(
        matches!(refused, DeployerError::PublicPortsRefused { .. }),
        "{refused}"
    );
    let message = refused.to_string();
    assert!(
        message.contains("game-1") && message.contains("7777"),
        "{message}"
    );
    let denied = PublicPortsHost {
        enabled: true,
        denied_by_host_policy: true,
        ..Default::default()
    };
    assert!(ensure_public_ports_allowed(&denied, &request).is_err());

    // The app's own port is nobody's public port.
    let mut private = request;
    private.port_mappings.truncate(1);
    ensure_public_ports_allowed(&PublicPortsHost::default(), &private).unwrap();
}

/// What the test created, removed however it ends.
struct Created {
    containers: [String; 2],
    network: String,
}

impl Drop for Created {
    fn drop(&mut self) {
        for container in &self.containers {
            docker(&["rm", "-f", container]);
        }
        docker(&["network", "rm", &self.network]);
    }
}

#[tokio::test]
async fn clients_reach_the_next_container_once_the_first_gave_the_port_up() {
    let id = uuid::Uuid::new_v4();
    let Some(endpoint) = Endpoint::new(id) else {
        println!("Docker is unavailable; skipping public port test");
        return;
    };
    docker(&["pull", IMAGE]).expect("pull the test image");
    let created = Created {
        containers: [1, 2].map(|n| format!("temps-it-game-{}-{n}", id.simple())),
        network: format!("temps-it-game-{}", id.simple()),
    };
    let [first, second] = &created.containers;
    let runtime = DockerRuntime::new(
        Arc::new(Docker::connect_with_defaults().unwrap()),
        false,
        created.network.clone(),
    )
    .with_public_ports(PublicPortsHost {
        enabled: true,
        ..Default::default()
    });

    let running = runtime
        .deploy_container(game(first, "v1", endpoint))
        .await
        .expect("deploy the first version");
    endpoint.hears("v1-udp\nv1-tcp").await;
    // What the proxy is told to route to is the app's port, on loopback.
    assert_ne!(running.host_port, endpoint.port);
    let own = docker(&["port", first, "9000/tcp"]).expect("the app's own port");
    assert_eq!(own, format!("127.0.0.1:{}", running.host_port));

    // Two containers cannot hold it, which is why the first is stopped first.
    let taken = runtime.deploy_container(game(second, "v2", endpoint)).await;
    assert!(taken.is_err(), "the port is the first container's");
    runtime.stop_container(first).await.expect("stop the first");
    runtime
        .deploy_container(game(second, "v2", endpoint))
        .await
        .expect("deploy the second version");
    endpoint.hears("v2-udp\nv2-tcp").await;
}
