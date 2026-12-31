// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The containers and networks of a Docker daemon, as the enforcer sees them.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use async_trait::async_trait;
use bollard::models::{PortSummary, PortSummaryTypeEnum};
use bollard::Docker;
use tracing::info;

use crate::enforcer::{Endpoint, EnforcerError, InstanceSource, ObservedContainer};
use crate::hold::ObservedNetwork;
use crate::nft::PublishedPort;

/// Observes the containers of the local Docker daemon.
pub struct DockerInstanceSource {
    node: String,
    docker: Docker,
    /// Whether this process sees the daemon's host as its own, once known.
    on_host: tokio::sync::OnceCell<bool>,
}

impl DockerInstanceSource {
    pub fn new(node: impl Into<String>, docker: Docker) -> Self {
        Self {
            node: node.into(),
            docker,
            on_host: tokio::sync::OnceCell::new(),
        }
    }

    fn docker_error(&self, operation: &str, reason: String) -> EnforcerError {
        EnforcerError::Docker {
            node: self.node.clone(),
            operation: operation.to_string(),
            reason,
        }
    }

    /// Whether this process uses the network of the daemon's host, rather
    /// than running in a container on one of its bridges.
    async fn runs_on_host(&self) -> Result<bool, EnforcerError> {
        self.on_host
            .get_or_try_init(|| async {
                let mode = temps_docker_util::own_network::helper_network_mode(&self.docker)
                    .await
                    .map_err(|e| self.docker_error("inspect own container", e.to_string()))?;
                let on_host = mode == "host";
                if !on_host {
                    info!(
                        node = %self.node,
                        "Temps runs in a container of this Docker daemon: a new container is not \
                         held until it is identified, because holding Temps itself or its \
                         database after a restart would leave nothing to let them go"
                    );
                }
                Ok(on_host)
            })
            .await
            .copied()
    }
}

#[async_trait]
impl InstanceSource for DockerInstanceSource {
    async fn observe(&self) -> Result<Vec<ObservedContainer>, EnforcerError> {
        let summaries = self
            .docker
            .list_containers(Some(bollard::query_parameters::ListContainersOptions {
                all: false,
                ..Default::default()
            }))
            .await
            .map_err(|e| EnforcerError::Docker {
                node: self.node.clone(),
                operation: "list containers".to_string(),
                reason: e.to_string(),
            })?;
        Ok(summaries
            .into_iter()
            .filter_map(|summary| {
                let id = summary.id?;
                let name = summary
                    .names
                    .and_then(|names| names.into_iter().next())
                    .map(|n| n.trim_start_matches('/').to_string())
                    .unwrap_or_default();
                let host_network = summary
                    .host_config
                    .and_then(|host| host.network_mode)
                    .is_some_and(|mode| mode == "host");
                let endpoints = summary
                    .network_settings
                    .and_then(|s| s.networks)
                    .map(|networks| {
                        let mut endpoints: Vec<Endpoint> = networks
                            .into_iter()
                            .map(|(network, e)| Endpoint {
                                network,
                                endpoint_id: e.endpoint_id.unwrap_or_default(),
                                mac: e.mac_address.filter(|m| !m.is_empty()),
                                ipv4: e.ip_address.and_then(|a| a.parse().ok()),
                                ipv6: e.global_ipv6_address.and_then(|a| a.parse().ok()),
                            })
                            .collect();
                        endpoints.sort_by(|a, b| a.network.cmp(&b.network));
                        endpoints
                    })
                    .unwrap_or_default();
                Some(ObservedContainer {
                    id,
                    name,
                    labels: summary.labels.unwrap_or_default(),
                    endpoints,
                    host_network,
                    published: summary
                        .ports
                        .unwrap_or_default()
                        .iter()
                        .flat_map(published_port)
                        .collect(),
                })
            })
            .collect())
    }

    async fn networks(&self) -> Result<Vec<ObservedNetwork>, EnforcerError> {
        if !self.runs_on_host().await? {
            return Ok(Vec::new());
        }
        let networks = self
            .docker
            .list_networks(None::<bollard::query_parameters::ListNetworksOptions>)
            .await
            .map_err(|e| self.docker_error("list networks", e.to_string()))?;
        Ok(networks
            .into_iter()
            .filter_map(ObservedNetwork::from_docker)
            .collect())
    }

    async fn pid(&self, container_id: &str) -> Result<Option<i64>, EnforcerError> {
        match self.docker.inspect_container(container_id, None).await {
            Ok(inspect) => Ok(inspect.state.and_then(|s| s.pid).filter(|p| *p > 0)),
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(None),
            Err(e) => Err(EnforcerError::Docker {
                node: self.node.clone(),
                operation: format!("inspect container {container_id}"),
                reason: e.to_string(),
            }),
        }
    }
}

/// Where a port mapping listens on the host. Docker names no address when it
/// listens on all of them; policies cover TCP and UDP only.
fn published_port(port: &PortSummary) -> Vec<PublishedPort> {
    let udp = match port.typ {
        Some(PortSummaryTypeEnum::UDP) => true,
        Some(PortSummaryTypeEnum::SCTP) => return Vec::new(),
        Some(PortSummaryTypeEnum::TCP | PortSummaryTypeEnum::EMPTY) | None => false,
    };
    let Some(number) = port.public_port.filter(|p| *p > 0) else {
        return Vec::new();
    };
    let addresses = match port.ip.as_deref().map(str::parse::<IpAddr>) {
        Some(Ok(address)) => vec![address],
        _ => vec![
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        ],
    };
    addresses
        .into_iter()
        .map(|address| PublishedPort {
            address,
            port: number,
            udp,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapping(ip: Option<&str>, public: Option<u16>, typ: PortSummaryTypeEnum) -> PortSummary {
        PortSummary {
            ip: ip.map(str::to_string),
            private_port: 5432,
            public_port: public,
            typ: Some(typ),
        }
    }

    #[test]
    fn only_ports_open_on_the_host_are_published() {
        use PortSummaryTypeEnum::{SCTP, TCP, UDP};
        assert_eq!(
            published_port(&mapping(Some("192.0.2.4"), Some(15432), UDP)),
            [PublishedPort {
                address: "192.0.2.4".parse().unwrap(),
                port: 15432,
                udp: true
            }]
        );
        assert!(
            published_port(&mapping(None, None, TCP)).is_empty(),
            "exposed only"
        );
        assert!(published_port(&mapping(Some("0.0.0.0"), Some(1), SCTP)).is_empty());
        assert_eq!(
            published_port(&mapping(None, Some(15432), TCP)).len(),
            2,
            "every address of both families"
        );
    }
}
