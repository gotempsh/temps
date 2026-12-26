// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A change to a PostgreSQL service on a worker node, from the control plane's
//! manager through the agent's own handlers to a real container.
//!
//! Temps does not replace a worker's container, so a change that needs a new
//! one is refused while the database keeps running. It used to be stored, the
//! database was stopped, and creating the new container then failed because
//! the old one still had its name.
//!
//! Needs Docker and the image, and skips with a printed reason without them.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration-test helpers: panicking is how a test fails"
)]
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bollard::exec::{CreateExecOptions, StartExecResults};
use bollard::Docker;
use futures::StreamExt;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait};
use serde_json::{json, Value};
use temps_core::EncryptionService;
use temps_node_agent::server::{build_router, AgentEngines, SharedNetwork};
use temps_node_agent::AgentConfig;
use temps_providers::externalsvc::ServiceType;
use temps_providers::services::{
    CreateExternalServiceRequest, ExternalServiceError, ExternalServiceManager,
    UpdateExternalServiceRequest,
};
use temps_test_utils::TestDatabase;

const IMAGE: &str = "gotempsh/postgres-walg:18-bookworm";

struct NoPluginBuilds;

#[async_trait::async_trait]
impl temps_node_agent::plugin_build_handler::PluginContainerBuilder for NoPluginBuilds {
    async fn build_from_archive(
        &self,
        _archive: &std::path::Path,
        _target: &str,
        _output: &std::path::Path,
    ) -> Result<(), temps_node_agent::plugin_build_handler::PluginBuildError> {
        Err(temps_node_agent::plugin_build_handler::PluginBuildError::RuntimeMissing)
    }
}

/// A worker as an enrolled one is: the agent's own router behind TLS with a
/// certificate of the cluster CA, and a key to seal its requests to.
struct Worker {
    address: String,
    token: &'static str,
    sealing_key: String,
    ca: temps_core::node_pki::ClusterCa,
}

async fn serve_worker(docker: Docker) -> Worker {
    let unused = Arc::new(
        temps_deployer::remote::RemoteNodeDeployer::new(
            "http://127.0.0.1:9".into(),
            "unused".into(),
            "no-io".into(),
        )
        .expect("build an unused remote deployer"),
    );
    let (private_key, sealing_key) =
        temps_core::worker_ingress::generate_ingress_key().expect("a sealing key");
    let token = "worker-update-token";
    let directory = std::env::temp_dir().join("temps-worker-service-update");
    let config: AgentConfig = serde_json::from_value(json!({
        "listen_address": "127.0.0.1:0",
        "token": token,
        "node_name": "worker-1",
        "control_plane_url": "https://control.example.com",
        "node_id": 1,
        "dns_data_dir": directory,
        "mesh_key_dir": directory,
        "public_ingress_private_key": private_key,
    }))
    .expect("an agent configuration");
    let router = build_router(
        unused.clone(),
        unused,
        Some(docker),
        &config,
        SharedNetwork {
            overlay_bridge_address: Default::default(),
            overlay_peers: Default::default(),
            host_bind_address: Arc::new(std::sync::RwLock::new("127.0.0.1".into())),
            dns_policy: temps_node_dns::open_dns_policy_slot(),
            node_endpoint: Default::default(),
        },
        Default::default(),
        AgentEngines {
            service_runtime: Arc::new(temps_providers::node_runtime::ProvidersNodeRuntime),
            plugin_builder: Arc::new(NoPluginBuilds),
        },
        temps_host_policy::LocalHostPolicy::unrestricted(),
    );

    let ca = temps_core::node_pki::generate_cluster_ca().expect("a cluster CA");
    let names = ["127.0.0.1".to_string()];
    let csr = temps_core::node_pki::generate_node_keypair_csr("worker-1", &names).expect("a CSR");
    let leaf = temps_core::node_pki::sign_node_csr(&ca.cert_pem, &ca.key_pem, &csr.csr_pem, &names)
        .expect("the worker's certificate");
    let certificates = rustls_pemfile::certs(&mut leaf.cert_pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .expect("parse the certificate");
    let key = rustls_pemfile::private_key(&mut csr.key_pem.as_bytes())
        .expect("parse the key")
        .expect("a key");
    let tls =
        rustls::ServerConfig::builder_with_provider(temps_core::tls_provider::crypto_provider())
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .with_no_client_auth()
            .with_single_cert(certificates, key)
            .expect("a TLS configuration");
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the agent");
    let port = listener.local_addr().expect("the agent's address").port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (acceptor, router) = (acceptor.clone(), router.clone());
            tokio::spawn(async move {
                let Ok(stream) = acceptor.accept(stream).await else {
                    return;
                };
                let service = hyper_util::service::TowerToHyperService::new(router);
                let _ = hyper_util::server::conn::auto::Builder::new(
                    hyper_util::rt::TokioExecutor::new(),
                )
                .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                .await;
            });
        }
    });
    Worker {
        address: format!("https://127.0.0.1:{port}"),
        token,
        sealing_key,
        ca,
    }
}

/// Removes the container and its volume, on every path.
struct Cleanup {
    docker: Docker,
    container: String,
    volume: String,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let (docker, container, volume) = (
            self.docker.clone(),
            self.container.clone(),
            self.volume.clone(),
        );
        let _ = std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            rt.block_on(async move {
                let _ = docker
                    .remove_container(
                        &container,
                        Some(bollard::query_parameters::RemoveContainerOptions {
                            force: true,
                            v: true,
                            ..Default::default()
                        }),
                    )
                    .await;
                let _ = docker
                    .remove_volume(
                        &volume,
                        None::<bollard::query_parameters::RemoveVolumeOptions>,
                    )
                    .await;
            });
        })
        .join();
    }
}

/// Run `sql` in the container; its output, or `None` when psql fails.
async fn psql(docker: &Docker, container: &str, sql: &str) -> Option<String> {
    let command = [
        "psql",
        "-h",
        "/var/run/postgresql",
        "-U",
        "postgres",
        "-v",
        "ON_ERROR_STOP=1",
        "-Atc",
        sql,
    ];
    let exec = docker
        .create_exec(
            container,
            CreateExecOptions {
                attach_stdout: Some(true),
                cmd: Some(command.map(str::to_string).to_vec()),
                env: Some(vec!["PGPASSWORD=worker-update-test".to_string()]),
                ..Default::default()
            },
        )
        .await
        .ok()?;
    let mut text = String::new();
    if let StartExecResults::Attached { mut output, .. } =
        docker.start_exec(&exec.id, None).await.ok()?
    {
        while let Some(Ok(line)) = output.next().await {
            text.push_str(&line.to_string());
        }
    }
    let ended = docker.inspect_exec(&exec.id).await.ok()?;
    (ended.exit_code == Some(0)).then(|| text.trim().to_string())
}

async fn psql_when_ready(docker: &Docker, container: &str, sql: &str) -> String {
    let started = Instant::now();
    loop {
        if let Some(text) = psql(docker, container, sql).await {
            return text;
        }
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "{container} did not answer: {sql}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// The container's ID and when it was started: both the same as long as
/// nobody replaced, stopped or restarted it.
async fn identity(docker: &Docker, container: &str) -> (Option<String>, bool, Option<String>) {
    let info = docker
        .inspect_container(
            container,
            None::<bollard::query_parameters::InspectContainerOptions>,
        )
        .await
        .expect("inspect the container");
    let state = info.state.unwrap_or_default();
    (
        info.id,
        state.running.unwrap_or(false),
        state.started_at.map(|at| at.to_string()),
    )
}

async fn parameters(manager: &ExternalServiceManager, id: i32) -> HashMap<String, Value> {
    manager
        .get_service_details(id)
        .await
        .expect("the service")
        .current_parameters
        .expect("its parameters")
}

fn change(parameters: Value, docker_image: Option<&str>) -> UpdateExternalServiceRequest {
    UpdateExternalServiceRequest {
        name: None,
        parameters: serde_json::from_value(parameters).expect("parameters"),
        docker_image: docker_image.map(str::to_string),
    }
}

#[tokio::test]
async fn a_change_that_needs_a_new_container_leaves_a_worker_database_running() {
    let docker = match Docker::connect_with_local_defaults() {
        Ok(docker) if docker.ping().await.is_ok() => docker,
        _ => {
            println!("Docker not available, skipping");
            return;
        }
    };
    if docker.inspect_image(IMAGE).await.is_err() {
        println!("{IMAGE} not present, skipping");
        return;
    }
    let database = match TestDatabase::with_migrations().await {
        Ok(database) => database,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("No test database, skipping: {error}");
            return;
        }
        Err(error) => panic!("test database setup failed: {error}"),
    };
    let db = database.connection_arc();
    let encryption = Arc::new(EncryptionService::new_from_password("worker-update-test"));

    let worker = serve_worker(docker.clone()).await;
    temps_entities::settings::Entity::delete_by_id(1)
        .exec(db.as_ref())
        .await
        .expect("clear the settings");
    temps_entities::settings::ActiveModel {
        id: Set(1),
        data: Set(json!({"multi_node": {
            "cluster_ca_cert_pem": worker.ca.cert_pem,
            "cluster_ca_key_encrypted": encryption
                .encrypt_string(&worker.ca.key_pem)
                .expect("seal the CA key"),
        }})),
        created_at: Set(chrono::Utc::now()),
        updated_at: Set(chrono::Utc::now()),
    }
    .insert(db.as_ref())
    .await
    .expect("store the cluster CA");
    let node = temps_entities::nodes::ActiveModel {
        name: Set("worker-1".to_string()),
        token_hash: Set("hash".to_string()),
        token_encrypted: Set(Some(encryption.encrypt_string(worker.token).expect("seal"))),
        address: Set(worker.address.clone()),
        edge_public_key: Set(Some(worker.sealing_key.clone())),
        private_address: Set("10.0.0.2".to_string()),
        role: Set("worker".to_string()),
        status: Set("active".to_string()),
        labels: Set(json!({})),
        capacity: Set(json!({})),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert the worker");
    let manager = ExternalServiceManager::new(
        db.clone(),
        encryption.clone(),
        Arc::new(docker.clone()),
        Arc::new(temps_dns::DnsRegistry::new(db)),
    );

    let name = format!("upd-{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
    let container = format!("postgres-{name}");
    let _cleanup = Cleanup {
        docker: docker.clone(),
        container: container.clone(),
        volume: format!("{container}_data"),
    };
    let port = {
        let free = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
        free.local_addr().expect("its number").port()
    };
    let node_id = node.id;
    let create_request = || CreateExternalServiceRequest {
        name: name.clone(),
        service_type: ServiceType::Postgres,
        version: None,
        parameters: HashMap::from([
            ("docker_image".to_string(), json!(IMAGE)),
            ("username".to_string(), json!("postgres")),
            ("database".to_string(), json!("postgres")),
            ("password".to_string(), json!("worker-update-test")),
            ("port".to_string(), json!(port.to_string())),
        ]),
        node_id: Some(node_id),
        topology: "standalone".to_string(),
        members: Vec::new(),
    };
    let service = manager
        .create_service(create_request())
        .await
        .expect("create the service on the worker");
    psql_when_ready(&docker, &container, "SELECT 1").await;
    // The image restarts the server once while it sets the database up.
    tokio::time::sleep(Duration::from_secs(3)).await;
    psql_when_ready(
        &docker,
        &container,
        "CREATE TABLE kept AS SELECT 'still here'::text AS word",
    )
    .await;

    let before = identity(&docker, &container).await;
    let stored = parameters(&manager, service.id).await;

    for (what, request) in [
        ("env", change(json!({"env": {"TZ": "Europe/Madrid"}}), None)),
        (
            "max_connections",
            change(json!({"max_connections": 150}), None),
        ),
        (
            "port",
            change(json!({"port": (port ^ 1).to_string()}), None),
        ),
        (
            "docker_image",
            change(json!({}), Some("gotempsh/postgres-walg:17-bookworm")),
        ),
        (
            "max_connections",
            change(json!({"max_connections": 150, "ssl_mode": "require"}), None),
        ),
    ] {
        let answer = manager.update_service(service.id, request).await;
        let now = identity(&docker, &container).await;
        assert_eq!(
            now, before,
            "{what}: the database was stopped or replaced; the answer was {answer:?}"
        );
        let refused = answer.expect_err("the change cannot be applied");
        assert!(
            matches!(refused, ExternalServiceError::WorkerContainerFixed { .. }),
            "{what}: {refused:?}"
        );
        let text = refused.to_string();
        assert!(text.contains(what), "{what}: {text}");
        assert!(text.contains("Nothing was changed"), "{text}");
        assert_eq!(
            parameters(&manager, service.id).await,
            stored,
            "{what}: a refused change must not be stored"
        );
    }

    // What needs no new container is stored, and an empty save changes nothing.
    for request in [
        change(json!({"ssl_mode": "require"}), None),
        change(json!({}), None),
        change(json!({"port": port.to_string()}), Some(IMAGE)),
    ] {
        manager
            .update_service(service.id, request)
            .await
            .expect("needs no new container");
        assert_eq!(identity(&docker, &container).await, before);
    }
    let after = parameters(&manager, service.id).await;
    assert_eq!(after.get("ssl_mode"), Some(&json!("require")));
    assert_eq!(
        psql(&docker, &container, "SELECT word FROM kept")
            .await
            .as_deref(),
        Some("still here")
    );

    // An edit used to be stored although the container never got it. Putting
    // back what the container runs with needs no new one, and is accepted.
    let mut wrong = temps_entities::external_services::Entity::find_by_id(service.id)
        .one(database.connection())
        .await
        .expect("read the service")
        .expect("the service");
    let config = encryption
        .decrypt_string(wrong.config.as_deref().expect("a configuration"))
        .expect("open the configuration");
    let mut config: serde_json::Map<String, Value> =
        serde_json::from_str(&config).expect("parse the configuration");
    config.insert("port".into(), json!((port ^ 1).to_string()));
    config.insert("docker_image".into(), json!("postgres:17"));
    config.insert("max_connections".into(), json!(150));
    config.insert("env".into(), json!({"TZ": "Europe/Madrid"}));
    wrong.config = Some(
        encryption
            .encrypt_string(&Value::Object(config).to_string())
            .expect("seal the configuration"),
    );
    let sealed = wrong.config.clone();
    let mut wrong: temps_entities::external_services::ActiveModel = wrong.into();
    wrong.config = Set(sealed);
    wrong
        .update(database.connection())
        .await
        .expect("store what an earlier release left");
    let refused = manager
        .update_service(service.id, change(json!({"env": {"TZ": "UTC"}}), None))
        .await
        .expect_err("the container has another value");
    assert!(
        matches!(refused, ExternalServiceError::WorkerContainerFixed { .. }),
        "{refused:?}"
    );
    // Sending the stored value again must not be answered as if the container
    // had it: the image would still be the old one.
    let left = parameters(&manager, service.id).await;
    for (what, request) in [
        ("docker_image", change(json!({}), Some("postgres:17"))),
        (
            "port",
            change(json!({"port": (port ^ 1).to_string()}), None),
        ),
        (
            "max_connections",
            change(json!({"max_connections": 150}), None),
        ),
        ("env", change(json!({"env": {"TZ": "Europe/Madrid"}}), None)),
    ] {
        let refused = manager
            .update_service(service.id, request)
            .await
            .expect_err("the container has another value");
        assert!(
            matches!(refused, ExternalServiceError::WorkerContainerFixed { .. }),
            "{what}: {refused:?}"
        );
        assert!(refused.to_string().contains(what), "{what}: {refused}");
        assert_eq!(parameters(&manager, service.id).await, left);
    }
    // A change that names none of them still works.
    manager
        .update_service(service.id, change(json!({"ssl_mode": "prefer"}), None))
        .await
        .expect("needs no container");
    assert_eq!(identity(&docker, &container).await, before);
    manager
        .update_service(
            service.id,
            change(
                json!({
                    "port": port.to_string(),
                    "max_connections": 100,
                    "env": {"TZ": null},
                }),
                Some(IMAGE),
            ),
        )
        .await
        .expect("the container already runs with these");
    let corrected = parameters(&manager, service.id).await;
    assert_eq!(corrected.get("port"), Some(&json!(port.to_string())));
    assert_eq!(corrected.get("docker_image"), Some(&json!(IMAGE)));
    assert_eq!(corrected.get("env"), None);
    assert_eq!(identity(&docker, &container).await, before);

    // Stop and start keep the same container and its data.
    manager.stop_service(service.id).await.expect("stop");
    assert!(!identity(&docker, &container).await.1, "it is stopped");
    manager.start_service(service.id).await.expect("start");
    let started = identity(&docker, &container).await;
    assert_eq!((started.0, started.1), (before.0, true));
    assert_eq!(
        psql_when_ready(&docker, &container, "SELECT word FROM kept").await,
        "still here"
    );

    // A node that does not answer: what needs no container is stored, what
    // needs one fails and is not.
    let mut unreachable: temps_entities::nodes::ActiveModel = node.clone().into();
    unreachable.address = Set("https://127.0.0.1:9".to_string());
    unreachable
        .update(database.connection())
        .await
        .expect("move the node");
    let unanswered = parameters(&manager, service.id).await;
    manager
        .update_service(service.id, change(json!({"max_connections": 150}), None))
        .await
        .expect_err("the node does not answer");
    assert_eq!(parameters(&manager, service.id).await, unanswered);
    manager
        .update_service(service.id, change(json!({}), Some(IMAGE)))
        .await
        .expect_err("whether the container has this image cannot be told");
    manager
        .update_service(service.id, change(json!({"ssl_mode": "disable"}), None))
        .await
        .expect("needs no container");
    let mut back: temps_entities::nodes::ActiveModel = node.into();
    back.address = Set(worker.address.clone());
    back.update(database.connection())
        .await
        .expect("move the node back");

    // Without a container there is nothing to replace: the edit creates it,
    // on the volume the data is on.
    docker
        .remove_container(
            &container,
            Some(bollard::query_parameters::RemoveContainerOptions {
                force: true,
                ..Default::default()
            }),
        )
        .await
        .expect("remove the container");
    manager
        .update_service(service.id, change(json!({"max_connections": 150}), None))
        .await
        .expect("create the container with the new setting");
    assert_eq!(
        psql_when_ready(&docker, &container, "SHOW max_connections").await,
        "150"
    );
    assert_eq!(
        psql_when_ready(&docker, &container, "SELECT word FROM kept").await,
        "still here"
    );

    // A service whose record is gone while its container still runs, as after
    // restoring an older backup of Temps. Creating one with the same name
    // fails, and must not stop the database that is there.
    psql_when_ready(&docker, &container, "SELECT 1").await;
    let running = identity(&docker, &container).await;
    temps_entities::external_services::Entity::delete_by_id(service.id)
        .exec(database.connection())
        .await
        .expect("forget the service");
    let refused = manager
        .create_service(create_request())
        .await
        .expect_err("its container is there already");
    assert_eq!(identity(&docker, &container).await, running, "{refused:?}");
    assert!(refused.to_string().contains(&container), "{refused}");
}
