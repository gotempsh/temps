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

/// What [`ExternalServiceManager::verify_endpoint`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EndpointCheck {
    /// The service's own container (on this host, or on `node_id`'s worker
    /// as its agent confirmed) is running and publishes these ports. Two
    /// checks that return the same value saw the same container bound the
    /// same way.
    Verified {
        node_id: Option<i32>,
        container_id: String,
        ports: Vec<(String, u16)>,
    },
    /// Not a container Temps runs: a cluster (reached through its own
    /// topology) or a service stored with a host other than the node's
    /// loopback.
    NotAContainer,
}

impl ExternalServiceManager {
    /// Confirm that `service`, stored with `parameters`, is its own running
    /// container publishing every port its credentials are sent to on the
    /// host port stored for it, before connecting to it with those
    /// credentials. Fails with
    /// [`crate::externalsvc::EngineError::EndpointNotVerified`] otherwise,
    /// and the caller connects to nothing.
    ///
    /// A service on this host is inspected here. A service on a worker is
    /// confirmed by that worker's agent (`/agent/services/verify-endpoint`),
    /// which runs the same check against its own Docker; an agent that
    /// cannot be reached, refuses, or predates the check is a refusal, never
    /// a pass. A cluster's members are reached through its own topology, and
    /// a service stored with a host other than the node's loopback is not a
    /// container Temps runs; neither is checked.
    ///
    /// A service verified on this host has `parameters`' host pinned to the
    /// address its binding was checked against (`localhost` becomes
    /// `127.0.0.1`): the caller connects with them, so it dials exactly the
    /// address that was confirmed, never whatever `localhost` resolves to.
    pub(crate) async fn verify_endpoint(
        &self,
        service: &external_services::Model,
        service_type: ServiceType,
        parameters: &mut serde_json::Value,
    ) -> Result<EndpointCheck, ExternalServiceError> {
        if service.topology == "cluster" || !dials_this_host(parameters) {
            return Ok(EndpointCheck::NotAContainer);
        }
        let mut config = ServiceConfig {
            name: service.name.clone(),
            service_type,
            version: service.version.clone(),
            parameters: parameters.clone(),
        };
        let refused = |container: String, reason: String| ExternalServiceError::Engine {
            service_id: Some(service.id),
            source: Box::new(crate::externalsvc::EngineError::EndpointNotVerified {
                service: service.name.clone(),
                container,
                reason,
            }),
        };
        if let ServiceExecutionRoute::Remote(node_id) = service_execution_route(service.node_id) {
            // A worker runs only services Temps created there, and its agent
            // holds every one of them to its ownership labels. A record that
            // says it was imported is not one a worker can vouch for.
            if let Some(imported) = service.container_name.as_deref() {
                return Err(refused(
                    imported.to_string(),
                    format!(
                        "it is recorded as imported from container '{imported}', and a worker \
                         runs only services Temps created there"
                    ),
                ));
            }
            let client = self.get_remote_client(node_id).await.map_err(|error| {
                refused(
                    service.name.clone(),
                    format!("the agent of node {node_id} that runs it cannot be reached: {error}"),
                )
            })?;
            return self
                .verify_on_worker(&client, node_id, service, config)
                .await;
        }
        let docker = self.require_docker()?;
        let instance = self.create_service_instance_for_parameter_value(
            service.name.clone(),
            service_type,
            parameters,
        )?;
        // Imported or managed is the record's word, never the
        // configuration's (#2555 review).
        let origin = crate::externalsvc::ServiceOrigin::of_local_service(
            service.container_name.as_deref(),
            parameters,
        );
        let verified = crate::externalsvc::verified_service_endpoint(
            &mut config,
            instance.as_ref(),
            &docker,
            &origin,
        )
        .await
        .map_err(|error| ExternalServiceError::Engine {
            service_id: Some(service.id),
            source: Box::new(error.into_engine_error(&service.name)),
        })?;
        *parameters = config.parameters;
        Ok(EndpointCheck::Verified {
            node_id: None,
            container_id: verified.container_id,
            ports: verified.ports,
        })
    }

    /// [`Self::verify_endpoint`] for `service` on worker `node_id`, asked
    /// through `client`, its agent: the agent runs the same check against
    /// its own Docker, for a connection made to the node's data address.
    pub(super) async fn verify_on_worker(
        &self,
        client: &crate::remote_service_client::RemoteServiceClient,
        node_id: i32,
        service: &external_services::Model,
        config: ServiceConfig,
    ) -> Result<EndpointCheck, ExternalServiceError> {
        let refused = |reason: String| ExternalServiceError::Engine {
            service_id: Some(service.id),
            source: Box::new(crate::externalsvc::EngineError::EndpointNotVerified {
                service: service.name.clone(),
                container: service.name.clone(),
                reason,
            }),
        };
        let node = client.node_name().to_string();
        // The control plane dials the worker's service at the node's data
        // address: the worker must publish it there, not on another
        // interface (#2555 review).
        let data_address = self.worker_data_address(service).await?.unwrap_or_default();
        let dial_address = crate::externalsvc::dial_address(&data_address).ok_or_else(|| {
            refused(format!(
                "node '{node}' that runs it has data address '{data_address}', which is not an \
                 address its published binding can be checked against"
            ))
        })?;
        let verified = client
            .verify_endpoint(crate::remote_service_client::RemoteEndpointVerifyRequest {
                service_config: config,
                dial_address,
            })
            .await
            .map_err(|error| {
                refused(format!(
                    "the agent of node '{node}' that runs it did not confirm its container and \
                     ports: {error}"
                ))
            })?;
        Ok(EndpointCheck::Verified {
            node_id: Some(node_id),
            container_id: verified.container_id,
            ports: verified
                .ports
                .into_iter()
                .map(|port| (port.container_port, port.host_port))
                .collect(),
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
                "Config": { "Labels": { "temps.service_name": "postgres-test" } },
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

    /// A cluster is reached through its own topology and a service stored
    /// with another host is no container of ours: neither is checked. A
    /// service on a worker is confirmed by its agent, and one whose agent
    /// cannot be asked is refused, never passed (#2555 review).
    #[tokio::test]
    async fn a_service_is_checked_where_it_runs_and_refused_when_it_cannot_be() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let manager = manager_over(
            &fake,
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([Vec::<temps_entities::nodes::Model>::new()]),
        );
        let local = serde_json::json!({ "host": "localhost", "port": "5432" });
        let mut cluster = postgres_on(5432);
        cluster.topology = "cluster".to_string();
        for (service, parameters) in [
            (&cluster, local.clone()),
            (
                &postgres_on(5432),
                serde_json::json!({ "host": "db.example.com", "port": "5432" }),
            ),
        ] {
            let mut parameters = parameters;
            assert_eq!(
                manager
                    .verify_endpoint(service, ServiceType::Postgres, &mut parameters)
                    .await
                    .expect("not a container to check"),
                EndpointCheck::NotAContainer
            );
        }
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());

        // On a worker whose agent cannot be asked: refused, and nothing on
        // this host is inspected in its place.
        let mut on_worker = postgres_on(5432);
        on_worker.node_id = Some(3);
        let error = manager
            .verify_endpoint(&on_worker, ServiceType::Postgres, &mut local.clone())
            .await
            .expect_err("unconfirmed on its worker");
        assert!(
            matches!(&error, ExternalServiceError::Engine { source, .. }
                if matches!(source.as_ref(), crate::externalsvc::EngineError::EndpointNotVerified { reason, .. }
                    if reason.contains("agent of node 3"))),
            "{error:?}"
        );
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());

        // A standalone service here with no container is refused.
        let error = manager
            .verify_endpoint(
                &postgres_on(5432),
                ServiceType::Postgres,
                &mut local.clone(),
            )
            .await
            .expect_err("no container to connect to");
        assert!(error.to_string().contains("no container"), "{error}");
    }

    /// Review of #2555: the binding was checked against `127.0.0.1`, but the
    /// caller then dialled `localhost`, which a client may resolve to `::1`,
    /// where something else can listen. A local service is dialled at
    /// exactly the address the check confirmed: its host is pinned to it.
    #[tokio::test]
    async fn a_localhost_service_is_dialled_at_the_address_its_binding_was_checked_on() {
        let container = |host_ip: &str| {
            serde_json::json!({
                "Id": "orders",
                "Name": "/postgres-postgres-test",
                "Config": { "Labels": { "temps.service_name": "postgres-test" } },
                "State": { "Running": true, "Status": "running" },
                "NetworkSettings": { "Ports": { "5432/tcp": [
                    { "HostIp": host_ip, "HostPort": "5432" }
                ] } },
            })
        };
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/postgres-postgres-test/json",
            200,
            container("127.0.0.1"),
        );
        let manager = manager_over(
            &fake,
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres),
        );
        let service = postgres_on(5432);
        let mut parameters = serde_json::json!({ "host": "localhost", "port": "5432" });
        let check = manager
            .verify_endpoint(&service, ServiceType::Postgres, &mut parameters)
            .await
            .expect("published on the loopback address");
        assert!(matches!(
            check,
            EndpointCheck::Verified { node_id: None, .. }
        ));
        assert_eq!(parameters["host"], "127.0.0.1", "{parameters}");
        assert_eq!(parameters["port"], "5432");

        // The check runs against that same address: a container published
        // only on `::1` does not answer at `127.0.0.1`, and is refused.
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/postgres-postgres-test/json",
            200,
            container("::1"),
        );
        let manager = manager_over(
            &fake,
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres),
        );
        let mut parameters = serde_json::json!({ "host": "localhost", "port": "5432" });
        let error = manager
            .verify_endpoint(&service, ServiceType::Postgres, &mut parameters)
            .await
            .expect_err("not published on the address that is dialled");
        assert!(error.to_string().contains("127.0.0.1"), "{error}");
        assert_eq!(
            parameters["host"], "localhost",
            "nothing is pinned on a refusal"
        );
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
