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

/// Why a service's container does not run its stored configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UnappliedDrift {
    /// Every difference found, joined for the log and the error.
    pub(super) reason: String,
    /// The container was created from another image than the stored one.
    /// Applying the stored configuration again is then an image change, and
    /// goes where one goes (the engine's upgrade, with its check that the
    /// container runs the image afterwards), never through a start that
    /// reuses the container on its old image (#2555 review).
    pub(super) image: bool,
    /// The image the container runs, when it is not the stored one: what an
    /// upgrade applying the stored image goes from. Upgrading from the
    /// stored image to itself was refused as already selected (#2555
    /// review).
    pub(super) running_image: Option<String>,
}

/// Begins the message of a service that was stopped and is recorded
/// `stopped` again after an update replaced its container and failed before
/// the replacement finished initializing (a Garage configuration upload that
/// failed). The operator's stop is kept, and the update is marked unfinished
/// ([`unfinished_replacement`]), so the same update applies it again and
/// leaves the service stopped (#2555 review).
pub(super) const UNFINISHED_REPLACEMENT: &str =
    "an update did not finish replacing its container: ";

/// The message of `service` when it is recorded `stopped` with an unfinished
/// update ([`UNFINISHED_REPLACEMENT`]).
pub(super) fn unfinished_replacement(service: &external_services::Model) -> Option<&str> {
    service.error_message.as_deref().filter(|message| {
        service.status == "stopped" && message.starts_with(UNFINISHED_REPLACEMENT)
    })
}

impl UnappliedDrift {
    fn new(reason: String) -> Self {
        Self {
            reason,
            image: false,
            running_image: None,
        }
    }
}

impl ExternalServiceManager {
    /// Whether an update that changes nothing stored still has to apply
    /// `parameters`: its container does not run them ([`Self::unapplied_drift`]).
    /// Refused, like the edit it carries, when recreating the container
    /// would not keep its data.
    pub(super) async fn stored_configuration_unapplied(
        &self,
        service: &external_services::Model,
        parameters: &HashMap<String, serde_json::Value>,
    ) -> Result<Option<UnappliedDrift>, ExternalServiceError> {
        let Some(drift) = self.unapplied_drift(service, parameters).await? else {
            return Ok(None);
        };
        info!(
            service_id = service.id,
            reason = %drift.reason,
            "Applying the stored configuration of service {} again: its container does not run it",
            service.id
        );
        // Applying it again recreates the container, as the edit it carries
        // would have: refused the same way, before anything is saved, when
        // the data would not come along.
        self.ensure_recreate_keeps_data(service, parameters, "applying its stored configuration")
            .await?;
        Ok(Some(drift))
    }

    /// Why the container of `service` does not run its stored `parameters`
    /// (environment overrides, every published host port and its image, or
    /// a `failed` or unfinished state an earlier apply left), or `None` when
    /// it does, when it does not exist (the next start creates it from
    /// them), or when it is not this server's to read: a cluster member or
    /// an imported container, and a worker's container, whose recorded state
    /// alone is read. An inspection that failed
    /// proves nothing, so it is drift: the update then goes on and its own
    /// checks decide.
    pub(super) async fn unapplied_drift(
        &self,
        service: &external_services::Model,
        parameters: &HashMap<String, serde_json::Value>,
    ) -> Result<Option<UnappliedDrift>, ExternalServiceError> {
        let imported = parameters
            .get("container_name")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|name| !name.trim().is_empty());
        if service.topology != "standalone" || imported {
            return Ok(None);
        }
        // An apply that failed after its replacement started (Garage
        // without a quorum) records the service `failed` with the edit
        // stored: whatever its container publishes, nothing confirmed it
        // serves the stored configuration, so the same edit applies again
        // (#2555 review).
        if service.status == "failed" {
            return Ok(Some(UnappliedDrift::new(format!(
                "it is recorded failed ({})",
                service
                    .error_message
                    .as_deref()
                    .unwrap_or("no reason was recorded")
            ))));
        }
        // The same, for a service the operator had stopped: it stays
        // `stopped`, and its message says the update did not finish.
        if let Some(message) = unfinished_replacement(service) {
            return Ok(Some(UnappliedDrift::new(format!(
                "it is recorded stopped ({message})"
            ))));
        }
        // Both are this server's records, read for a worker's service too.
        // Its container is not: what it runs is out of reach here.
        if service.node_id.is_some() {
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
                return Ok(Some(UnappliedDrift::new(format!(
                    "its container '{container}' could not be inspected to confirm it runs \
                     the stored configuration ({error})"
                ))))
            }
        };

        let mut reasons = Vec::new();
        let mut running_image = None;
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
            .published_ports()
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
        // The image it was created from, as the engine spells the stored
        // one: a new image saved and never applied (its pull failed, say)
        // is drift too (#2555 review).
        if let Some(stored_image) = parameters
            .get("docker_image")
            .and_then(serde_json::Value::as_str)
            .filter(|image| !image.trim().is_empty())
        {
            let expected = metadata.effective_image(stored_image);
            let actual = config.and_then(|c| c.image.as_deref()).unwrap_or_default();
            if actual != expected {
                reasons.push(format!(
                    "its container runs image '{actual}', not the stored '{expected}'"
                ));
                running_image = Some(actual.to_string());
            }
        }
        Ok((!reasons.is_empty()).then(|| UnappliedDrift {
            reason: reasons.join("; "),
            image: running_image.is_some(),
            running_image,
        }))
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
                .expect("read")
                .map(|drift| drift.reason),
            None,
            "a container running the stored configuration has nothing to apply"
        );
        let moved = manager
            .unapplied_drift(&named("moved"), &stored("5599"))
            .await
            .expect("read")
            .map(|drift| drift.reason)
            .expect("a container on another host port is drift");
        assert!(moved.contains("5599") && moved.contains("5432"), "{moved}");
        let envless = manager
            .unapplied_drift(&named("envless"), &stored("5432"))
            .await
            .expect("read")
            .map(|drift| drift.reason)
            .expect("a container without a stored override is drift");
        assert!(envless.contains("FOO"), "{envless}");
        assert!(!envless.contains("bar"), "values may be secrets: {envless}");
        assert_eq!(
            manager
                .unapplied_drift(&named("gone"), &stored("5599"))
                .await
                .expect("read")
                .map(|drift| drift.reason),
            None,
            "no container: the next start creates it from what is stored"
        );
        let broken = manager
            .unapplied_drift(&named("broken"), &stored("5432"))
            .await
            .expect("read")
            .map(|drift| drift.reason)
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
                    .expect("read")
                    .map(|drift| drift.reason),
                None
            );
        }
        assert_eq!(fake.calls().len(), inspected, "{:?}", fake.calls());
    }

    fn drift_manager(fake: &temps_docker_capture::FakeDocker) -> ExternalServiceManager {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        ExternalServiceManager::new(
            db.clone(),
            Arc::new(temps_core::EncryptionService::new_from_password("x")),
            Arc::new(fake.docker()),
            Arc::new(temps_dns::DnsRegistry::new(db)),
        )
    }

    /// Review of #2555: the drift check compared only RustFS's API port, so
    /// a stored console port the container never bound (a fallback was
    /// used) was answered 200 on an identical retry. Every editable host
    /// binding is compared.
    #[tokio::test]
    async fn a_console_port_the_container_does_not_publish_is_drift() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let manager = drift_manager(&fake);
        let mut service = named("objects");
        service.service_type = "s3".to_string();
        let stored = parameters(serde_json::json!({ "port": "9100", "console_port": "9101" }));
        let container = manager
            .service_metadata(service.id, &service.name, ServiceType::S3, &stored)
            .expect("metadata")
            .container_name();
        let rustfs = |console: &str| {
            serde_json::json!({
                "Id": "rustfs-container",
                "Config": { "Env": [], "Labels": {} },
                "HostConfig": { "PortBindings": {
                    "9000/tcp": [{ "HostIp": "127.0.0.1", "HostPort": "9100" }],
                    "9001/tcp": [{ "HostIp": "127.0.0.1", "HostPort": console }],
                } },
                "State": { "Running": true },
            })
        };
        fake.respond(
            temps_docker_capture::Method::GET,
            &format!("/containers/{container}/json"),
            200,
            rustfs("9200"),
        );
        let drift = manager
            .unapplied_drift(&service, &stored)
            .await
            .expect("read")
            .map(|drift| drift.reason)
            .expect("a console bound to another host port is drift");
        assert!(drift.contains("9101"), "{drift}");

        fake.respond(
            temps_docker_capture::Method::GET,
            &format!("/containers/{container}/json"),
            200,
            rustfs("9101"),
        );
        assert_eq!(
            manager
                .unapplied_drift(&service, &stored)
                .await
                .expect("read")
                .map(|drift| drift.reason),
            None,
            "both bindings as stored: nothing to apply"
        );
    }

    /// Review of #2555: a new image saved whose replacement failed (a tag
    /// that does not exist) was answered 200 on an identical retry: the
    /// check never compared the image. A container created from another
    /// image is drift.
    #[tokio::test]
    async fn a_container_from_another_image_is_drift() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let manager = drift_manager(&fake);
        let mut body = container(&[], "5432");
        body["Config"]["Image"] = serde_json::json!("postgres:17-alpine");
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/postgres-imaged/json",
            200,
            body,
        );
        let stored =
            |image: &str| parameters(serde_json::json!({ "port": "5432", "docker_image": image }));
        let drift = manager
            .unapplied_drift(&named("imaged"), &stored("postgres:18-alpine"))
            .await
            .expect("read")
            .map(|drift| drift.reason)
            .expect("another image is drift");
        assert!(
            drift.contains("postgres:17-alpine") && drift.contains("postgres:18-alpine"),
            "{drift}"
        );
        let flagged = manager
            .unapplied_drift(&named("imaged"), &stored("postgres:18-alpine"))
            .await
            .expect("read")
            .expect("another image is drift");
        assert!(
            flagged.image,
            "an image mismatch is told apart: {flagged:?}"
        );
        // What an upgrade applying the stored image goes from (#2555 review).
        assert_eq!(flagged.running_image.as_deref(), Some("postgres:17-alpine"));
        let failed = {
            let mut service = named("imaged");
            service.status = "failed".to_string();
            service
        };
        let not_image = manager
            .unapplied_drift(&failed, &stored("postgres:17-alpine"))
            .await
            .expect("read")
            .expect("a failed service is drift");
        assert!(!not_image.image, "{not_image:?}");
        assert_eq!(
            manager
                .unapplied_drift(&named("imaged"), &stored("postgres:17-alpine"))
                .await
                .expect("read")
                .map(|drift| drift.reason),
            None
        );
    }

    /// Review of #2555: an apply whose replacement runs but never
    /// initialized (Garage without a quorum) is recorded `failed` with the
    /// edit stored. The same edit sent again applies it, whatever the
    /// container publishes.
    #[tokio::test]
    async fn a_service_an_apply_left_failed_is_drift() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let manager = drift_manager(&fake);
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/postgres-inplace/json",
            200,
            container(&[], "5432"),
        );
        let stored = parameters(serde_json::json!({ "port": "5432" }));
        assert_eq!(
            manager
                .unapplied_drift(&named("inplace"), &stored)
                .await
                .expect("read")
                .map(|drift| drift.reason),
            None
        );
        let mut failed = named("inplace");
        failed.status = "failed".to_string();
        failed.error_message = Some("its replacement container runs".to_string());
        let drift = manager
            .unapplied_drift(&failed, &stored)
            .await
            .expect("read")
            .map(|drift| drift.reason)
            .expect("a failed service is drift");
        assert!(drift.contains("recorded failed"), "{drift}");
        assert!(drift.contains("replacement container runs"), "{drift}");
    }

    /// Review of #2555: a worker's service was never drift, even recorded
    /// `failed` or with an unfinished update, so the same edit sent again
    /// was answered 200 without applying it. Its records are this server's
    /// to read; only its container is not, and is never inspected.
    #[tokio::test]
    async fn a_worker_service_left_failed_or_unfinished_is_drift() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let manager = drift_manager(&fake);
        let stored = parameters(serde_json::json!({ "port": "5432" }));
        let mut worker = named("inplace");
        worker.node_id = Some(3);
        let mut failed = worker.clone();
        failed.status = "failed".to_string();
        let mut unfinished = worker.clone();
        unfinished.status = "stopped".to_string();
        unfinished.error_message = Some(format!(
            "{UNFINISHED_REPLACEMENT}its replacement container is not running"
        ));
        for service in [&failed, &unfinished] {
            assert!(
                manager
                    .unapplied_drift(service, &stored)
                    .await
                    .expect("read")
                    .is_some(),
                "{}",
                service.status
            );
        }
        assert_eq!(
            manager
                .unapplied_drift(&worker, &stored)
                .await
                .expect("read")
                .map(|drift| drift.reason),
            None
        );
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    }
}
