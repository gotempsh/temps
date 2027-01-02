// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A claimed port, from a client's side, against a real Docker daemon. Every
//! test deploys a uniquely named stack and removes only that stack.

use std::collections::HashMap;
use std::sync::Arc;

use bollard::Docker;
use temps_core::public_ports::PublicPortsHost;

use super::{ClaimedPort, ClaimedPorts};
use crate::compose::test_support::secrets_test_request;
use crate::compose::{ComposeExecutor, COMPOSE_PROJECT_LABEL};
use crate::public_port_client::{docker, game_script, Endpoint, IMAGE};

struct Stack {
    project: String,
    data_dir: tempfile::TempDir,
    endpoint: Endpoint,
}

impl Stack {
    fn new(name: &str) -> Option<Self> {
        let id = uuid::Uuid::new_v4();
        let endpoint = docker(&["compose", "version"]).and_then(|_| Endpoint::new(id));
        let Some(endpoint) = endpoint else {
            println!("Docker Compose is unavailable; skipping runtime test");
            return None;
        };
        Some(Self {
            project: format!("temps-it-{name}-{}", id.simple()),
            data_dir: tempfile::tempdir().unwrap(),
            endpoint,
        })
    }

    fn claimed(&self) -> ClaimedPorts {
        ClaimedPorts {
            ports: ["tcp", "udp"]
                .map(|protocol| ClaimedPort {
                    service: "game".into(),
                    protocol: protocol.into(),
                    container_port: 7777,
                    public_port: self.endpoint.port,
                    address: self.endpoint.address,
                })
                .into(),
            stop_timeout_seconds: None,
        }
    }

    /// Deploy as the deployment job does: prepare, stop what runs, start.
    async fn deploy(&self, compose: &str, claimed: ClaimedPorts) {
        let executor = ComposeExecutor::new(
            Arc::new(Docker::connect_with_defaults().unwrap()),
            self.data_dir.path().to_path_buf(),
        )
        .with_public_ports(PublicPortsHost {
            enabled: true,
            ..Default::default()
        });
        let checkout = tempfile::tempdir().unwrap();
        std::fs::write(checkout.path().join("docker-compose.yml"), compose).unwrap();
        let mut request = secrets_test_request(&self.project, compose, HashMap::new());
        request.compose_path = Some("docker-compose.yml".into());
        request.repo_dir = Some(checkout.path().to_path_buf());
        request.public_ports = claimed;
        let generation = format!("deployment-1-{}", uuid::Uuid::new_v4().simple());
        let prepared = executor
            .prepare_and_pull_for_generation(&request, &generation)
            .await
            .expect("prepare");
        executor
            .stop_for_generation(&self.project, &generation)
            .await
            .expect("stop");
        executor
            .deploy_prepared(prepared, &request)
            .await
            .map_err(|failure| failure.error)
            .expect("start");
    }

    fn container(&self) -> String {
        docker(&[
            "ps",
            "--quiet",
            "--filter",
            &format!("label={COMPOSE_PROJECT_LABEL}={}", self.project),
        ])
        .expect("list containers")
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        let label = format!("label={COMPOSE_PROJECT_LABEL}={}", self.project);
        for (list, remove) in [
            (vec!["ps", "-aq"], vec!["rm", "-f"]),
            (vec!["volume", "ls", "-q"], vec!["volume", "rm", "-f"]),
            (vec!["network", "ls", "-q"], vec!["network", "rm"]),
        ] {
            let found = docker(&[list, vec!["--filter", &label]].concat()).unwrap_or_default();
            let ids: Vec<&str> = found.split_whitespace().collect();
            if !ids.is_empty() {
                docker(&[remove, ids].concat());
            }
        }
    }
}

/// A server that answers `version` over TCP and UDP. `on_stop` runs when it
/// is asked to stop.
fn game(version: &str, on_stop: &str) -> String {
    let script = game_script(version, on_stop).join("\n        ");
    // What the author publishes has to answer before the stack is ready.
    let script = format!("nc -ll -p 9000 -e echo web &\n        {script}");
    format!(
        "services:
  game:
    image: {IMAGE}
    ports:
      - \"127.0.0.1::9000\"
    volumes:
      - save:/save
    command:
      - sh
      - -c
      - |
        {script}
volumes:
  save:
"
    )
}

#[tokio::test]
async fn clients_reach_each_version_on_the_same_port_until_it_is_given_up() {
    let Some(stack) = Stack::new("ports") else {
        return;
    };
    stack.deploy(&game("v1", ":"), stack.claimed()).await;
    stack.endpoint.hears("v1-udp\nv1-tcp").await;
    // The author's own port is still only for the proxy.
    let published = docker(&["port", &stack.container(), "9000/tcp"]).unwrap();
    assert!(published.starts_with("127.0.0.1:"), "{published}");

    stack.deploy(&game("v2", ":"), stack.claimed()).await;
    stack.endpoint.hears("v2-udp\nv2-tcp").await;

    stack
        .deploy(&game("v3", ":"), ClaimedPorts::default())
        .await;
    assert_eq!(stack.endpoint.ask(), "", "the port is closed");
}

/// 30 seconds is what every stack used to get, whatever it asked for.
#[tokio::test]
async fn a_world_that_takes_long_to_save_is_saved_before_the_next_version_reads_it() {
    let Some(stack) = Stack::new("save") else {
        return;
    };
    stack
        .deploy(
            &game("v1", "sleep 33; echo world > /save/world"),
            stack.claimed(),
        )
        .await;
    stack.endpoint.hears("v1-udp\nv1-tcp").await;
    stack.deploy(&game("v2", ":"), stack.claimed()).await;
    let saved = docker(&["exec", &stack.container(), "cat", "/save/world"]);
    assert_eq!(saved.as_deref(), Some("world"));
}
