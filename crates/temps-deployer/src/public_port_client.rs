// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A client of a claimed public port (ADR-142), for the tests of the two ways
//! a port is published. It asks from a container of its own, so what it hears
//! came through the published port and not from inside the workload's network.

use std::net::Ipv4Addr;

pub(crate) const IMAGE: &str = "alpine:3.22";

/// A command's standard output, or `None` when it failed.
pub(crate) fn docker(args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("docker")
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Where a test publishes.
#[derive(Clone, Copy)]
pub(crate) struct Endpoint {
    /// The daemon's own address on its default network: one that is not
    /// loopback, and that exists wherever the daemon runs.
    pub address: Ipv4Addr,
    pub port: u16,
}

impl Endpoint {
    /// `None` without a Docker daemon. `id` picks the port: below the
    /// ephemeral range, and another one for every test.
    pub(crate) fn new(id: uuid::Uuid) -> Option<Self> {
        let address = docker(&[
            "network",
            "inspect",
            "bridge",
            "--format",
            "{{(index .IPAM.Config 0).Gateway}}",
        ])?
        .parse()
        .ok()?;
        Some(Self {
            address,
            port: 20_000 + (id.as_u128() % 10_000) as u16,
        })
    }

    /// What a client hears over UDP, then over TCP.
    pub(crate) fn ask(&self) -> String {
        let Self { address, port } = self;
        docker(&[
            "run",
            "--rm",
            IMAGE,
            "sh",
            "-c",
            &format!(
                "echo hi | nc -u -w 2 {address} {port}; nc -w 2 {address} {port} </dev/null; true"
            ),
        ])
        .expect("run a client")
    }

    /// Ask until the server answers on both, as its process may still be
    /// starting when the deployment ends.
    pub(crate) async fn hears(&self, expected: &str) {
        let mut heard = String::new();
        for _ in 0..10 {
            heard = self.ask();
            if heard == expected {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        panic!("expected {expected:?}, heard {heard:?}");
    }
}

/// A shell script that answers `version` over UDP and TCP on port 7777, and
/// runs `on_stop` when it is asked to stop.
pub(crate) fn game_script(version: &str, on_stop: &str) -> [String; 4] {
    [
        format!("trap '{on_stop}; exit 0' TERM"),
        format!("while true; do nc -u -l -p 7777 -e echo {version}-udp; done &"),
        format!("nc -ll -p 7777 -e echo {version}-tcp &"),
        "wait".to_string(),
    ]
}
