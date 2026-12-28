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
    volumes: Vec<String>,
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
            volumes: Vec::new(),
        })
    }

    /// Run a member listening on `port` inside its container and published
    /// on the host's loopback at the same port, as a control-plane member.
    /// `data` is where it keeps its data, on the volume `<name>_data` a
    /// control-plane member has, or `None` for an anonymous one.
    async fn run(
        &mut self,
        name: &str,
        env: &HashMap<String, String>,
        cmd: Vec<String>,
        port: u16,
        data: Option<&str>,
    ) {
        let volume = format!("{name}_data");
        if data.is_some() {
            self.volumes.push(volume.clone());
        }
        let key = format!("{port}/tcp");
        let body = ContainerCreateBody {
            image: Some(DEFAULT_CLUSTER_IMAGE.to_string()),
            cmd: Some(cmd),
            env: Some(env.iter().map(|(k, v)| format!("{k}={v}")).collect()),
            hostname: Some(name.to_string()),
            exposed_ports: Some(vec![key.clone()]),
            labels: Some(crate::services::manager::member_ownership::member_labels(
                name,
            )),
            host_config: Some(HostConfig {
                network_mode: Some(self.network.clone()),
                binds: data.map(|path| vec![format!("{volume}:{path}")]),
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
        for volume in &self.volumes {
            let _ = self
                .docker
                .remove_volume(
                    volume,
                    None::<bollard::query_parameters::RemoveVolumeOptions>,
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
        monitor_dropped_at: None,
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

/// A pg_auto_failover cluster under test: its service, secrets and
/// settings, and the monitor every member registers with.
struct TestCluster {
    svc: PostgresClusterService,
    auth: ClusterAuthSecrets,
    config: PostgresClusterConfig,
    monitor_port: u16,
    monitor: String,
}

impl TestCluster {
    fn new(fx: &Fixture, monitor_port: u16) -> Self {
        let suffix = fx.network[fx.network.len() - 8..].to_string();
        let mut cluster = Self {
            svc: PostgresClusterService::new(format!("haep{suffix}")),
            auth: ClusterAuthSecrets::generate(),
            config: PostgresClusterConfig {
                database: "appdb".to_string(),
                username: "appuser".to_string(),
                password: Some(APP_PASSWORD.to_string()),
                max_connections: 100,
                replicas: 1,
                docker_image: None,
                ssl_mode: "prefer".to_string(),
            },
            monitor_port,
            monitor: String::new(),
        };
        cluster.monitor = cluster.name(0, monitor_port);
        cluster
    }

    fn spec(ordinal: i32, hostname: Option<String>) -> ClusterMemberSpec {
        ClusterMemberSpec {
            role: if ordinal == 0 { "monitor" } else { "replica" }.to_string(),
            node_id: None,
            ordinal,
            hostname,
        }
    }

    /// The container name member `ordinal` gets, which is also the name it
    /// registers under and is reached by on the test network.
    fn name(&self, ordinal: i32, port: u16) -> String {
        self.svc
            .build_member_params(
                &Self::spec(ordinal, None),
                &self.config,
                "monitor",
                self.monitor_port,
                port,
                ServiceResourceLimits::default(),
                &self.auth,
            )
            .container_name
    }

    /// Start member `ordinal` (0 is the monitor) listening on `port`.
    async fn start_member(&self, fx: &mut Fixture, ordinal: i32, port: u16) -> String {
        self.start_member_keeping_data(fx, ordinal, port, false)
            .await
    }

    /// [`Self::start_member`], with its data on a named volume if `on_volume`.
    async fn start_member_keeping_data(
        &self,
        fx: &mut Fixture,
        ordinal: i32,
        port: u16,
        on_volume: bool,
    ) -> String {
        let params = self.svc.build_member_params(
            &Self::spec(ordinal, Some(self.name(ordinal, port))),
            &self.config,
            &self.monitor,
            self.monitor_port,
            port,
            ServiceResourceLimits::default(),
            &self.auth,
        );
        let command = params.command.clone().expect("member command");
        let data = on_volume.then_some(params.volume_path.as_str());
        fx.run(
            &params.container_name,
            &params.environment,
            command,
            port,
            data,
        )
        .await;
        params.container_name
    }

    /// Feed the endpoint from the role reconciler's monitor query and
    /// choice over the member rows `rows` holds at each read (every 500 ms
    /// here, every TICK_INTERVAL in production), as the control plane does
    /// over the `service_members` table.
    fn feed(
        &self,
        table: Arc<PrimaryEndpointTable>,
        endpoint_port: u16,
        rows: Arc<std::sync::Mutex<Vec<service_members::Model>>>,
    ) -> tokio::task::JoinHandle<()> {
        let auth = self.auth.clone();
        let monitor_port = self.monitor_port;
        tokio::spawn(async move {
            loop {
                if let Ok(nodes) =
                    query_monitor(7, "127.0.0.1", i32::from(monitor_port), Some(&auth)).await
                {
                    let rows = rows.lock().unwrap().clone();
                    table.set(
                        7,
                        cluster_primary(endpoint_port, &nodes, &rows, &HashMap::new()),
                    );
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        })
    }

    /// A planned switchover to `node`, as the console's Promote runs it.
    async fn promote(&self, fx: &Fixture, node: &str) {
        let (code, out) = fx
            .exec(
                node,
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
        assert_eq!(code, 0, "perform promotion on {node}: {out}");
        fx.wait_for(&self.monitor, node, "primary", Duration::from_secs(180))
            .await;
    }
}

/// The app's first connection through the endpoint, once it forwards, with
/// the app's table created on the primary.
async fn open_app_through(endpoint_port: u16) -> tokio_postgres::Client {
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
            return client;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("the endpoint did not forward to the primary within 60s");
}

/// Write through the endpoint until a write lands, within 30 s of
/// `switched`, never on a read-only standby. Returns the member's port.
async fn first_write_after(
    fx: &Fixture,
    monitor: &str,
    endpoint_port: u16,
    switched: Instant,
) -> u16 {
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
            fx.state(monitor).await
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    eprintln!(
        "first write through the endpoint after the switchover: {:?} later, on port {landed} \
         ({} failed attempts)",
        switched.elapsed(),
        errors.len()
    );
    landed
}

#[tokio::test]
async fn an_app_on_the_stable_endpoint_writes_to_the_new_primary_after_a_switchover_without_a_redeploy(
) {
    let Some(mut fx) = Fixture::new().await else {
        return;
    };
    let ports = free_ports(4);
    let (monitor_port, endpoint_port) = (ports[0], ports[3]);
    let member_ports = [ports[0], ports[1], ports[2]];
    let cluster = TestCluster::new(&fx, monitor_port);
    let monitor = cluster.monitor.clone();

    let result = std::panic::AssertUnwindSafe(async {
        // ---- A cluster: n1 primary, n2 its standby ----
        cluster.start_member(&mut fx, 0, member_ports[0]).await;
        let n1 = cluster.start_member(&mut fx, 1, member_ports[1]).await;
        fx.wait_for(&monitor, &n1, "single", Duration::from_secs(240))
            .await;
        let n2 = cluster.start_member(&mut fx, 2, member_ports[2]).await;
        fx.wait_for(&monitor, &n1, "primary", Duration::from_secs(240))
            .await;
        fx.wait_for(&monitor, &n2, "secondary", Duration::from_secs(240))
            .await;

        let rows = Arc::new(std::sync::Mutex::new(vec![
            member_row(0, "monitor", &monitor, monitor_port),
            member_row(1, "replica", &n1, member_ports[1]),
            member_row(2, "replica", &n2, member_ports[2]),
        ]));
        let table = Arc::new(PrimaryEndpointTable::new());
        let feeder = cluster.feed(table.clone(), endpoint_port, rows);
        let _endpoint = PrimaryEndpointServer::spawn(
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            table.control_plane(),
            ForwarderSettings::default(),
        );

        // ---- The app, deployed once, writes through the endpoint ----
        let pooled = open_app_through(endpoint_port).await;
        assert_eq!(
            app_write(endpoint_port, "before").await.expect("write before"),
            member_ports[1],
            "before the switchover writes land on n1"
        );

        // ---- Planned switchover to n2 ----
        cluster.promote(&fx, &n2).await;
        let switched = Instant::now();

        // ---- The same app, same connection string, no redeploy ----
        let landed = first_write_after(&fx, &monitor, endpoint_port, switched).await;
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

/// F-ha-7 after a member change, as a multi-node test reported it: members
/// n1 (primary) and n2, add n3, remove n2, switch over to n3. An app that
/// keeps the endpoint it was deployed with writes to n3 with no redeploy,
/// while the member list it would have been deployed with (n1, n2) holds no
/// writable member any more, which is what left an app down until it was
/// redeployed.
#[tokio::test]
async fn an_app_on_the_stable_endpoint_follows_an_added_member_after_another_is_removed() {
    let Some(mut fx) = Fixture::new().await else {
        return;
    };
    let ports = free_ports(5);
    let (monitor_port, endpoint_port) = (ports[0], ports[4]);
    let member_ports = [ports[0], ports[1], ports[2], ports[3]];
    let cluster = TestCluster::new(&fx, monitor_port);
    let monitor = cluster.monitor.clone();

    let result = std::panic::AssertUnwindSafe(async {
        // ---- n1 primary, n2 its standby, the app on the endpoint ----
        cluster.start_member(&mut fx, 0, member_ports[0]).await;
        let n1 = cluster.start_member(&mut fx, 1, member_ports[1]).await;
        fx.wait_for(&monitor, &n1, "single", Duration::from_secs(240))
            .await;
        let n2 = cluster.start_member(&mut fx, 2, member_ports[2]).await;
        fx.wait_for(&monitor, &n1, "primary", Duration::from_secs(240))
            .await;
        fx.wait_for(&monitor, &n2, "secondary", Duration::from_secs(240))
            .await;

        let rows = Arc::new(std::sync::Mutex::new(vec![
            member_row(0, "monitor", &monitor, monitor_port),
            member_row(1, "replica", &n1, member_ports[1]),
            member_row(2, "replica", &n2, member_ports[2]),
        ]));
        let table = Arc::new(PrimaryEndpointTable::new());
        let feeder = cluster.feed(table.clone(), endpoint_port, rows.clone());
        let _endpoint = PrimaryEndpointServer::spawn(
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            table.control_plane(),
            ForwarderSettings::default(),
        );
        let _app = open_app_through(endpoint_port).await;
        assert_eq!(
            app_write(endpoint_port, "before")
                .await
                .expect("write before"),
            member_ports[1],
            "before the member change writes land on n1"
        );

        // ---- Add n3 ----
        let n3 = cluster.start_member(&mut fx, 3, member_ports[3]).await;
        fx.wait_for(&monitor, &n3, "secondary", Duration::from_secs(240))
            .await;
        rows.lock()
            .unwrap()
            .push(member_row(3, "replica", &n3, member_ports[3]));

        // ---- Remove n2, as remove_cluster_member does: its container,
        // then its registration with the monitor, then its row ----
        fx.docker
            .remove_container(
                &n2,
                Some(RemoveContainerOptions {
                    force: true,
                    v: true,
                    ..Default::default()
                }),
            )
            .await
            .expect("remove n2's container");
        // As production removes a member: a graceful drop, which n2 never
        // confirms with its container gone, then a forced one while the
        // monitor still lists it. n2 must end up gone from the monitor, not
        // merely assigned `dropped`.
        use temps_providers_postgres::cluster_membership::{drop_node_command, MonitorDrop};
        let listed = |state: &str| {
            state
                .lines()
                .any(|line| line.split('|').next().map(str::trim) == Some(n2.as_str()))
        };
        let (code, out) = fx
            .exec(
                &monitor,
                drop_node_command(&n2, MonitorDrop::Graceful),
                Some("postgres"),
            )
            .await;
        let mut state = fx.state(&monitor).await;
        if listed(&state) {
            let (forced_code, forced_out) = fx
                .exec(
                    &monitor,
                    drop_node_command(&n2, MonitorDrop::Force),
                    Some("postgres"),
                )
                .await;
            assert_eq!(
                forced_code, 0,
                "the forced drop of n2 failed (the graceful one exited {code}: {out}): {forced_out}"
            );
            state = fx.state(&monitor).await;
        }
        assert!(!listed(&state), "the monitor still lists n2:\n{state}");
        rows.lock().unwrap().retain(|row| row.container_name != n2);
        assert_eq!(
            app_write(endpoint_port, "between")
                .await
                .expect("write between"),
            member_ports[1],
            "with n2 gone writes still land on n1"
        );

        // ---- Switch over to n3, the member added after the app deployed ----
        fx.wait_for(&monitor, &n3, "secondary", Duration::from_secs(120))
            .await;
        cluster.promote(&fx, &n3).await;
        let switched = Instant::now();
        let landed = first_write_after(&fx, &monitor, endpoint_port, switched).await;
        assert_eq!(
            landed, member_ports[3],
            "the app's unchanged connection string reaches n3, a member it was never told about"
        );

        // The member list the app would have been deployed with instead
        // (n1, n2; POSTGRES_URL without the endpoint) has no writable member
        // left: n1 is a standby and n2 is gone.
        let stale_list = tokio_postgres::connect(
            &format!(
                "host=127.0.0.1,127.0.0.1 port={},{} user=appuser password={APP_PASSWORD} \
                 dbname=appdb connect_timeout=3 target_session_attrs=read-write",
                member_ports[1], member_ports[2]
            ),
            tokio_postgres::NoTls,
        )
        .await;
        assert!(
            stale_list.is_err(),
            "the deploy-time member list found no writable member after the change"
        );

        feeder.abort();
    })
    .catch_unwind()
    .await;
    fx.cleanup().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// The writable member among `candidates` the monitor reports and assigns,
/// if any.
fn writable_member(state: &str, candidates: &[&str]) -> Option<String> {
    state.lines().find_map(|line| {
        let cols: Vec<&str> = line.split('|').map(str::trim).collect();
        let writable = |s: &str| matches!(s, "primary" | "wait_primary" | "single");
        (cols.len() >= 7 && candidates.contains(&cols[0]) && writable(cols[5]) && writable(cols[6]))
            .then(|| cols[0].to_string())
    })
}

/// Whether a monitor `state` read lists every one of `lost` and shows
/// `survivor` at the failover's `report_lsn` step (reported or assigned),
/// where it waits for every listed member's LSN.
fn stalled_on_lost_members(state: &str, lost: &[&str], survivor: &str) -> bool {
    let rows: Vec<Vec<&str>> = state
        .lines()
        .map(|line| line.split('|').map(str::trim).collect::<Vec<_>>())
        .filter(|cols| cols.len() >= 7)
        .collect();
    let listed = |name: &str| rows.iter().any(|cols| cols[0] == name);
    let waiting = rows
        .iter()
        .any(|cols| cols[0] == survivor && (cols[5] == "report_lsn" || cols[6] == "report_lsn"));
    lost.iter().all(|name| listed(name)) && waiting
}

/// Cut `container` off the test network, as its host disappearing does: the
/// monitor and the other members stop reaching it and it stops reaching
/// them.
async fn lose_host(fx: &Fixture, container: &str) {
    fx.docker
        .disconnect_network(
            &fx.network,
            bollard::models::NetworkDisconnectRequest {
                container: container.to_string(),
                force: Some(true),
            },
        )
        .await
        .unwrap_or_else(|e| panic!("disconnect {container}: {e}"));
}

/// F-ha-11: lose the primary's host, let the cluster fail over, then lose
/// the new primary's host too. The monitor keeps both lost members, still
/// reading `primary` (assigned `demoted`/`draining`), and the last member
/// waits in `report_lsn` for their WAL positions: no primary. Once they are
/// dropped from the monitor with `--force` (a plain drop waits for a
/// confirmation a lost member never sends) it is promoted within seconds,
/// and a dropped old primary whose host returns does not accept writes.
#[tokio::test]
async fn the_last_member_is_promoted_once_lost_members_are_force_dropped() {
    use temps_providers_postgres::cluster_membership::{drop_node_command, MonitorDrop};

    let Some(mut fx) = Fixture::new().await else {
        return;
    };
    let ports = free_ports(4);
    let member_ports = [ports[0], ports[1], ports[2], ports[3]];
    let cluster = TestCluster::new(&fx, ports[0]);
    let monitor = cluster.monitor.clone();

    let result = std::panic::AssertUnwindSafe(async {
        cluster.start_member(&mut fx, 0, member_ports[0]).await;
        let n1 = cluster.start_member(&mut fx, 1, member_ports[1]).await;
        fx.wait_for(&monitor, &n1, "single", Duration::from_secs(240))
            .await;
        let n2 = cluster.start_member(&mut fx, 2, member_ports[2]).await;
        let n3 = cluster.start_member(&mut fx, 3, member_ports[3]).await;
        fx.wait_for(&monitor, &n1, "primary", Duration::from_secs(240))
            .await;
        fx.wait_for(&monitor, &n2, "secondary", Duration::from_secs(240))
            .await;
        fx.wait_for(&monitor, &n3, "secondary", Duration::from_secs(240))
            .await;

        // ---- The primary's host disappears; the cluster fails over ----
        lose_host(&fx, &n1).await;
        let started = Instant::now();
        let second = loop {
            let state = fx.state(&monitor).await;
            if let Some(name) = writable_member(&state, &[&n2, &n3]) {
                break name;
            }
            assert!(
                started.elapsed() < Duration::from_secs(180),
                "no failover after losing n1:\n{state}"
            );
            tokio::time::sleep(Duration::from_secs(2)).await;
        };
        let last = if second == n2 { n3.clone() } else { n2.clone() };
        eprintln!("failed over to {second} after {:?}", started.elapsed());

        // ---- The new primary's host disappears too ----
        // The survivor reaches the failover's `report_lsn` step and waits
        // there on the lost registrations, which never report theirs.
        lose_host(&fx, &second).await;
        let lost_at = Instant::now();
        let stuck = loop {
            let state = fx.state(&monitor).await;
            if stalled_on_lost_members(&state, &[&n1, &second], &last) {
                break state;
            }
            // Generous: the poll ends as soon as the stall shows, and a
            // loaded host can take minutes to notice two lost keepers.
            assert!(
                lost_at.elapsed() < Duration::from_secs(240),
                "{last} never reached report_lsn with {n1} and {second} still listed:\n{state}"
            );
            assert_eq!(
                writable_member(&state, &[&last]),
                None,
                "with both lost members still listed the last member is not promoted:\n{state}"
            );
            tokio::time::sleep(Duration::from_secs(2)).await;
        };
        eprintln!("{last} waits on the lost members:\n{stuck}");
        tokio::time::sleep(Duration::from_secs(30)).await;
        let still = fx.state(&monitor).await;
        assert!(
            stalled_on_lost_members(&still, &[&n1, &second], &last)
                && writable_member(&still, &[&last]).is_none(),
            "{last} stays waiting, unpromoted, while the lost members are listed:\n{still}"
        );

        // ---- Temps drops the lost members, forced ----
        for lost in [&n1, &second] {
            let (code, out) = fx
                .exec(
                    &monitor,
                    drop_node_command(lost, MonitorDrop::Force),
                    Some("postgres"),
                )
                .await;
            assert_eq!(code, 0, "force-drop {lost}: {out}");
        }
        let dropped = Instant::now();
        let promoted = loop {
            let state = fx.state(&monitor).await;
            if let Some(name) = writable_member(&state, &[&last]) {
                break (name, state);
            }
            assert!(
                dropped.elapsed() < Duration::from_secs(180),
                "{last} was not promoted after the lost members were dropped:\n{state}"
            );
            tokio::time::sleep(Duration::from_secs(2)).await;
        };
        eprintln!(
            "{} writable {:?} after the forced drops:\n{}",
            promoted.0,
            dropped.elapsed(),
            promoted.1
        );
        assert!(
            !promoted.1.contains(&n1) && !promoted.1.contains(&second),
            "the dropped members are gone from the monitor:\n{}",
            promoted.1
        );

        // ---- n1's host comes back: what does a dropped old primary do? ----
        fx.docker
            .connect_network(
                &fx.network,
                bollard::models::NetworkConnectRequest {
                    container: n1.clone(),
                    endpoint_config: None,
                },
            )
            .await
            .expect("reconnect n1");
        tokio::time::sleep(Duration::from_secs(30)).await;
        let (code, out) = fx
            .exec(
                &n1,
                vec![
                    "bash".into(),
                    "-c".into(),
                    format!(
                        "psql -h /tmp -p {} -U postgres -d postgres -Atc 'select pg_is_in_recovery()' \
                         || psql -p {} -U postgres -d postgres -Atc 'select pg_is_in_recovery()'",
                        member_ports[1], member_ports[1]
                    ),
                ],
                Some("postgres"),
            )
            .await;
        // Cut off from the monitor and its standbys, its keeper stopped
        // Postgres during the partition, so the forced drop leaves no second
        // writable primary behind when the host returns. Accepted: a standby
        // answer, or psql's own "could not connect" (exit 2) because no
        // server is running. Anything else (the exec failing, another
        // error) proves nothing about n1 and fails the test.
        let refused_connection = code == 2
            && (out.contains("No such file or directory")
                || out.contains("Connection refused")
                || out.contains("could not connect")
                || out.contains("the database system is shutting down"));
        assert!(
            out.trim() == "t" || refused_connection,
            "the dropped old primary must be a standby or not running after its host \
             returned (exit {code}): {out}"
        );
        let after = fx.state(&monitor).await;
        assert_eq!(
            writable_member(&after, &[&last]),
            Some(last.clone()),
            "the promoted member stays the primary:\n{after}"
        );
    })
    .catch_unwind()
    .await;
    fx.cleanup().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// The monitor's view of `cluster`, read with the query and parsing
/// `ExternalServiceManager::cluster_health` uses, within 30s.
async fn monitor_report(cluster: &TestCluster) -> crate::services::ClusterHealthReport {
    tokio::time::timeout(Duration::from_secs(30), read_monitor_report(cluster))
        .await
        .expect("the monitor answers within 30s")
}

async fn read_monitor_report(cluster: &TestCluster) -> crate::services::ClusterHealthReport {
    let conn_str = crate::externalsvc::postgres_cluster::monitor_connection_string(
        "127.0.0.1",
        i32::from(cluster.monitor_port),
        Some(&cluster.auth),
    );
    let client = temps_providers_postgres::query::connect_with_self_signed_tls(&conn_str)
        .await
        .expect("connect to the monitor");
    let rows = client
        .query(crate::services::MONITOR_NODES_QUERY, &[])
        .await
        .expect("read the monitor's nodes");
    let mut report = crate::services::monitor_report_from_rows(&rows);
    report.configured_standbys = rows.len().saturating_sub(1);
    report
}

/// The app's connection to the member listening on `port`, every
/// statement bounded server-side so a stalled member fails the test
/// instead of hanging it.
fn app_conn_string(port: u16) -> String {
    format!(
        "host=127.0.0.1 port={port} user=appuser password={APP_PASSWORD} dbname=appdb \
         connect_timeout=3 options='-c statement_timeout=10000'"
    )
}

/// Write a row on the member listening on `port`, as the app's user.
async fn write_on(port: u16, label: &str) -> Result<(), tokio_postgres::Error> {
    let (client, connection) =
        tokio_postgres::connect(&app_conn_string(port), tokio_postgres::NoTls).await?;
    let driver = tokio::spawn(connection);
    let written = client
        .batch_execute(&format!(
            "CREATE TABLE IF NOT EXISTS writes \
             (id serial PRIMARY KEY, label text NOT NULL, member_port text NOT NULL); \
             INSERT INTO writes (label, member_port) VALUES ('{label}', current_setting('port'))"
        ))
        .await;
    drop(client);
    let _ = driver.await;
    written
}

/// F-ha-20 end to end. The primary's PostgreSQL stops answering while its
/// postmaster stays up and its keeper keeps reporting, as a full disk left
/// it: the monitor's health check of it fails, but pg_auto_failover does
/// not fail over. Temps' verdict on the monitor's rows is to fail over to
/// the in-sync standby, and the request it makes to the monitor returns at
/// once and moves writes there, with the monitor standing the old primary
/// down: it never takes writes again.
#[tokio::test]
async fn a_primary_that_takes_no_writes_while_its_keeper_reports_is_failed_over_on_request() {
    use crate::services::{unwritable_primary_verdict, UnwritablePrimaryVerdict};

    let Some(mut fx) = Fixture::new().await else {
        return;
    };
    let ports = free_ports(3);
    let cluster = TestCluster::new(&fx, ports[0]);
    let monitor = cluster.monitor.clone();

    let result = std::panic::AssertUnwindSafe(async {
        cluster.start_member(&mut fx, 0, ports[0]).await;
        let n1 = cluster.start_member(&mut fx, 1, ports[1]).await;
        fx.wait_for(&monitor, &n1, "single", Duration::from_secs(240))
            .await;
        let n2 = cluster.start_member(&mut fx, 2, ports[2]).await;
        fx.wait_for(&monitor, &n1, "primary", Duration::from_secs(240))
            .await;
        fx.wait_for(&monitor, &n2, "secondary", Duration::from_secs(240))
            .await;
        // The app's user and database are created once the primary is up,
        // after the monitor already reports it `primary`: wait for them.
        let started = Instant::now();
        while let Err(error) = write_on(ports[1], "before").await {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "n1 did not take the app's writes within 60s: {error}"
            );
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        assert_eq!(
            unwritable_primary_verdict(&monitor_report(&cluster).await),
            UnwritablePrimaryVerdict::Writable
        );

        // ---- n1's PostgreSQL stops answering; its postmaster stays up ----
        let (code, out) = fx
            .exec(
                &n1,
                vec![
                    "bash".into(),
                    "-c".into(),
                    "kill -STOP \"$(head -1 /var/lib/postgresql/pgdata/postmaster.pid)\"".into(),
                ],
                None,
            )
            .await;
        assert_eq!(code, 0, "freeze n1's postmaster: {out}");

        let fail_over = UnwritablePrimaryVerdict::FailOver {
            primary: n1.clone(),
            standby: n2.clone(),
        };
        let started = Instant::now();
        loop {
            let report = monitor_report(&cluster).await;
            if unwritable_primary_verdict(&report) == fail_over {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(120),
                "the monitor never failed n1's check while its keeper reported: {:?}\n{}",
                report.members,
                fx.state(&monitor).await
            );
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        let protection = monitor_report(&cluster).await.protection();
        assert!(
            protection.detail.starts_with("Not accepting writes"),
            "{}",
            protection.detail
        );

        // ---- pg_auto_failover does not fail over on its own ----
        tokio::time::sleep(Duration::from_secs(45)).await;
        let report = monitor_report(&cluster).await;
        assert_eq!(
            unwritable_primary_verdict(&report),
            fail_over,
            "the monitor was expected to keep the unwritable primary: {:?}\n{}",
            report.members,
            fx.state(&monitor).await
        );

        // ---- Right before asking, the decision still holds ----
        crate::services::decision_still_holds(
            &fail_over,
            &crate::services::FormationState::of(&report),
            &monitor_report(&cluster).await,
            &|_: &str| Ok(()),
        )
        .expect("nothing changed since the decision");

        // ---- Temps' request, to the monitor; it returns at once ----
        let client = temps_providers_postgres::query::connect_with_self_signed_tls(
            &crate::externalsvc::postgres_cluster::monitor_connection_string(
                "127.0.0.1",
                i32::from(cluster.monitor_port),
                Some(&cluster.auth),
            ),
        )
        .await
        .expect("connect to the monitor");
        let accepted = tokio::time::timeout(
            Duration::from_secs(30),
            crate::externalsvc::postgres_switchover::request_promotion(&client, "default", &n2),
        )
        .await
        .expect("the monitor answers the request without waiting for the failover")
        .unwrap_or_else(|e| panic!("the monitor refused to promote {n2}: {e:?}"));
        assert!(accepted, "the monitor had nothing to do");
        drop(client);
        let started = Instant::now();
        loop {
            let state = fx.state(&monitor).await;
            if writable_member(&state, &[n2.as_str()]).is_some() {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(180),
                "{n2} did not take over within 180s:\n{state}"
            );
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        write_on(ports[2], "after").await.expect("n2 takes writes");

        // ---- The old primary answers again, and is not a writer ----
        fx.exec(
            &n1,
            vec![
                "bash".into(),
                "-c".into(),
                "kill -CONT \"$(head -1 /var/lib/postgresql/pgdata/postmaster.pid)\"".into(),
            ],
            None,
        )
        .await;
        fx.wait_for(&monitor, &n1, "secondary", Duration::from_secs(240))
            .await;
        let report = monitor_report(&cluster).await;
        assert_eq!(
            unwritable_primary_verdict(&report),
            UnwritablePrimaryVerdict::Writable
        );
        assert_eq!(
            report
                .members
                .iter()
                .filter(|m| matches!(
                    m.reported_state.as_str(),
                    "primary" | "wait_primary" | "single"
                ))
                .map(|m| m.nodename.as_str())
                .collect::<Vec<_>>(),
            vec![n2.as_str()],
            "exactly one writer"
        );
        let refused = write_on(ports[1], "old primary")
            .await
            .expect_err("the demoted primary must not take writes");
        assert_eq!(
            refused.code(),
            Some(&SqlState::READ_ONLY_SQL_TRANSACTION),
            "the demoted primary answers as a read-only standby: {refused}"
        );
        let (old, connection) =
            tokio_postgres::connect(&app_conn_string(ports[1]), tokio_postgres::NoTls)
                .await
                .expect("the demoted primary accepts connections");
        let driver = tokio::spawn(connection);
        let before: i64 = old
            .query_one("SELECT count(*) FROM writes WHERE label = 'before'", &[])
            .await
            .expect("the demoted primary answers reads")
            .get(0);
        // At least once: a retried first write may have landed twice.
        assert!(
            before >= 1,
            "the row written before the failover survived it"
        );
        drop(old);
        let _ = driver.await;
    })
    .catch_unwind()
    .await;

    fx.cleanup().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// The data members' rows as the monitor holds them, read with SQL in the
/// monitor's container: what the lost-member sweep decides on.
async fn monitor_rows(
    fx: &Fixture,
    cluster: &TestCluster,
) -> Vec<crate::services::ClusterMemberHealth> {
    let query = "SELECT nodename, nodehost, nodeport, reportedstate, goalstate, health, \
                 COALESCE(EXTRACT(EPOCH FROM now() - reporttime)::bigint, 0), \
                 candidatepriority, replicationquorum FROM pgautofailover.node";
    let (code, out) = fx
        .exec(
            &cluster.monitor,
            vec![
                "bash".into(),
                "-c".into(),
                format!(
                    "psql -h /tmp -p {port} -d pg_auto_failover -AtF'|' -c \"{query}\" \
                     2>/dev/null || psql -p {port} -d pg_auto_failover -AtF'|' -c \"{query}\"",
                    port = cluster.monitor_port
                ),
            ],
            Some("postgres"),
        )
        .await;
    assert_eq!(code, 0, "read the monitor's rows: {out}");
    out.lines()
        .filter_map(|line| {
            let cols: Vec<&str> = line.trim().split('|').collect();
            (cols.len() == 9).then(|| crate::services::ClusterMemberHealth {
                nodename: cols[0].to_string(),
                nodehost: cols[1].to_string(),
                nodeport: cols[2].parse().unwrap_or(0),
                reported_state: cols[3].to_string(),
                goal_state: cols[4].to_string(),
                health: cols[5].parse().unwrap_or(-1),
                seconds_since_report: cols[6].parse().unwrap_or(0),
                candidate_priority: cols[7].parse().unwrap_or(0),
                replication_quorum: cols[8] == "t",
                sync_state: None,
                replay_lag_ms: None,
                reported_lsn: None,
            })
        })
        .collect()
}

/// Run `sql` with psql as `postgres` on data member `member` listening on
/// `port`: its exit code and output.
async fn member_psql(fx: &Fixture, member: &str, port: u16, sql: &str) -> (i64, String) {
    fx.exec(
        member,
        vec![
            "bash".into(),
            "-c".into(),
            format!(
                "psql -h /tmp -p {port} -U postgres -d postgres -Atc \"{sql}\" 2>/dev/null \
                 || psql -p {port} -U postgres -d postgres -Atc \"{sql}\""
            ),
        ],
        Some("postgres"),
    )
    .await
}

/// F-ha-18: the primary's host is cut off long enough for the standby to be
/// promoted, while the old primary wrote WAL the new one never received.
/// The monitor then hears a writable primary, so the lost-member sweep's
/// decision, fed the monitor's real rows, drops nothing; left registered,
/// the old primary is rejoined by pg_auto_failover as a standby of the new
/// one when its host returns, its diverged change gone. A forced drop here
/// left it unable to rejoin at all.
#[tokio::test]
async fn a_partitioned_primary_left_registered_rejoins_as_a_standby_when_its_host_returns() {
    let Some(mut fx) = Fixture::new().await else {
        return;
    };
    let ports = free_ports(3);
    let cluster = TestCluster::new(&fx, ports[0]);
    let monitor = cluster.monitor.clone();

    let result = std::panic::AssertUnwindSafe(async {
        cluster.start_member(&mut fx, 0, ports[0]).await;
        let n1 = cluster.start_member(&mut fx, 1, ports[1]).await;
        fx.wait_for(&monitor, &n1, "single", Duration::from_secs(240))
            .await;
        let n2 = cluster.start_member(&mut fx, 2, ports[2]).await;
        fx.wait_for(&monitor, &n1, "primary", Duration::from_secs(240))
            .await;
        fx.wait_for(&monitor, &n2, "secondary", Duration::from_secs(240))
            .await;

        // ---- n1's host is cut off; it writes WAL n2 never receives ----
        lose_host(&fx, &n1).await;
        // The commit waits for the synchronous standby it can no longer
        // reach; the timeout cancels the wait, leaving the change committed
        // on n1 alone.
        let (_, diverged) = member_psql(
            &fx,
            &n1,
            ports[1],
            "SET statement_timeout = '5s'; CREATE TABLE diverged_after_cut (id int)",
        )
        .await;
        eprintln!("write on the cut-off primary: {diverged}");
        let cut = Instant::now();
        let promoted = loop {
            let state = fx.state(&monitor).await;
            if writable_member(&state, &[&n2]).is_some() {
                break state;
            }
            assert!(
                cut.elapsed() < Duration::from_secs(180),
                "{n2} was not promoted after {n1} was cut off:\n{state}"
            );
            tokio::time::sleep(Duration::from_secs(2)).await;
        };
        eprintln!("{n2} promoted after {:?}:\n{promoted}", cut.elapsed());

        // ---- n1's node has failed over: what the sweep decides ----
        // Past the monitor's staleness for n1's row, as a node failover is.
        tokio::time::sleep(Duration::from_secs(40)).await;
        let rows = monitor_rows(&fx, &cluster).await;
        let mut lost_old_primary = member_row(1, "replica", &n1, ports[1]);
        lost_old_primary.node_id = Some(11);
        lost_old_primary.status = crate::services::MEMBER_STATUS_UNREACHABLE.to_string();
        let mut new_primary = member_row(2, "replica", &n2, ports[2]);
        new_primary.node_id = Some(12);
        assert!(
            rows.iter().any(|row| row.nodename == n1 && row.health != 1),
            "the monitor still lists {n1}, failing its checks: {rows:?}"
        );
        assert!(
            crate::services::monitor_has_live_writer(&rows),
            "the monitor hears {n2} as a writable primary: {rows:?}"
        );
        assert!(
            crate::services::members_to_drop(
                &[lost_old_primary, new_primary],
                &std::collections::HashSet::from([11]),
                &rows,
            )
            .is_empty(),
            "with a writable primary the lost old primary is left registered: {rows:?}"
        );

        // ---- n1's host comes back: pg_auto_failover rejoins it ----
        fx.docker
            .connect_network(
                &fx.network,
                bollard::models::NetworkConnectRequest {
                    container: n1.clone(),
                    endpoint_config: None,
                },
            )
            .await
            .expect("reconnect n1");
        fx.wait_for(&monitor, &n1, "secondary", Duration::from_secs(300))
            .await;
        let after = fx.state(&monitor).await;
        assert_eq!(
            writable_member(&after, &[&n1, &n2]),
            Some(n2.clone()),
            "the promoted member stays the primary:\n{after}"
        );
        let (code, out) = member_psql(
            &fx,
            &n1,
            ports[1],
            "SELECT pg_is_in_recovery(), to_regclass('diverged_after_cut') IS NULL",
        )
        .await;
        assert_eq!(
            (code, out.trim()),
            (0, "t|t"),
            "{n1} is a standby again, without the change only it had"
        );
    })
    .catch_unwind()
    .await;
    fx.cleanup().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}
mod fence_lifted;
mod lost_writes;
mod rejoin;
mod unconfirmed_drop;
