// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What an edit of a service on a worker node may change.
//!
//! Temps does not replace a worker's container, so a setting the container is
//! created with cannot change there. Such an edit is refused before anything
//! is stored or stopped; the others are stored and leave the container alone.

use std::collections::{BTreeSet, HashMap};

use bollard::models::ContainerInspectResponse;
use serde_json::Value;
use temps_entities::external_services;
use tracing::warn;

use crate::externalsvc::ServiceType;
use crate::remote_service_client::RemoteServiceClient;
use crate::services::{ExternalServiceError, ExternalServiceManager};
use crate::workload::runtime::ContainerSnapshot;

/// Editable settings no container is created with: Temps reads them from the
/// stored configuration only.
const STORED_ONLY: [&str; 2] = ["buckets", "ssl_mode"];

/// `None` for a setting without a value: absent, null, empty or an empty map.
/// Numbers and their text are the same value.
fn value_of(parameters: &HashMap<String, Value>, name: &str) -> Option<Value> {
    match parameters.get(name)? {
        Value::Null => None,
        Value::String(text) if text.is_empty() => None,
        Value::Object(map) if map.is_empty() => None,
        Value::Number(number) => Some(Value::String(number.to_string())),
        other => Some(other.clone()),
    }
}

/// The settings whose value differs and which a container is created with.
fn container_settings_changed(
    stored: &HashMap<String, Value>,
    wanted: &HashMap<String, Value>,
) -> Vec<String> {
    stored
        .keys()
        .chain(wanted.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|name| !STORED_ONLY.contains(&name.as_str()))
        .filter(|name| value_of(stored, name) != value_of(wanted, name))
        .cloned()
        .collect()
}

/// The settings a request names a value for and which a container is created
/// with, the same or not as the stored one.
pub(super) fn container_settings_asked_for(
    parameters: &HashMap<String, Value>,
    environment: bool,
) -> BTreeSet<String> {
    parameters
        .keys()
        .map(String::as_str)
        .chain(environment.then_some(crate::env_overrides::ENV_OVERRIDES_PARAMETER))
        .filter(|name| !STORED_ONLY.contains(name))
        .map(str::to_string)
        .collect()
}

/// The host ports the container is published on: what Docker reports while it
/// runs, else what it was created with. Empty when neither names one, as for a
/// stopped container whose port was left to Docker.
fn published_host_ports(inspect: &ContainerInspectResponse) -> BTreeSet<&str> {
    let running = inspect
        .network_settings
        .as_ref()
        .and_then(|network| network.ports.as_ref());
    let created = inspect
        .host_config
        .as_ref()
        .and_then(|host| host.port_bindings.as_ref());
    [running, created]
        .into_iter()
        .flatten()
        .map(|ports| {
            ports
                .values()
                .flatten()
                .flatten()
                .filter_map(|binding| binding.host_port.as_deref())
                .filter(|port| !port.is_empty() && *port != "0")
                .collect::<BTreeSet<_>>()
        })
        .find(|ports| !ports.is_empty())
        .unwrap_or_default()
}

/// Whether the container runs with the wanted value of `setting`. `None` when
/// that can't be told from the container.
///
/// `Some(true)` for a value that differs from the stored one means that storing
/// it corrects the record and needs no new container: an edit used to be stored
/// even though the container never got it.
fn container_has(
    snapshot: &ContainerSnapshot,
    setting: &str,
    stored: &HashMap<String, Value>,
    wanted: &HashMap<String, Value>,
) -> Option<bool> {
    let inspect = snapshot.inspect.as_ref()?;
    let config = inspect.config.as_ref();
    let value = value_of(wanted, setting);
    let text = value.as_ref().and_then(Value::as_str);
    match setting {
        "docker_image" => Some(config?.image.as_deref()? == text?),
        "port" => {
            let published = published_host_ports(inspect);
            (!published.is_empty()).then_some(published.contains(text?))
        }
        "max_connections" => {
            let running = config?
                .cmd
                .as_ref()?
                .iter()
                .find_map(|argument| argument.strip_prefix("max_connections="))?;
            Some(running == text?)
        }
        crate::env_overrides::ENV_OVERRIDES_PARAMETER => {
            let environment = config?.env.as_ref()?;
            let overrides = |parameters| match value_of(parameters, setting) {
                Some(Value::Object(map)) => map,
                _ => serde_json::Map::new(),
            };
            let (before, after) = (overrides(stored), overrides(wanted));
            let set = after.iter().all(|(name, value)| {
                value
                    .as_str()
                    .is_some_and(|value| environment.contains(&format!("{name}={value}")))
            });
            // A variable taken out is one the container doesn't have, or has
            // from its image.
            let unset = before
                .keys()
                .filter(|name| !after.contains_key(*name))
                .all(|name| {
                    environment
                        .iter()
                        .filter(|entry| entry.split_once('=').is_some_and(|(n, _)| n == name))
                        .all(|entry| snapshot.image_env.contains(entry))
                });
            Some(set && unset)
        }
        _ => None,
    }
}

impl ExternalServiceManager {
    /// The name of the service's container on its worker, when it has one.
    pub(super) async fn worker_container(
        &self,
        client: &RemoteServiceClient,
        service: &external_services::Model,
        service_type: ServiceType,
        parameters: &HashMap<String, Value>,
    ) -> Result<Option<String>, ExternalServiceError> {
        let name = self
            .resolve_remote_container_name(
                client,
                service.id,
                &service.name,
                service_type,
                parameters,
            )
            .await?;
        let found = client.service_status(&name).await?.container_id.is_some();
        Ok(found.then_some(name))
    }

    /// Check an edit of a service on worker `node_id` before anything is
    /// stored. `true` when its container stays as it is, `false` when there
    /// is none, so that storing the edit is followed by creating it.
    ///
    /// Refused with [`ExternalServiceError::WorkerContainerFixed`] when the
    /// container would have to be replaced. That is also so for a value in
    /// `asked` that is stored already while the container has another: the
    /// answer must not say that the container got it. When the node doesn't
    /// answer, an edit that names a container setting fails with the node's
    /// error, and one that doesn't is accepted.
    pub(super) async fn worker_update_keeps_container(
        &self,
        service: &external_services::Model,
        node_id: i32,
        stored: &HashMap<String, Value>,
        wanted: &HashMap<String, Value>,
        asked: &BTreeSet<String>,
    ) -> Result<bool, ExternalServiceError> {
        let service_type = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service.id,
                service_type: service.service_type.clone(),
            }
        })?;
        let mut changed = container_settings_changed(stored, wanted);
        let found = async {
            let client = self.get_remote_client(node_id).await?;
            let name = self
                .worker_container(&client, service, service_type, stored)
                .await?;
            Ok::<_, ExternalServiceError>(name.map(|name| (client, name)))
        }
        .await;
        let (client, container) = match found {
            Ok(Some(found)) => found,
            Ok(None) => return Ok(false),
            Err(error) if changed.is_empty() && asked.is_empty() => {
                warn!(
                    service_id = service.id,
                    node_id,
                    error = %error,
                    "The node did not say whether it has the service's container; the edit needs \
                     no new one, so it is stored and the container left as it is"
                );
                return Ok(true);
            }
            Err(error) => return Err(error),
        };
        if changed.is_empty() && asked.is_empty() {
            return Ok(true);
        }
        match client.service_snapshot(&container).await {
            Ok(snapshot) => {
                let has = |name: &str| container_has(&snapshot, name, stored, wanted);
                let resent = asked
                    .iter()
                    .filter(|name| !changed.contains(name) && has(name) == Some(false))
                    .cloned()
                    .collect::<Vec<_>>();
                changed.retain(|name| has(name) != Some(true));
                changed.extend(resent);
                changed.sort();
            }
            Err(error) if changed.is_empty() => {
                return Err(ExternalServiceError::DockerError {
                    id: service.id,
                    reason: format!(
                        "Nothing was changed: whether the container on node {node_id} has these \
                         settings could not be read: {error}"
                    ),
                })
            }
            Err(error) => warn!(
                service_id = service.id,
                node_id,
                error = %error,
                "Could not compare an edit with the service's container"
            ),
        }
        if changed.is_empty() {
            return Ok(true);
        }
        Err(ExternalServiceError::WorkerContainerFixed {
            service_id: service.id,
            name: service.name.clone(),
            node_id,
            settings: changed.join(", "),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parameters(value: Value) -> HashMap<String, Value> {
        serde_json::from_value(value).expect("parameters")
    }

    fn snapshot() -> ContainerSnapshot {
        serde_json::from_value(json!({
            "found": true,
            "inspect": {
                "Config": {
                    "Image": "postgres:18",
                    "Env": ["PATH=/usr/bin", "LANG=en_US.utf8", "PGTZ=UTC"],
                    "Cmd": ["postgres", "-c", "max_connections=100"],
                },
                "HostConfig": {
                    "PortBindings": {"5432/tcp": [{"HostIp": "10.0.0.2", "HostPort": "5432"}]},
                },
            },
            "image_env": ["PATH=/usr/bin", "LANG=en_US.utf8"],
        }))
        .expect("a snapshot")
    }

    #[test]
    fn only_a_different_value_of_a_container_setting_counts_as_a_change() {
        let stored = parameters(json!({
            "port": "5432", "max_connections": 100, "ssl_mode": "disable",
            "env": {"TZ": "UTC", "PGTZ": "UTC"}, "docker_image": null,
        }));
        let same = parameters(json!({
            "port": 5432, "max_connections": "100", "ssl_mode": "require",
            "env": {"PGTZ": "UTC", "TZ": "UTC"}, "docker_image": "", "buckets": ["a"],
        }));
        assert_eq!(
            container_settings_changed(&stored, &same),
            Vec::<String>::new()
        );
        let other = parameters(json!({
            "port": "5433", "max_connections": 100, "ssl_mode": "disable",
            "docker_image": "postgres:18",
        }));
        assert_eq!(
            container_settings_changed(&stored, &other),
            ["docker_image", "env", "port"]
        );
    }

    #[test]
    fn a_value_the_container_has_is_told_from_another_and_from_an_unknown_one() {
        let stored = parameters(json!({"env": {"TZ": "Europe/Madrid", "LANG": "C"}}));
        let has = |setting: &str, wanted: Value| {
            container_has(&snapshot(), setting, &stored, &parameters(wanted))
        };
        let (yes, no) = (Some(true), Some(false));
        for (setting, wanted, expected) in [
            ("docker_image", json!({"docker_image": "postgres:18"}), yes),
            ("docker_image", json!({"docker_image": "postgres:17"}), no),
            ("docker_image", json!({}), None),
            ("port", json!({"port": "5432"}), yes),
            ("port", json!({"port": "543"}), no),
            ("port", json!({}), None),
            ("max_connections", json!({"max_connections": 100}), yes),
            ("max_connections", json!({"max_connections": 10}), no),
            // The container never got TZ, and has LANG from its image.
            ("env", json!({}), yes),
            ("env", json!({"env": {"PGTZ": "UTC"}}), yes),
            ("env", json!({"env": {"PGTZ": "CET"}}), no),
            ("env", json!({"env": {"TZ": "Europe/Madrid"}}), no),
            // Not something a container shows.
            ("replica_set", json!({"replica_set": "rs0"}), None),
        ] {
            assert_eq!(
                has(setting, wanted.clone()),
                expected,
                "{setting}: {wanted}"
            );
        }
        // PGTZ was set by an override: taking it out needs a new container.
        assert_eq!(
            container_has(
                &snapshot(),
                "env",
                &parameters(json!({"env": {"PGTZ": "UTC"}})),
                &HashMap::new()
            ),
            no
        );
        assert_eq!(
            container_has(
                &ContainerSnapshot::default(),
                "port",
                &stored,
                &parameters(json!({"port": "5432"}))
            ),
            None
        );
    }

    #[test]
    fn a_port_docker_assigned_is_read_while_it_runs_and_unknown_when_stopped() {
        let container = |running: Value| -> ContainerInspectResponse {
            serde_json::from_value(json!({
                "NetworkSettings": {"Ports": running},
                "HostConfig": {"PortBindings": {"5432/tcp": [{"HostIp": "", "HostPort": "0"}]}},
            }))
            .expect("a container")
        };
        let running = container(json!({"5432/tcp": [{"HostIp": "10.0.0.2", "HostPort": "49153"}]}));
        assert_eq!(published_host_ports(&running), BTreeSet::from(["49153"]));
        let stopped = container(json!({}));
        assert_eq!(published_host_ports(&stopped), BTreeSet::new());
    }

    #[test]
    fn what_a_request_names_counts_as_asked_for_unless_it_is_only_stored() {
        let asked = |request: Value, environment| {
            container_settings_asked_for(&parameters(request), environment)
                .into_iter()
                .collect::<Vec<_>>()
        };
        assert!(asked(json!({"ssl_mode": "require", "buckets": []}), false).is_empty());
        assert_eq!(
            asked(json!({"port": "1", "ssl_mode": "x"}), true),
            ["env", "port"]
        );
    }

    #[test]
    fn the_refusal_is_a_409_that_names_settings_and_says_nothing_changed() {
        let refusal = ExternalServiceError::WorkerContainerFixed {
            service_id: 7,
            name: "orders".to_string(),
            node_id: 3,
            settings: "env, port".to_string(),
        };
        let problem =
            crate::handlers::handlers::external_service_problem(&refusal, "generic".to_string());
        assert_eq!(problem.status_code, axum::http::StatusCode::CONFLICT);
        let body = format!("{:?}", problem.body);
        for text in [
            "env, port",
            "worker node 3",
            "Nothing was changed",
            "WORKER_CONTAINER_FIXED",
        ] {
            assert!(body.contains(text), "{text}: {body}");
        }
    }
}
