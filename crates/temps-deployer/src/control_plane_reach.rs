// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether a container on the app network can open a connection to an
//! address, tried from inside a running container's network namespace.
//!
//! A connection opened by the Temps process itself proves nothing about
//! containers: it leaves from the host, past none of the bridge's routes or
//! the firewall rules that filter traffic from it. This is the outbound
//! counterpart of [`crate::resolver_reachability`], which asks the same
//! question about the DNS resolver.

use std::net::SocketAddr;
use std::time::Duration;

use temps_network::resolver_access::{tcp_connect_in_process_netns, NetnsConnectError};

use crate::docker::network::running_container_pid_on_network;

/// What trying to connect from a container's network found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerConnect {
    /// A connection opened to one of the targets.
    Connected { container: String },
    /// The namespace was entered and no target accepted a connection.
    Failed { container: String, error: String },
    /// Nothing runs on the app network, so nothing is affected and there is
    /// nowhere to try from.
    NoContainer,
    /// A container runs, but its namespace could not be entered (not Linux,
    /// or Temps lacks `CAP_SYS_ADMIN`): nothing was tried.
    Unverified { container: String, reason: String },
}

/// Name of one running container on `network`, when there is one.
pub async fn running_container(docker: &temps_core::DockerHandle, network: &str) -> Option<String> {
    running_container_pid_on_network(docker, network)
        .await
        .map(|(container, _)| container)
}

/// Try each of `targets` in turn from one running container of `network`,
/// stopping at the first that accepts a connection.
pub async fn connect_from_container(
    docker: &temps_core::DockerHandle,
    network: &str,
    targets: &[SocketAddr],
    timeout: Duration,
) -> ContainerConnect {
    let Some((container, pid)) = running_container_pid_on_network(docker, network).await else {
        return ContainerConnect::NoContainer;
    };
    let mut last_error = "no address to connect to".to_string();
    for target in targets {
        match tcp_connect_in_process_netns(pid, *target, timeout).await {
            Ok(()) => return ContainerConnect::Connected { container },
            Err(NetnsConnectError::Namespace(error)) => {
                return ContainerConnect::Unverified {
                    container,
                    reason: error.to_string(),
                }
            }
            Err(error @ NetnsConnectError::Connect { .. }) => {
                last_error = error.to_string();
            }
        }
    }
    ContainerConnect::Failed {
        container,
        error: last_error,
    }
}
