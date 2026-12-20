// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The check the control plane makes before it connects to a standalone
//! service on this host with the service's credentials: a health probe, a
//! deployment's or sandbox's database, user or bucket, a project login, the
//! data browser (#2555 review).
//!
//! A service is stored with the host port it should be published on. When an
//! edit of that port was not applied, or the container is stopped, something
//! else may listen there, and connecting would hand it the credentials. So
//! the service's own container must be running and publish that port now
//! ([`crate::externalsvc::verified_service_endpoint`], the check a worker
//! makes for the services it runs).

use crate::externalsvc::{ServiceConfig, ServiceType};
use crate::services::cluster_topology::{service_execution_route, ServiceExecutionRoute};
use crate::services::*;
use std::net::IpAddr;
use temps_entities::external_services;

/// Whether `parameters` point a connection at this host (its loopback
/// address), where the service's container publishes its port. A service
/// stored with another host is not a container here; nothing here can
/// confirm it, and the connection is not to a port on this host.
pub(crate) fn dials_this_host(parameters: &serde_json::Value) -> bool {
    let Some(host) = parameters.get("host").and_then(serde_json::Value::as_str) else {
        return true;
    };
    let host = host.trim();
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    bare.is_empty()
        || bare.eq_ignore_ascii_case("localhost")
        || bare
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified())
}

impl ExternalServiceManager {
    /// Confirm that `service`, stored with `parameters`, is its own running
    /// container publishing the stored host port, before connecting to it
    /// with its credentials. Fails with
    /// [`crate::externalsvc::EngineError::EndpointNotVerified`] otherwise,
    /// and the caller connects to nothing.
    ///
    /// A service on a worker is checked by that worker's agent (the probe and
    /// provisioning run there); a cluster's members are reached through its
    /// own topology; a service stored with a host other than this one is not
    /// a container here. None of those is checked here.
    pub(crate) async fn verify_local_endpoint(
        &self,
        service: &external_services::Model,
        service_type: ServiceType,
        parameters: &serde_json::Value,
    ) -> Result<(), ExternalServiceError> {
        if service.topology == "cluster"
            || matches!(
                service_execution_route(service.node_id),
                ServiceExecutionRoute::Remote(_)
            )
            || !dials_this_host(parameters)
        {
            return Ok(());
        }
        let docker = self.require_docker()?;
        let instance = self.create_service_instance_for_parameter_value(
            service.name.clone(),
            service_type,
            parameters,
        )?;
        let config = ServiceConfig {
            name: service.name.clone(),
            service_type,
            version: service.version.clone(),
            parameters: parameters.clone(),
        };
        crate::externalsvc::verified_service_endpoint(&config, instance.as_ref(), &docker)
            .await
            .map_err(|error| ExternalServiceError::Engine {
                service_id: Some(service.id),
                source: Box::new(error.into_engine_error(&service.name)),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_support::encrypted_service_model;
    use std::sync::Arc;

    async fn stranger() -> (tokio::net::TcpListener, u16) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind a loopback port");
        let port = listener.local_addr().expect("local address").port();
        (listener, port)
    }

    async fn assert_never_contacted(listener: &tokio::net::TcpListener) {
        let contacted =
            tokio::time::timeout(std::time::Duration::from_millis(300), listener.accept()).await;
        assert!(contacted.is_err(), "the port was connected to");
    }

    fn manager_over(
        fake: &temps_docker_capture::FakeDocker,
        db: sea_orm::MockDatabase,
    ) -> ExternalServiceManager {
        let db = Arc::new(db.into_connection());
        ExternalServiceManager::new(
            db.clone(),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "service-parameter-reveal-test",
            )),
            Arc::new(fake.docker()),
            Arc::new(temps_dns::DnsRegistry::new(db)),
        )
    }

    fn postgres_on(port: u16) -> external_services::Model {
        encrypted_service_model(
            7,
            serde_json::json!({
                "host": "localhost",
                "port": port.to_string(),
                "database": "postgres",
                "username": "postgres",
                "password": "service-admin-password",
            }),
        )
    }

    /// Review of #2555: the health monitor authenticated at the stored port
    /// of a service whose edited port was not applied, handing its
    /// credentials to whatever listened there. It probes only the service's
    /// own running container, at the port it publishes.
    #[tokio::test]
    async fn the_health_monitor_never_probes_a_port_the_container_does_not_publish() {
        let (listener, port) = stranger().await;
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/postgres-postgres-test/json",
            200,
            serde_json::json!({
                "Id": "orders",
                "Name": "/postgres-postgres-test",
                "State": { "Running": true, "Status": "running" },
                "NetworkSettings": { "Ports": { "5432/tcp": [
                    { "HostIp": "127.0.0.1", "HostPort": "5433" }
                ] } },
            }),
        );
        let service = postgres_on(port);
        let manager = manager_over(
            &fake,
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).append_query_results([
                vec![service.clone()],
                vec![service.clone()],
                vec![service.clone()],
            ]),
        );

        let error = manager
            .probe_service_health(&service)
            .await
            .expect_err("not its own container's port");
        let ExternalServiceError::Engine { service_id, source } = &error else {
            panic!("expected an engine error, got {error:?}");
        };
        assert_eq!(*service_id, Some(7));
        assert!(
            matches!(source.as_ref(), crate::externalsvc::EngineError::EndpointNotVerified { reason, .. }
                if reason.contains("publishes it on host port 5433")),
            "{source}"
        );
        assert_never_contacted(&listener).await;
    }

    /// What this host cannot check is left to whoever can: a worker's
    /// agent, a cluster's topology, a host that is not this one.
    #[tokio::test]
    async fn only_a_standalone_service_on_this_host_is_checked_here() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let manager = manager_over(
            &fake,
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres),
        );
        let local = serde_json::json!({ "host": "localhost", "port": "5432" });
        let mut on_worker = postgres_on(5432);
        on_worker.node_id = Some(3);
        let mut cluster = postgres_on(5432);
        cluster.topology = "cluster".to_string();
        for (service, parameters) in [
            (&on_worker, &local),
            (&cluster, &local),
            (
                &postgres_on(5432),
                &serde_json::json!({ "host": "db.example.com", "port": "5432" }),
            ),
        ] {
            manager
                .verify_local_endpoint(service, ServiceType::Postgres, parameters)
                .await
                .expect("not checked on this host");
        }
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());

        // A standalone service here with no container is refused.
        let error = manager
            .verify_local_endpoint(&postgres_on(5432), ServiceType::Postgres, &local)
            .await
            .expect_err("no container to connect to");
        assert!(error.to_string().contains("no container"), "{error}");
    }

    #[test]
    fn only_a_loopback_host_is_this_host() {
        for host in [
            serde_json::json!({}),
            serde_json::json!({ "host": "localhost" }),
            serde_json::json!({ "host": "127.0.0.1" }),
            serde_json::json!({ "host": "[::1]" }),
            serde_json::json!({ "host": "0.0.0.0" }),
        ] {
            assert!(dials_this_host(&host), "{host}");
        }
        for host in ["db.example.com", "10.0.0.5", "203.0.113.7"] {
            assert!(
                !dials_this_host(&serde_json::json!({ "host": host })),
                "{host}"
            );
        }
    }
}
