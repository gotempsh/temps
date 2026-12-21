// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether a service's container runs what is stored for it.
//!
//! An update that was saved but not applied (an environment override or a
//! host port the recreate could not apply, or an apply that left nothing
//! running) keeps the edit stored, by contract: the console treats it as
//! saved, and the next start applies it. Sending the same edit again then
//! equals the stored configuration, and an update that compared only with
//! the stored configuration answered 200 without applying anything (#2555
//! review). The update reads the container instead: a request that changes
//! nothing stored still applies when the container does not run it.

use crate::externalsvc::ServiceType;
use crate::services::*;
use std::collections::HashMap;
use temps_entities::external_services;
use tracing::info;

impl ExternalServiceManager {
    /// Whether an update that changes nothing stored still has to apply
    /// `parameters`: its container does not run them ([`Self::unapplied_drift`]).
    /// Refused, like the edit it carries, when recreating the container
    /// would not keep its data.
    pub(super) async fn stored_configuration_unapplied(
        &self,
        service: &external_services::Model,
        parameters: &HashMap<String, serde_json::Value>,
    ) -> Result<bool, ExternalServiceError> {
        let Some(reason) = self.unapplied_drift(service, parameters).await? else {
            return Ok(false);
        };
        info!(
            service_id = service.id,
            reason = %reason,
            "Applying the stored configuration of service {} again: its container does not run it",
            service.id
        );
        // Applying it again recreates the container, as the edit it carries
        // would have: refused the same way, before anything is saved, when
        // the data would not come along.
        self.ensure_recreate_keeps_data(service, parameters, "applying its stored configuration")
            .await?;
        Ok(true)
    }

    /// Why the container of `service` does not run its stored `parameters`
    /// (environment overrides and published host ports), or `None` when it
    /// does, when it does not exist (the next start creates it from them),
    /// or when it is not this server's to read: a worker's service, a
    /// cluster member or an imported container. An inspection that failed
    /// proves nothing, so it is drift: the update then goes on and its own
    /// checks decide.
    pub(super) async fn unapplied_drift(
        &self,
        service: &external_services::Model,
        parameters: &HashMap<String, serde_json::Value>,
    ) -> Result<Option<String>, ExternalServiceError> {
        let imported = parameters
            .get("container_name")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|name| !name.trim().is_empty());
        if service.node_id.is_some() || service.topology != "standalone" || imported {
            return Ok(None);
        }
        let Ok(service_type) = ServiceType::from_str(&service.service_type) else {
            return Ok(None);
        };
        let Ok(docker) = self.require_docker() else {
            return Ok(None);
        };
        let metadata =
            self.service_metadata(service.id, &service.name, service_type, parameters)?;
        let container = metadata.container_name();
        let info = match docker
            .inspect_container(
                &container,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
        {
            Ok(info) => info,
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => return Ok(None),
            Err(error) => {
                return Ok(Some(format!(
                    "its container '{container}' could not be inspected to confirm it runs \
                     the stored configuration ({error})"
                )))
            }
        };

        let mut reasons = Vec::new();
        let stored = serde_json::Value::Object(
            parameters
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        );
        let config = info.config.as_ref();
        if let Some(reason) = crate::env_overrides::drift_reason(
            &config.and_then(|c| c.env.clone()).unwrap_or_default(),
            config.and_then(|c| c.labels.as_ref()),
            &crate::env_overrides::from_parameters(&stored),
        ) {
            reasons.push(reason);
        }
        let ports: Vec<(String, String)> = metadata
            .credentialed_ports()
            .into_iter()
            .filter_map(|(container_port, parameter)| {
                let host_port = match parameters.get(parameter)? {
                    serde_json::Value::String(port) => port.trim().to_string(),
                    serde_json::Value::Number(port) => port.to_string(),
                    _ => return None,
                };
                let container_port = if container_port.contains('/') {
                    container_port
                } else {
                    format!("{container_port}/tcp")
                };
                Some((container_port, host_port))
            })
            .collect();
        let desired: Vec<(&str, &str)> = ports
            .iter()
            .map(|(container_port, host_port)| (container_port.as_str(), host_port.as_str()))
            .collect();
        if let Some(reason) =
            crate::externalsvc::port_util::host_port_drift(info.host_config.as_ref(), &desired)
        {
            reasons.push(reason);
        }
        Ok((!reasons.is_empty()).then(|| reasons.join("; ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_support::encrypted_service_model;
    use std::sync::Arc;

    fn container(env: &[&str], host_port: &str) -> serde_json::Value {
        serde_json::json!({
            "Id": "running-container",
            "Config": { "Env": env, "Labels": {} },
            "HostConfig": { "PortBindings": {
                "5432/tcp": [{ "HostIp": "127.0.0.1", "HostPort": host_port }]
            } },
            "State": { "Running": true },
        })
    }

    fn named(name: &str) -> external_services::Model {
        let mut service = encrypted_service_model(7, serde_json::json!({}));
        service.name = name.to_string();
        service
    }

    fn parameters(value: serde_json::Value) -> HashMap<String, serde_json::Value> {
        serde_json::from_value(value).expect("parameters")
    }

    /// Review of #2555: a retry of an edit that was saved but not applied
    /// equals what is stored, and was answered 200 without applying it. What
    /// the container runs is compared with what is stored: only a container
    /// running it, or none at all, is nothing to apply.
    #[tokio::test]
    async fn a_container_that_does_not_run_the_stored_configuration_is_drift() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        for (name, status, body) in [
            ("inplace", 200, container(&["FOO=bar"], "5432")),
            ("moved", 200, container(&["FOO=bar"], "5432")),
            ("envless", 200, container(&[], "5432")),
            (
                "broken",
                500,
                serde_json::json!({ "message": "daemon is busy" }),
            ),
        ] {
            fake.respond(
                temps_docker_capture::Method::GET,
                &format!("/containers/postgres-{name}/json"),
                status,
                body,
            );
        }
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let manager = ExternalServiceManager::new(
            db.clone(),
            Arc::new(temps_core::EncryptionService::new_from_password("x")),
            Arc::new(fake.docker()),
            Arc::new(temps_dns::DnsRegistry::new(db)),
        );
        let stored =
            |port: &str| parameters(serde_json::json!({ "port": port, "env": { "FOO": "bar" } }));

        assert_eq!(
            manager
                .unapplied_drift(&named("inplace"), &stored("5432"))
                .await
                .expect("read"),
            None,
            "a container running the stored configuration has nothing to apply"
        );
        let moved = manager
            .unapplied_drift(&named("moved"), &stored("5599"))
            .await
            .expect("read")
            .expect("a container on another host port is drift");
        assert!(moved.contains("5599") && moved.contains("5432"), "{moved}");
        let envless = manager
            .unapplied_drift(&named("envless"), &stored("5432"))
            .await
            .expect("read")
            .expect("a container without a stored override is drift");
        assert!(envless.contains("FOO"), "{envless}");
        assert!(!envless.contains("bar"), "values may be secrets: {envless}");
        assert_eq!(
            manager
                .unapplied_drift(&named("gone"), &stored("5599"))
                .await
                .expect("read"),
            None,
            "no container: the next start creates it from what is stored"
        );
        let broken = manager
            .unapplied_drift(&named("broken"), &stored("5432"))
            .await
            .expect("read")
            .expect("an inspection that failed proves nothing, so it is drift");
        assert!(broken.contains("could not be inspected"), "{broken}");

        // Not this server's container to read: nothing is inspected.
        let inspected = fake.calls().len();
        let mut worker = named("moved");
        worker.node_id = Some(3);
        let mut cluster = named("moved");
        cluster.topology = "cluster".to_string();
        let mut imported = stored("5599");
        imported.insert(
            "container_name".to_string(),
            serde_json::json!("operator-db"),
        );
        for (service, parameters) in [
            (worker, stored("5599")),
            (cluster, stored("5599")),
            (named("moved"), imported),
        ] {
            assert_eq!(
                manager
                    .unapplied_drift(&service, &parameters)
                    .await
                    .expect("read"),
                None
            );
        }
        assert_eq!(fake.calls().len(), inspected, "{:?}", fake.calls());
    }
}
