// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! F-ha-7 end to end: a real pg_auto_failover cluster (monitor and two data
//! members, each on a port of its own, published on loopback as a
//! control-plane cluster's are), the monitor query and primary selection
//! the role reconciler runs, and the stable primary endpoint in front of
//! it. A planned switchover must reach an app that keeps the same
//! connection string, with no redeploy.
//!
//! Runs on the host's Docker and cleans up only what it creates; it skips
//! when Docker is unavailable.
//!
//! Run: `cargo test --lib -p temps-providers --features docker-tests -- switchover_docker`

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bollard::exec::{CreateExecOptions, StartExecResults};
use bollard::models::{ContainerCreateBody, HostConfig, NetworkCreateRequest, PortBinding};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, CreateImageOptionsBuilder, RemoveContainerOptions,
    StartContainerOptions,
};
use bollard::Docker;
use futures::{FutureExt, StreamExt};
use temps_network::primary_endpoint::{ForwarderSettings, PrimaryEndpointServer};
use tokio_postgres::error::SqlState;

use super::*;
use crate::externalsvc::postgres_cluster::{
    ClusterAuthSecrets, PostgresClusterConfig, DEFAULT_CLUSTER_IMAGE,
};
use crate::externalsvc::{ClusterMemberSpec, PostgresClusterService, ServiceResourceLimits};

const MONITOR_PGDATA: &str = "/var/lib/postgresql/monitor";
const APP_PASSWORD: &str = "AppUserSecret123";

struct Fixture {
    docker: Arc<Docker>,
    network: String,
    containers: Vec<String>,
}

impl Fixture {
    async fn new() -> Option<Self> {
        let docker = match Docker::connect_with_local_defaults() {
            Ok(docker) => Arc::new(docker),
            Err(e) => {
                eprintln!("Docker not available, skipping: {e}");
                return None;
            }
        };
        if docker.ping().await.is_err() {
            eprintln!("Docker daemon not responding, skipping");
            return None;
        }
        if docker.inspect_image(DEFAULT_CLUSTER_IMAGE).await.is_err() {
            let mut pull = docker.create_image(
                Some(
                    CreateImageOptionsBuilder::new()
                        .from_image(DEFAULT_CLUSTER_IMAGE)
                        .build(),
                ),
                None,
                None,
            );
            tokio::time::timeout(Duration::from_secs(600), async {
                while let Some(result) = pull.next().await {
                    result.expect("pull the HA image");
                }
            })
            .await
            .expect("HA image pull timed out");
        }
        let network = format!("temps-ha-endpoint-it-{}", uuid::Uuid::new_v4().simple());
        docker
            .create_network(NetworkCreateRequest {
                name: network.clone(),
                driver: Some("bridge".to_string()),
                ..Default::default()
            })
            .await
            .expect("create the test network");
        Some(Self {
            docker,
            network,
            containers: Vec::new(),
        })
    }

    /// Run a member listening on `port` inside its container and published
    /// on the host's loopback at the same port, as a control-plane member.
    async fn run(
        &mut self,
        name: &str,
        env: &HashMap<String, String>,
        cmd: Vec<String>,
        port: u16,
    ) {
        let key = format!("{port}/tcp");
        let body = ContainerCreateBody {
            image: Some(DEFAULT_CLUSTER_IMAGE.to_string()),
            cmd: Some(cmd),
            env: Some(env.iter().map(|(k, v)| format!("{k}={v}")).collect()),
            hostname: Some(name.to_string()),
            exposed_ports: Some(vec![key.clone()]),
            host_config: Some(HostConfig {
                network_mode: Some(self.network.clone()),
                port_bindings: Some(HashMap::from([(
                    key,
                    Some(vec![PortBinding {
                        host_ip: Some("127.0.0.1".to_string()),
                        host_port: Some(port.to_string()),
                    }]),
                )])),
                ..Default::default()
            }),
            ..Default::default()
        };
        self.docker
            .create_container(
                Some(CreateContainerOptionsBuilder::new().name(name).build()),
                body,
            )
            .await
            .unwrap_or_else(|e| panic!("create {name}: {e}"));
        self.containers.push(name.to_string());
        self.docker
            .start_container(name, None::<StartContainerOptions>)
            .await
            .unwrap_or_else(|e| panic!("start {name}: {e}"));
    }

    async fn exec(&self, container: &str, cmd: Vec<String>, user: Option<&str>) -> (i64, String) {
        let exec = self
            .docker
            .create_exec(
                container,
                CreateExecOptions {
                    cmd: Some(cmd),
                    user: user.map(str::to_string),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    ..Default::default()
                },
            )
            .await
            .unwrap_or_else(|e| panic!("exec in {container}: {e}"));
        let mut out = String::new();
        if let Ok(StartExecResults::Attached { mut output, .. }) =
            self.docker.start_exec(&exec.id, None).await
        {
            while let Some(Ok(chunk)) = output.next().await {
                out.push_str(&chunk.to_string());
            }
        }
        let code = self
            .docker
            .inspect_exec(&exec.id)
            .await
            .ok()
            .and_then(|i| i.exit_code)
            .unwrap_or(-1);
        (code, out)
    }

    async fn state(&self, monitor: &str) -> String {
        self.exec(
            monitor,
            vec![
                "bash".into(),
                "-c".into(),
                format!("gosu postgres pg_autoctl show state --pgdata {MONITOR_PGDATA}"),
            ],
            None,
        )
        .await
        .1
    }

    /// Wait until the monitor reports and assigns `node` `state`.
    async fn wait_for(&self, monitor: &str, node: &str, state: &str, timeout: Duration) {
        let start = Instant::now();
        loop {
            let current = self.state(monitor).await;
            let reached = current.lines().any(|l| {
                let cols: Vec<&str> = l.split('|').map(str::trim).collect();
                cols.first() == Some(&node)
                    && cols.len() >= 7
                    && cols[5] == state
                    && cols[6] == state
            });
            if reached {
                return;
            }
            assert!(
                start.elapsed() < timeout,
                "{node} did not reach {state} within {timeout:?}:\n{current}"
            );
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    async fn cleanup(&self) {
        for name in &self.containers {
            let _ = self
                .docker
                .remove_container(
                    name,
                    Some(RemoveContainerOptions {
                        force: true,
                        v: true,
                        ..Default::default()
                    }),
                )
                .await;
        }
        let _ = self.docker.remove_network(&self.network).await;
    }
}

/// Distinct free loopback ports.
fn free_ports(count: usize) -> Vec<u16> {
    let listeners: Vec<std::net::TcpListener> = (0..count)
        .map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap())
        .collect();
    listeners
        .iter()
        .map(|l| l.local_addr().unwrap().port())
        .collect()
}

fn member_row(ordinal: i32, role: &str, container: &str, port: u16) -> service_members::Model {
    let now = chrono::Utc::now();
    service_members::Model {
        id: 100 + ordinal,
        service_id: 7,
        node_id: None,
        role: role.to_string(),
        container_id: None,
        container_name: container.to_string(),
        hostname: Some(container.to_string()),
        port: Some(i32::from(port)),
        compute_ip: None,
        status: "running".to_string(),
        ordinal,
        config: None,
        provisioning_step: None,
        provisioning_error: None,
        created_at: now,
        updated_at: now,
    }
}

/// Connect as the app does, with the one connection string it was deployed
/// with, and write a row. Returns the port of the member that took it.
async fn app_write(endpoint_port: u16, label: &str) -> Result<u16, tokio_postgres::Error> {
    let (client, connection) = tokio_postgres::connect(
        &format!(
            "host=127.0.0.1 port={endpoint_port} user=appuser password={APP_PASSWORD} \
             dbname=appdb connect_timeout=3"
        ),
        tokio_postgres::NoTls,
    )
    .await?;
    let driver = tokio::spawn(connection);
    let row = client
        .query_one(
            "INSERT INTO writes (label, member_port) VALUES ($1, current_setting('port')) \
             RETURNING member_port",
            &[&label],
        )
        .await;
    drop(client);
    let _ = driver.await;
    let port: String = row?.get(0);
    Ok(port.parse().expect("a port"))
}

#[tokio::test]
async fn an_app_on_the_stable_endpoint_writes_to_the_new_primary_after_a_switchover_without_a_redeploy(
) {
    let Some(mut fx) = Fixture::new().await else {
        return;
    };
    let suffix = fx.network[fx.network.len() - 8..].to_string();
    let svc = PostgresClusterService::new(format!("haep{suffix}"));
    let auth = ClusterAuthSecrets::generate();
    let config = PostgresClusterConfig {
        database: "appdb".to_string(),
        username: "appuser".to_string(),
        password: Some(APP_PASSWORD.to_string()),
        max_connections: 100,
        replicas: 1,
        docker_image: None,
        ssl_mode: "prefer".to_string(),
    };
    let ports = free_ports(4);
    let (monitor_port, endpoint_port) = (ports[0], ports[3]);
    let member_ports = [ports[0], ports[1], ports[2]];
    let spec = |ordinal: i32, hostname: Option<String>| ClusterMemberSpec {
        role: if ordinal == 0 { "monitor" } else { "replica" }.to_string(),
        node_id: None,
        ordinal,
        hostname,
    };
    // The container names the members get, which are also the names they
    // register under and reach each other by on the test network.
    let name = |ordinal: i32| {
        svc.build_member_params(
            &spec(ordinal, None),
            &config,
            "monitor",
            monitor_port,
            member_ports[ordinal as usize],
            ServiceResourceLimits::default(),
            &auth,
        )
        .container_name
    };
    let (monitor, n1, n2) = (name(0), name(1), name(2));

    let result = std::panic::AssertUnwindSafe(async {
        // ---- A cluster: n1 primary, n2 its standby ----
        for ordinal in 0..3 {
            let member = spec(ordinal, Some(name(ordinal)));
            let port = member_ports[ordinal as usize];
            let params = svc.build_member_params(
                &member,
                &config,
                &monitor,
                monitor_port,
                port,
                ServiceResourceLimits::default(),
                &auth,
            );
            let command = params.command.clone().expect("member command");
            fx.run(&params.container_name, &params.environment, command, port)
                .await;
            if ordinal == 1 {
                fx.wait_for(&monitor, &n1, "single", Duration::from_secs(240))
                    .await;
            }
        }
        fx.wait_for(&monitor, &n1, "primary", Duration::from_secs(240))
            .await;
        fx.wait_for(&monitor, &n2, "secondary", Duration::from_secs(240))
            .await;

        // ---- The role reconciler's monitor query and choice, feeding the
        // endpoint (every 500 ms here, every TICK_INTERVAL in production) ----
        let rows = vec![
            member_row(0, "monitor", &monitor, monitor_port),
            member_row(1, "replica", &n1, member_ports[1]),
            member_row(2, "replica", &n2, member_ports[2]),
        ];
        let table = Arc::new(PrimaryEndpointTable::new());
        let feeder_table = table.clone();
        let feeder_auth = auth.clone();
        let feeder = tokio::spawn(async move {
            loop {
                if let Ok(nodes) = query_monitor(
                    7,
                    "127.0.0.1",
                    i32::from(monitor_port),
                    Some(&feeder_auth),
                )
                .await
                {
                    feeder_table.set(
                        7,
                        cluster_primary(endpoint_port, &nodes, &rows, &HashMap::new(), None),
                    );
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        });
        let _endpoint = PrimaryEndpointServer::spawn(
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            table.control_plane(),
            ForwarderSettings::default(),
        );

        // ---- The app, deployed once, writes through the endpoint ----
        let mut first = None;
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(60) {
            if let Ok((client, connection)) = tokio_postgres::connect(
                &format!(
                    "host=127.0.0.1 port={endpoint_port} user=appuser \
                     password={APP_PASSWORD} dbname=appdb connect_timeout=3"
                ),
                tokio_postgres::NoTls,
            )
            .await
            {
                tokio::spawn(connection);
                client
                    .batch_execute(
                        "CREATE TABLE IF NOT EXISTS writes \
                         (id serial PRIMARY KEY, label text NOT NULL, member_port text NOT NULL)",
                    )
                    .await
                    .expect("create the app's table on the primary");
                first = Some(client);
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let pooled = first.expect("the endpoint forwards to the primary within 60s");
        assert_eq!(
            app_write(endpoint_port, "before").await.expect("write before"),
            member_ports[1],
            "before the switchover writes land on n1"
        );

        // ---- Planned switchover to n2, as the console's Promote runs it ----
        let (code, out) = fx
            .exec(
                &n2,
                vec![
                    "pg_autoctl".into(),
                    "perform".into(),
                    "promotion".into(),
                    "--pgdata".into(),
                    "/var/lib/postgresql/pgdata".into(),
                ],
                Some("postgres"),
            )
            .await;
        assert_eq!(code, 0, "perform promotion: {out}");
        fx.wait_for(&monitor, &n2, "primary", Duration::from_secs(180))
            .await;
        let switched = Instant::now();

        // ---- The same app, same connection string, no redeploy ----
        let mut errors = Vec::new();
        let landed = loop {
            match app_write(endpoint_port, "after").await {
                Ok(port) => break port,
                Err(error) => {
                    assert_ne!(
                        error.code(),
                        Some(&SqlState::READ_ONLY_SQL_TRANSACTION),
                        "the endpoint sent a write to a read-only standby: {error}"
                    );
                    errors.push(error.to_string());
                }
            }
            assert!(
                switched.elapsed() < Duration::from_secs(30),
                "no write through the endpoint landed within 30s of the switchover: {errors:?}\n{}",
                fx.state(&monitor).await
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        eprintln!(
            "first write through the endpoint after the switchover: {:?} later, on port {landed} \
             ({} failed attempts)",
            switched.elapsed(),
            errors.len()
        );
        assert_eq!(landed, member_ports[2], "after the switchover writes land on n2");

        // A connection the pool held across the switchover is closed, never
        // left writing to the demoted member.
        let stale = pooled
            .execute(
                "INSERT INTO writes (label, member_port) VALUES ('stale', current_setting('port'))",
                &[],
            )
            .await;
        match stale {
            Ok(_) => panic!("a connection opened before the switchover still wrote"),
            Err(error) => assert_ne!(
                error.code(),
                Some(&SqlState::READ_ONLY_SQL_TRANSACTION),
                "a pooled connection reached the demoted member: {error}"
            ),
        }

        // What a deploy-time address of n1 (the old POSTGRES_PRIMARY_URL)
        // would now get: a read-only standby.
        let (old, connection) = tokio_postgres::connect(
            &format!(
                "host=127.0.0.1 port={} user=appuser password={APP_PASSWORD} dbname=appdb \
                 connect_timeout=3",
                member_ports[1]
            ),
            tokio_postgres::NoTls,
        )
        .await
        .expect("n1 still accepts connections as a standby");
        tokio::spawn(connection);
        let refused = old
            .execute(
                "INSERT INTO writes (label, member_port) VALUES ('old-url', current_setting('port'))",
                &[],
            )
            .await
            .expect_err("n1 is a standby now");
        assert_eq!(refused.code(), Some(&SqlState::READ_ONLY_SQL_TRANSACTION));
        // The row written before the switchover survived it.
        let before: i64 = old
            .query_one("SELECT count(*) FROM writes WHERE label = 'before'", &[])
            .await
            .expect("read on the standby")
            .get(0);
        assert_eq!(before, 1);

        feeder.abort();
    })
    .catch_unwind()
    .await;
    fx.cleanup().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}
