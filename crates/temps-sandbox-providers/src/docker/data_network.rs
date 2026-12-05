// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A sandbox's data network, which joins it to the services it may reach:
//! creating it in the sandbox network range, and removing it once no sandbox
//! is attached to it any more.
//!
//! Each holds a subnet for as long as it exists. Before, nothing removed one,
//! so every sandbox ever joined to a service kept a slice of the host's
//! address space after it was destroyed.

use super::*;

/// Label (value `"true"`) on every sandbox data network.
pub(super) const SANDBOX_DATA_NETWORK_LABEL: &str = "sh.temps.sandbox-data-network";

/// Label naming the sandbox container a data network was created for. Read
/// by operators; removal never trusts it and checks which sandboxes are
/// attached instead, since networks created before it carry none.
pub(super) const SANDBOX_DATA_NETWORK_OWNER_LABEL: &str = "sh.temps.sandbox-data-network-for";

/// Every sandbox data network is named this, then the sandbox's opaque id.
pub(super) const SANDBOX_DATA_NETWORK_PREFIX: &str = "temps-sandbox-data-";

/// The request for a sandbox's data network, before its subnet is chosen.
pub(super) fn sandbox_data_network_request(
    network_name: &str,
    container_name: &str,
) -> bollard::models::NetworkCreateRequest {
    bollard::models::NetworkCreateRequest {
        name: network_name.to_string(),
        driver: Some("bridge".to_string()),
        internal: Some(true),
        enable_ipv6: Some(false),
        labels: Some(HashMap::from([
            (SANDBOX_DATA_NETWORK_LABEL.to_string(), "true".to_string()),
            (
                SANDBOX_DATA_NETWORK_OWNER_LABEL.to_string(),
                container_name.to_string(),
            ),
        ])),
        ..Default::default()
    }
}

/// The data networks among a container's networks.
pub(super) fn data_networks_of(info: &bollard::models::ContainerInspectResponse) -> Vec<String> {
    info.network_settings
        .as_ref()
        .and_then(|settings| settings.networks.as_ref())
        .map(|networks| {
            networks
                .keys()
                .filter(|name| name.starts_with(SANDBOX_DATA_NETWORK_PREFIX))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// Whether `network` is a sandbox data network at least `min_age` old.
pub(super) fn is_reapable_data_network(
    network: &bollard::models::Network,
    now_unix: i64,
    min_age: std::time::Duration,
) -> bool {
    let labelled = network
        .labels
        .as_ref()
        .and_then(|labels| labels.get(SANDBOX_DATA_NETWORK_LABEL))
        .is_some_and(|value| value == "true");
    let named = network
        .name
        .as_deref()
        .is_some_and(|name| name.starts_with(SANDBOX_DATA_NETWORK_PREFIX));
    let old_enough = network
        .created
        .and_then(|created| now_unix.checked_sub(created.unix_timestamp()))
        .and_then(|age| u64::try_from(age).ok())
        .is_some_and(|age| age >= min_age.as_secs());
    labelled && named && old_enough
}

impl DockerSandboxProvider {
    /// Create the data network `network_name` for sandbox `container_name`,
    /// with a block of the sandbox network range as its subnet. When the
    /// range is full, networks no sandbox uses any more are removed and the
    /// create is tried once more.
    pub(super) async fn create_sandbox_data_network(
        &self,
        network_name: &str,
        container_name: &str,
    ) -> Result<(), AgentError> {
        let pool = configured_pool();
        let request = sandbox_data_network_request(network_name, container_name);
        let mut created = shared_allocator()
            .create_network(&self.docker, request.clone(), &pool)
            .await;
        if created.as_ref().is_err_and(SubnetPoolError::is_exhausted) {
            let gateway = self
                .config
                .preview_gateway_container_name
                .read()
                .await
                .clone();
            if self.reap_orphaned_networks(&gateway).await > 0 {
                created = shared_allocator()
                    .create_network(&self.docker, request, &pool)
                    .await;
            }
        }
        let subnet = created.map_err(|source| sandbox_network_error(container_name, &source))?;
        tracing::info!(
            network = network_name,
            sandbox = container_name,
            %subnet,
            "Created sandbox data network"
        );
        Ok(())
    }

    /// The data networks of a sandbox container, read before it is removed:
    /// afterwards Docker no longer says which networks it was on.
    pub(super) async fn sandbox_data_networks(&self, container: &str) -> Vec<String> {
        match self
            .docker
            .inspect_container(
                container,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
        {
            Ok(info) => data_networks_of(&info),
            Err(error) if docker_error_is_not_found(&error) => Vec::new(),
            Err(error) => {
                tracing::warn!(
                    container,
                    "Could not read the data networks of sandbox container before removing it; \
                     the next start-up sweep removes them: {error}"
                );
                Vec::new()
            }
        }
    }

    /// Remove the data network `name` unless a sandbox container, running or
    /// stopped, is still on it: a stopped sandbox gets its endpoint back from
    /// this network when it starts. The service containers on it are
    /// disconnected first; the network exists only to join them to that
    /// sandbox. Returns whether the network was removed.
    pub(super) async fn remove_data_network_if_unused(&self, name: &str) -> bool {
        let sandboxes = self
            .docker
            .list_containers(Some(bollard::query_parameters::ListContainersOptions {
                all: true,
                filters: Some(HashMap::from([
                    ("network".to_string(), vec![name.to_string()]),
                    (
                        "label".to_string(),
                        vec![format!("{SANDBOX_CONTAINER_LABEL}=true")],
                    ),
                ])),
                ..Default::default()
            }))
            .await;
        match sandboxes {
            Ok(sandboxes) if sandboxes.is_empty() => {}
            Ok(_) => return false,
            Err(error) => {
                tracing::warn!(
                    network = name,
                    "Could not list the sandboxes on data network before removing it: {error}"
                );
                return false;
            }
        }
        let network = match self
            .docker
            .inspect_network(
                name,
                None::<bollard::query_parameters::InspectNetworkOptions>,
            )
            .await
        {
            Ok(network) => network,
            Err(error) if docker_error_is_not_found(&error) => return false,
            Err(error) => {
                tracing::warn!(
                    network = name,
                    "Could not inspect data network before removing it: {error}"
                );
                return false;
            }
        };
        let labelled = network
            .labels
            .as_ref()
            .and_then(|labels| labels.get(SANDBOX_DATA_NETWORK_LABEL))
            .is_some_and(|value| value == "true");
        if !labelled {
            return false;
        }
        for container in network.containers.unwrap_or_default().into_keys() {
            if let Err(error) = self
                .docker
                .disconnect_network(
                    name,
                    bollard::models::NetworkDisconnectRequest {
                        container: container.clone(),
                        force: Some(true),
                    },
                )
                .await
            {
                tracing::warn!(
                    network = name,
                    container = %container,
                    "Could not disconnect a service from an unused data network: {error}"
                );
            }
        }
        match self.docker.remove_network(name).await {
            Ok(()) => true,
            Err(error) if docker_error_is_not_found(&error) => false,
            Err(error) => {
                tracing::warn!(
                    network = name,
                    "Could not remove unused sandbox data network: {error}"
                );
                false
            }
        }
    }

    /// Remove the data networks at least `min_age` old that no sandbox
    /// container is on: those of sandboxes destroyed before data networks
    /// were removed with them, or whose removal failed. The age keeps a
    /// network that is being set up for a sandbox right now. Returns how many
    /// were removed.
    pub(super) async fn reap_orphaned_data_networks(&self, min_age: std::time::Duration) -> usize {
        let networks = match self
            .docker
            .list_networks(Some(
                bollard::query_parameters::ListNetworksOptionsBuilder::new()
                    .filters(&HashMap::from([(
                        "label".to_string(),
                        vec![format!("{SANDBOX_DATA_NETWORK_LABEL}=true")],
                    )]))
                    .build(),
            ))
            .await
        {
            Ok(networks) => networks,
            Err(error) => {
                tracing::warn!("Could not list sandbox data networks to reap orphans: {error}");
                return 0;
            }
        };
        let now_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| {
                i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
            });
        let mut reaped = 0;
        for network in &networks {
            if !is_reapable_data_network(network, now_unix, min_age) {
                continue;
            }
            let Some(name) = network.name.as_deref() else {
                continue;
            };
            if self.remove_data_network_if_unused(name).await {
                tracing::info!(
                    network = name,
                    "Removed data network of a sandbox that no longer exists"
                );
                reaped += 1;
            }
        }
        reaped
    }

    /// Give back the subnets of every sandbox network nothing needs: isolated
    /// networks of stopped or missing sandboxes, and data networks of
    /// missing ones. `gateway` is this instance's preview gateway, read by
    /// the caller (which may already hold its lock).
    pub(super) async fn reap_orphaned_networks(&self, gateway: &str) -> usize {
        self.reap_orphaned_sandbox_networks(gateway, ORPHANED_NETWORK_MIN_AGE)
            .await
            + self
                .reap_orphaned_data_networks(ORPHANED_NETWORK_MIN_AGE)
                .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn network(name: &str, labelled: bool, created_unix: i64) -> bollard::models::Network {
        bollard::models::Network {
            name: Some(name.to_string()),
            labels: labelled.then(|| {
                HashMap::from([(SANDBOX_DATA_NETWORK_LABEL.to_string(), "true".to_string())])
            }),
            created: bollard::models::BollardDate::from_unix_timestamp(created_unix).ok(),
            ..Default::default()
        }
    }

    #[test]
    fn only_old_enough_labelled_data_networks_are_reaped() {
        let min_age = std::time::Duration::from_secs(600);
        let now = 1_000_000;
        assert!(is_reapable_data_network(
            &network("temps-sandbox-data-abc", true, now - 601),
            now,
            min_age
        ));
        // Being set up right now.
        assert!(!is_reapable_data_network(
            &network("temps-sandbox-data-abc", true, now - 30),
            now,
            min_age
        ));
        // Not ours: unlabelled, or labelled under another name.
        assert!(!is_reapable_data_network(
            &network("temps-sandbox-data-abc", false, now - 601),
            now,
            min_age
        ));
        assert!(!is_reapable_data_network(
            &network("someone-elses-network", true, now - 601),
            now,
            min_age
        ));
    }

    #[test]
    fn a_data_network_request_is_internal_labelled_and_names_its_sandbox() {
        let request = sandbox_data_network_request("temps-sandbox-data-abc", "temps-sandbox-x");
        assert_eq!(request.internal, Some(true));
        assert_eq!(request.enable_ipv6, Some(false));
        let labels = request.labels.expect("labels");
        assert_eq!(
            labels.get(SANDBOX_DATA_NETWORK_LABEL).map(String::as_str),
            Some("true")
        );
        assert_eq!(
            labels
                .get(SANDBOX_DATA_NETWORK_OWNER_LABEL)
                .map(String::as_str),
            Some("temps-sandbox-x")
        );
        assert!(request.ipam.is_none(), "the allocator sets the subnet");
    }

    #[test]
    fn only_data_networks_are_read_from_a_container() {
        let info = bollard::models::ContainerInspectResponse {
            network_settings: Some(bollard::models::NetworkSettings {
                networks: Some(HashMap::from([
                    ("temps-sandbox-data-abc".to_string(), Default::default()),
                    ("temps-sandbox-net-v3-x".to_string(), Default::default()),
                ])),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(data_networks_of(&info), vec!["temps-sandbox-data-abc"]);
        assert!(data_networks_of(&Default::default()).is_empty());
    }

    /// Against a real daemon, with networks and containers of its own: a data
    /// network gets a block of the sandbox network range, survives while a
    /// stopped sandbox is still on it (the sandbox needs it to start), and is
    /// removed once the sandbox is gone, taking the running service off it
    /// without stopping the service. Skips without Docker or a local image.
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
        for candidate in ["alpine:3.20", "alpine:latest", "busybox:latest"] {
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
        let provider = DockerSandboxProvider::new(docker.clone(), DockerSandboxConfig::default());
        let id = format!("{:012x}", rand::random::<u64>() & 0xffff_ffff_ffff);
        let network = format!("{SANDBOX_DATA_NETWORK_PREFIX}test{id}");
        let sandbox = format!("data-net-life-sandbox-{id}");
        let service = format!("data-net-life-service-{id}");

        let outcome = tokio::spawn({
            let (docker, network, sandbox, service) = (
                docker.clone(),
                network.clone(),
                sandbox.clone(),
                service.clone(),
            );
            async move {
                provider
                    .create_sandbox_data_network(&network, &sandbox)
                    .await
                    .expect("create the data network");
                let inspected = docker
                    .inspect_network(
                        &network,
                        None::<bollard::query_parameters::InspectNetworkOptions>,
                    )
                    .await
                    .expect("inspect the data network");
                let subnet: ipnet::Ipv4Net = inspected
                    .ipam
                    .and_then(|ipam| ipam.config)
                    .and_then(|config| config.into_iter().next())
                    .and_then(|config| config.subnet)
                    .expect("an explicit subnet")
                    .parse()
                    .expect("an IPv4 subnet");
                assert!(configured_pool().range().contains(&subnet), "{subnet}");
                assert_eq!(subnet.prefix_len(), configured_pool().prefix_len());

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
                    provider.sandbox_data_networks(&sandbox).await,
                    vec![network.clone()]
                );
                assert!(
                    !provider.remove_data_network_if_unused(&network).await,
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
                assert!(provider.remove_data_network_if_unused(&network).await);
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
            }
        })
        .await;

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
}
