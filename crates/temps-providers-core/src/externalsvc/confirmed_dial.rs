// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Connecting to a managed container at the address the Docker daemon reports.
//!
//! A control plane that runs in a container reaches the managed services on
//! its own daemon over the Temps network ([`super::dial`]). That network is
//! shared with workloads, and Docker's embedded DNS answers for every name
//! and alias any endpoint on it registers. A connection that carries a
//! service's credentials therefore never resolves the container's name there:
//! it asks the daemon for the container with that name (container names are
//! unique per daemon, aliases are not) and dials the address the daemon
//! reports for it on the Temps network.
//!
//! The container found must also be the service, not something that took its
//! name: one Temps labels as an application or a sandbox, or as a different
//! managed service, is refused. A container without those labels is accepted,
//! since containers created before the labels existed, S3 engines and imported
//! containers carry none.

use std::net::IpAddr;

use bollard::models::ContainerInspectResponse;
use bollard::Docker;
use temps_core::managed_service_address::{
    control_plane_dial_target, ContainerEndpoint, DialTargetSource, HostForm,
};
use temps_core::ExecutionEnvironment;

/// Label Temps puts on application containers.
const APP_CONTAINER_LABEL: &str = "sh.temps.deploy_id";
/// Label Temps puts on sandbox containers.
const SANDBOX_CONTAINER_LABEL: &str = "sh.temps.sandbox";
/// Label naming the managed service container a database container is.
const SERVICE_NAME_LABEL: &str = "sh.temps.service.name";

/// Why a managed container's address could not be confirmed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfirmedAddressError {
    #[error(
        "Cannot confirm the address of managed container '{container}' with the Docker daemon, \
         so no connection was made: inspecting it failed: {reason}"
    )]
    InspectFailed { container: String, reason: String },

    #[error(
        "Refusing to connect to managed container '{container}': the container with that name \
         is {found}, not the managed service. Rename or remove that container, then restart \
         the service"
    )]
    NotTheService { container: String, found: String },

    #[error(
        "Managed container '{container}' is not attached to the '{network}' network, which this \
         containerized Temps reaches managed services through. Restart the service so Temps \
         reattaches it"
    )]
    NotOnNetwork { container: String, network: String },

    #[error(
        "Cannot confirm the address of managed container '{container}': Docker is unavailable \
         ({reason}), so no connection was made"
    )]
    DockerUnavailable { container: String, reason: String },
}

/// The address `info` has on `network`: IPv4, else its global IPv6 address.
pub fn address_on_network(info: &ContainerInspectResponse, network: &str) -> Option<IpAddr> {
    let endpoint = info
        .network_settings
        .as_ref()?
        .networks
        .as_ref()?
        .get(network)?;
    [&endpoint.ip_address, &endpoint.global_ipv6_address]
        .into_iter()
        .flatten()
        .find_map(|address| address.trim().parse().ok())
}

/// What the container in `info`, found under `container_name`, is when it is
/// positively something other than that managed service; `None` otherwise.
/// Imports apply the same policy ([`other_identity_of`]), so a container is
/// never registered that every later connection would refuse.
pub fn other_identity(info: &ContainerInspectResponse, container_name: &str) -> Option<String> {
    other_identity_of(info.config.as_ref()?.labels.as_ref()?, container_name)
}

/// [`other_identity`] from a container's labels (as a container listing
/// reports them).
pub fn other_identity_of(
    labels: &std::collections::HashMap<String, String>,
    container_name: &str,
) -> Option<String> {
    if labels.contains_key(APP_CONTAINER_LABEL) {
        return Some("an application container".to_string());
    }
    if labels
        .get(SANDBOX_CONTAINER_LABEL)
        .is_some_and(|value| value == "true")
    {
        return Some("a sandbox".to_string());
    }
    match labels.get(SERVICE_NAME_LABEL) {
        Some(name) if name != container_name => {
            Some(format!("the managed service container '{name}'"))
        }
        _ => None,
    }
}

/// What the container in `info` is when Docker resolved `reference` to a
/// container other than the one named (or with the full ID) `reference`: by a
/// prefix of its ID. `None` when it is that container.
fn other_container(info: &ContainerInspectResponse, reference: &str) -> Option<String> {
    let name = info
        .name
        .as_deref()
        .map(|name| name.trim_start_matches('/'))
        .unwrap_or("");
    let id = info.id.as_deref().unwrap_or("");
    if name == reference || (!id.is_empty() && id == reference) {
        return None;
    }
    Some(format!(
        "container '{name}', which Docker matched by a prefix of its ID ({id})"
    ))
}

/// The address the daemon reports for managed container `container_name` on
/// the Temps network, once it is confirmed to be that service.
pub async fn confirmed_container_address(
    docker: &Docker,
    container_name: &str,
) -> Result<IpAddr, ConfirmedAddressError> {
    let info = docker
        .inspect_container(
            container_name,
            None::<bollard::query_parameters::InspectContainerOptions>,
        )
        .await
        .map_err(|error| ConfirmedAddressError::InspectFailed {
            container: container_name.to_string(),
            reason: error.to_string(),
        })?;
    // Docker answers an inspect by name with a container whose ID merely
    // starts with that name when no container has the name itself (the
    // service's container was removed): only the container with exactly
    // this name, or this full ID, is the service.
    if let Some(found) = other_container(&info, container_name) {
        return Err(ConfirmedAddressError::NotTheService {
            container: container_name.to_string(),
            found,
        });
    }
    if let Some(found) = other_identity(&info, container_name) {
        return Err(ConfirmedAddressError::NotTheService {
            container: container_name.to_string(),
            found,
        });
    }
    let network = temps_core::NETWORK_NAME.as_str();
    address_on_network(&info, network).ok_or_else(|| ConfirmedAddressError::NotOnNetwork {
        container: container_name.to_string(),
        network: network.to_string(),
    })
}

/// `address` as `form` writes a host.
fn host_in_form(address: IpAddr, form: HostForm) -> String {
    match form {
        HostForm::Bare => address.to_string(),
        HostForm::UrlAuthority => temps_core::node_address::url_host(&address.to_string()),
    }
}

/// Where this process connects to the managed service stored at
/// `stored_host:stored_port` in container `container_name`, whose engine
/// listens on `internal_port` there: like [`super::dial::control_plane_endpoint`],
/// except that a connection over the Temps network goes to the address the
/// daemon confirms ([`confirmed_container_address`]), never to the name.
pub async fn confirmed_endpoint(
    docker: &Docker,
    stored_host: &str,
    stored_port: u16,
    container_name: &str,
    internal_port: u16,
    form: HostForm,
) -> Result<(String, u16), ConfirmedAddressError> {
    confirmed_endpoint_for_environment(
        docker,
        temps_core::runtime::execution_environment_compatibility(),
        stored_host,
        stored_port,
        container_name,
        internal_port,
        form,
    )
    .await
}

/// [`confirmed_endpoint`] for an explicit execution environment.
pub async fn confirmed_endpoint_for_environment(
    docker: &Docker,
    execution_environment: ExecutionEnvironment,
    stored_host: &str,
    stored_port: u16,
    container_name: &str,
    internal_port: u16,
    form: HostForm,
) -> Result<(String, u16), ConfirmedAddressError> {
    let container = ContainerEndpoint {
        name: container_name.to_string(),
        port: internal_port,
    };
    let target = control_plane_dial_target(
        execution_environment,
        stored_host,
        stored_port,
        None,
        Some(&container),
    );
    if target.source != DialTargetSource::ContainerNetwork {
        return Ok((target.host, target.port));
    }
    let address = confirmed_container_address(docker, container_name).await?;
    Ok((host_in_form(address, form), target.port))
}

/// [`confirmed_endpoint`] for callers that hold ports as strings. Ports that
/// are not TCP ports leave the stored address as it is, as
/// [`super::dial::engine_dial_address`] does.
pub async fn confirmed_dial_address(
    docker: &Docker,
    stored_host: &str,
    stored_port: &str,
    container_name: &str,
    internal_port: &str,
    form: HostForm,
) -> Result<(String, String), ConfirmedAddressError> {
    confirmed_dial_address_for_environment(
        docker,
        temps_core::runtime::execution_environment_compatibility(),
        stored_host,
        stored_port,
        container_name,
        internal_port,
        form,
    )
    .await
}

/// [`confirmed_dial_address`] for an explicit execution environment.
pub async fn confirmed_dial_address_for_environment(
    docker: &Docker,
    execution_environment: ExecutionEnvironment,
    stored_host: &str,
    stored_port: &str,
    container_name: &str,
    internal_port: &str,
    form: HostForm,
) -> Result<(String, String), ConfirmedAddressError> {
    let (Ok(published), Ok(internal)) = (
        stored_port.trim().parse::<u16>(),
        internal_port.trim().parse::<u16>(),
    ) else {
        return Ok((stored_host.to_string(), stored_port.to_string()));
    };
    let (host, port) = confirmed_endpoint_for_environment(
        docker,
        execution_environment,
        stored_host,
        published,
        container_name,
        internal,
        form,
    )
    .await?;
    Ok((host, port.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use temps_docker_capture::{FakeDocker, Method};

    /// A daemon answering an inspect of `container` with `body`, which names
    /// that container unless it says otherwise.
    async fn daemon_with(container: &str, mut body: serde_json::Value) -> FakeDocker {
        if let Some(object) = body.as_object_mut() {
            object
                .entry("Name")
                .or_insert_with(|| serde_json::json!(format!("/{container}")));
        }
        let fake = FakeDocker::start().await.unwrap();
        fake.respond(
            Method::GET,
            &format!("/containers/{container}/json"),
            200,
            body,
        );
        fake
    }

    fn on_temps_network(address: &str, labels: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "Id": "0123456789ab",
            "Config": { "Labels": labels },
            "NetworkSettings": {
                "Networks": {
                    (temps_core::NETWORK_NAME.as_str()): { "IPAddress": address },
                },
            },
        })
    }

    #[tokio::test]
    async fn a_containerized_process_dials_the_daemon_reported_address_not_the_name() {
        let fake = daemon_with(
            "postgres-orders",
            on_temps_network(
                "10.213.0.7",
                serde_json::json!({ SERVICE_NAME_LABEL: "postgres-orders" }),
            ),
        )
        .await;

        let address = confirmed_dial_address_for_environment(
            &fake.docker(),
            ExecutionEnvironment::Docker,
            "localhost",
            "15432",
            "postgres-orders",
            "5432",
            HostForm::Bare,
        )
        .await
        .unwrap();

        assert_eq!(address, ("10.213.0.7".to_string(), "5432".to_string()));
    }

    #[tokio::test]
    async fn an_ipv6_address_is_bracketed_for_url_clients() {
        let fake = daemon_with(
            "redis-cache",
            serde_json::json!({
                "Id": "0123456789ab",
                "NetworkSettings": {
                    "Networks": {
                        (temps_core::NETWORK_NAME.as_str()): {
                            "IPAddress": "",
                            "GlobalIPv6Address": "fd00::7",
                        },
                    },
                },
            }),
        )
        .await;

        let (host, port) = confirmed_endpoint_for_environment(
            &fake.docker(),
            ExecutionEnvironment::Docker,
            "localhost",
            16379,
            "redis-cache",
            6379,
            HostForm::UrlAuthority,
        )
        .await
        .unwrap();

        assert_eq!((host.as_str(), port), ("[fd00::7]", 6379));
    }

    #[tokio::test]
    async fn a_container_that_took_the_name_is_refused() {
        for (labels, found) in [
            (
                serde_json::json!({ APP_CONTAINER_LABEL: "41" }),
                "application",
            ),
            (
                serde_json::json!({ SANDBOX_CONTAINER_LABEL: "true" }),
                "sandbox",
            ),
            (
                serde_json::json!({ SERVICE_NAME_LABEL: "postgres-billing" }),
                "postgres-billing",
            ),
        ] {
            let fake = daemon_with("postgres-orders", on_temps_network("10.213.0.8", labels)).await;

            let error = confirmed_container_address(&fake.docker(), "postgres-orders")
                .await
                .unwrap_err();

            assert!(
                matches!(error, ConfirmedAddressError::NotTheService { .. }),
                "{error}"
            );
            assert!(error.to_string().contains(found), "{error}");
        }
    }

    /// With the service's container gone, Docker answers an inspect of its
    /// name with a container whose ID starts with that name: that one is
    /// refused, and no credential is sent to it.
    #[tokio::test]
    async fn a_container_matched_by_an_id_prefix_is_refused() {
        let mut body = on_temps_network("10.213.0.9", serde_json::json!({}));
        body["Name"] = serde_json::json!("/unrelated-cache");
        body["Id"] = serde_json::json!("abc0123456789");
        let fake = daemon_with("abc", body).await;

        let error = confirmed_container_address(&fake.docker(), "abc")
            .await
            .unwrap_err();

        assert!(
            matches!(error, ConfirmedAddressError::NotTheService { .. }),
            "{error}"
        );
        assert!(error.to_string().contains("unrelated-cache"), "{error}");

        // Its full ID names it exactly.
        let mut body = on_temps_network("10.213.0.9", serde_json::json!({}));
        body["Name"] = serde_json::json!("/unrelated-cache");
        body["Id"] = serde_json::json!("abc0123456789");
        let fake = daemon_with("abc0123456789", body).await;
        assert!(confirmed_container_address(&fake.docker(), "abc0123456789")
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn a_container_off_the_temps_network_or_missing_is_an_error() {
        let fake = daemon_with(
            "postgres-orders",
            serde_json::json!({
                "Id": "0123456789ab",
                "NetworkSettings": { "Networks": { "bridge": { "IPAddress": "172.17.0.4" } } },
            }),
        )
        .await;
        let error = confirmed_container_address(&fake.docker(), "postgres-orders")
            .await
            .unwrap_err();
        assert!(
            matches!(error, ConfirmedAddressError::NotOnNetwork { .. }),
            "{error}"
        );

        let error = confirmed_container_address(&fake.docker(), "postgres-gone")
            .await
            .unwrap_err();
        assert!(
            matches!(error, ConfirmedAddressError::InspectFailed { .. }),
            "{error}"
        );
    }

    #[tokio::test]
    async fn the_host_and_explicit_hosts_never_ask_the_daemon() {
        let fake = FakeDocker::start().await.unwrap();

        let host = confirmed_dial_address_for_environment(
            &fake.docker(),
            ExecutionEnvironment::Host,
            "localhost",
            "15432",
            "postgres-orders",
            "5432",
            HostForm::Bare,
        )
        .await
        .unwrap();
        let explicit = confirmed_dial_address_for_environment(
            &fake.docker(),
            ExecutionEnvironment::Docker,
            "db.internal.example",
            "5432",
            "postgres-orders",
            "5432",
            HostForm::Bare,
        )
        .await
        .unwrap();

        assert_eq!(host, ("localhost".to_string(), "15432".to_string()));
        assert_eq!(
            explicit,
            ("db.internal.example".to_string(), "5432".to_string())
        );
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    }
}
