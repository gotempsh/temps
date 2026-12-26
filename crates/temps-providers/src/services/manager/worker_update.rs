// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What an edit of a service on a worker node may change.
//!
//! Temps does not replace a worker's container, so a setting the container is
//! created with cannot change there. Such an edit is refused before anything
//! is stored or stopped; the others are stored and leave the container alone.

use std::collections::{BTreeSet, HashMap};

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

/// Whether the container already runs with the wanted value of `setting`, so
/// storing it corrects the record and needs no new container. An edit used to
/// be stored even though the container never got it. `false` when it can't be
/// told from the container.
fn container_already_has(
    snapshot: &ContainerSnapshot,
    setting: &str,
    stored: &HashMap<String, Value>,
    wanted: &HashMap<String, Value>,
) -> bool {
    let Some(inspect) = &snapshot.inspect else {
        return false;
    };
    let config = inspect.config.as_ref();
    let value = value_of(wanted, setting);
    let text = value.as_ref().and_then(Value::as_str);
    match setting {
        "docker_image" => text.is_some() && config.and_then(|c| c.image.as_deref()) == text,
        "port" => {
            text.is_some()
                && inspect
                    .host_config
                    .as_ref()
                    .and_then(|host| host.port_bindings.as_ref())
                    .is_some_and(|ports| {
                        ports
                            .values()
                            .flatten()
                            .flatten()
                            .any(|binding| binding.host_port.as_deref() == text)
                    })
        }
        "max_connections" => text.is_some_and(|number| {
            let flag = format!("max_connections={number}");
            config
                .and_then(|c| c.cmd.as_ref())
                .is_some_and(|command| command.contains(&flag))
        }),
        crate::env_overrides::ENV_OVERRIDES_PARAMETER => {
            let Some(environment) = config.and_then(|c| c.env.as_ref()) else {
                return false;
            };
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
            set && unset
        }
        _ => false,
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
    /// container would have to be replaced. When the node doesn't answer, an
    /// edit that needs a container fails with the node's error, and one that
    /// doesn't is accepted.
    pub(super) async fn worker_update_keeps_container(
        &self,
        service: &external_services::Model,
        node_id: i32,
        stored: &HashMap<String, Value>,
        wanted: &HashMap<String, Value>,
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
            Err(error) if changed.is_empty() => {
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
        if changed.is_empty() {
            return Ok(true);
        }
        match client.service_snapshot(&container).await {
            Ok(snapshot) => {
                changed.retain(|name| !container_already_has(&snapshot, name, stored, wanted))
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
    fn a_value_the_container_already_has_is_told_from_one_it_does_not_have() {
        let stored = parameters(json!({"env": {"TZ": "Europe/Madrid", "LANG": "C"}}));
        let has = |setting: &str, wanted: Value| {
            container_already_has(&snapshot(), setting, &stored, &parameters(wanted))
        };
        assert!(has("docker_image", json!({"docker_image": "postgres:18"})));
        assert!(!has("docker_image", json!({"docker_image": "postgres:17"})));
        assert!(!has("docker_image", json!({})));
        assert!(has("port", json!({"port": "5432"})));
        assert!(!has("port", json!({"port": "543"})));
        assert!(has("max_connections", json!({"max_connections": 100})));
        assert!(!has("max_connections", json!({"max_connections": 10})));
        // The container never got TZ, and has LANG from its image.
        assert!(has("env", json!({})));
        assert!(has("env", json!({"env": {"PGTZ": "UTC"}})));
        assert!(!has("env", json!({"env": {"PGTZ": "CET"}})));
        assert!(!has("env", json!({"env": {"TZ": "Europe/Madrid"}})));
        // PGTZ was set by an override: taking it out needs a new container.
        assert!(!container_already_has(
            &snapshot(),
            "env",
            &parameters(json!({"env": {"PGTZ": "UTC"}})),
            &HashMap::new()
        ));
        // Not something a container shows.
        assert!(!has("replica_set", json!({"replica_set": "rs0"})));
        assert!(!container_already_has(
            &ContainerSnapshot::default(),
            "port",
            &stored,
            &parameters(json!({"port": "5432"}))
        ));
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
