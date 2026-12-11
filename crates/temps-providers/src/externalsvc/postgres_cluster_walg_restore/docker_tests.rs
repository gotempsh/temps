// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The in-place cluster restore against the real cluster image, a real
//! pg_auto_failover cluster (monitor and two data members, each with its own
//! named data volume) and a real S3 store (RustFS).
//!
//! Runs on the host's Docker and removes only what it created (containers,
//! volumes and a network, all named after one random prefix). Skips when
//! Docker is unavailable or an image is neither present nor pullable.
//!
//! Run: `cargo test --lib -p temps-providers --features docker-tests -- postgres_cluster_walg_restore`

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use bollard::models::{ContainerCreateBody, HostConfig, NetworkCreateRequest, PortBinding};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, CreateImageOptionsBuilder, InspectContainerOptions,
    RemoveContainerOptionsBuilder, StartContainerOptions,
};
use bollard::Docker;
use futures::{FutureExt, StreamExt};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::externalsvc::postgres_cluster::{
    ClusterAuthSecrets, PostgresClusterConfig, DEFAULT_CLUSTER_IMAGE,
};
use crate::externalsvc::postgres_cluster_walg_backup::{
    cluster_walg_base_backup, ClusterWalgBaseBackup,
};
use crate::externalsvc::postgres_walg_backup::{run_walg_exec, walg_prefix, PostgresLogin};
use crate::externalsvc::ServiceResourceLimits;
use crate::externalsvc::{ClusterMemberSpec, PostgresClusterService, S3Credentials};

const RUSTFS_IMAGE: &str = "rustfs/rustfs:1.0.0";
const S3_KEY: &str = "rustfsadmin";
const BUCKET: &str = "backups";
const APP_USER: &str = "appuser";
const APP_PASSWORD: &str = "AppUserSecret123";
const APP_DB: &str = "appdb";
const MONITOR_PORT: u16 = 6100;
const MONITOR_PGDATA: &str = "/var/lib/postgresql/monitor";
const ROWS: i64 = 1000;
/// How long one read of the monitor may take before the test gives up on it.
const MONITOR_READ_TIMEOUT: Duration = Duration::from_secs(20);

/// Everything one test created, removed by [`Fixture::remove`].
struct Fixture {
    docker: Docker,
    prefix: String,
    network: String,
    containers: Mutex<Vec<String>>,
    volumes: Mutex<Vec<String>>,
}

async fn have_image(docker: &Docker, image: &str) -> bool {
    if docker.inspect_image(image).await.is_ok() {
        return true;
    }
    let mut pull = docker.create_image(
        Some(CreateImageOptionsBuilder::new().from_image(image).build()),
        None,
        None,
    );
    while let Some(item) = pull.next().await {
        if let Err(error) = item {
            eprintln!("could not pull {image}, skipping: {error}");
            return false;
        }
    }
    true
}

async fn fixture() -> Option<Fixture> {
    let docker = Docker::connect_with_local_defaults().ok()?;
    if docker.ping().await.is_err() {
        eprintln!("Docker unavailable, skipping");
        return None;
    }
    if !have_image(&docker, DEFAULT_CLUSTER_IMAGE).await || !have_image(&docker, RUSTFS_IMAGE).await
    {
        return None;
    }
    let prefix = format!("hr{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
    let network = format!("temps-test-{prefix}-net");
    // Docker answered and the images are here: from now on a failure is the
    // test's, not a missing prerequisite to skip.
    if let Err(error) = docker
        .create_network(NetworkCreateRequest {
            name: network.clone(),
            ..Default::default()
        })
        .await
    {
        panic!("could not create the fixture network '{network}': {error}");
    }
    Some(Fixture {
        docker,
        prefix,
        network,
        containers: Mutex::new(Vec::new()),
        volumes: Mutex::new(Vec::new()),
    })
}

impl Fixture {
    async fn finish(&self, body: impl std::future::Future<Output = Result<(), String>>) {
        let outcome = std::panic::AssertUnwindSafe(body).catch_unwind().await;
        self.remove().await;
        match outcome {
            Ok(Ok(())) => {}
            Ok(Err(error)) => panic!("{error}"),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    fn list(list: &Mutex<Vec<String>>) -> Vec<String> {
        list.lock()
            .map(|names| names.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }

    fn track(list: &Mutex<Vec<String>>, name: &str) {
        let mut names = list.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    }

    async fn remove_container(&self, name: &str) {
        let _ = self
            .docker
            .remove_container(
                name,
                Some(
                    RemoveContainerOptionsBuilder::new()
                        .force(true)
                        .v(true)
                        .build(),
                ),
            )
            .await;
    }

    async fn remove(&self) {
        for name in Self::list(&self.containers) {
            self.remove_container(&name).await;
        }
        for volume in Self::list(&self.volumes) {
            let _ = self
                .docker
                .remove_volume(
                    &volume,
                    None::<bollard::query_parameters::RemoveVolumeOptions>,
                )
                .await;
        }
        let _ = self.docker.remove_network(&self.network).await;
    }

    async fn start(&self, name: &str, body: ContainerCreateBody) -> Result<(), String> {
        self.docker
            .create_container(
                Some(CreateContainerOptionsBuilder::new().name(name).build()),
                ContainerCreateBody {
                    hostname: Some(name.to_string()),
                    host_config: Some(HostConfig {
                        network_mode: Some(self.network.clone()),
                        ..body.host_config.clone().unwrap_or_default()
                    }),
                    ..body
                },
            )
            .await
            .map_err(|error| format!("create {name}: {error}"))?;
        Self::track(&self.containers, name);
        self.docker
            .start_container(name, None::<StartContainerOptions>)
            .await
            .map_err(|error| format!("start {name}: {error}"))
    }

    /// Whether `volume` exists. Only Docker's 404 proves it is gone; any
    /// other inspection error fails the test rather than passing as removed.
    async fn volume_exists(&self, volume: &str) -> bool {
        match self.docker.inspect_volume(volume).await {
            Ok(_) => true,
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => false,
            Err(error) => panic!("could not inspect volume '{volume}': {error}"),
        }
    }
}

/// RustFS with the backups bucket; returns its name on the test network.
/// Published on a random loopback port only to create the bucket.
async fn start_store(fixture: &Fixture) -> Result<String, String> {
    let name = format!("temps-test-{}-s3", fixture.prefix);
    fixture
        .start(
            &name,
            ContainerCreateBody {
                image: Some(RUSTFS_IMAGE.to_string()),
                env: Some(vec![
                    format!("RUSTFS_ACCESS_KEY={S3_KEY}"),
                    format!("RUSTFS_SECRET_KEY={S3_KEY}"),
                ]),
                host_config: Some(HostConfig {
                    port_bindings: Some(HashMap::from([(
                        "9000/tcp".to_string(),
                        Some(vec![PortBinding {
                            host_ip: Some("127.0.0.1".to_string()),
                            host_port: Some(String::new()),
                        }]),
                    )])),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await?;
    let port: u16 = fixture
        .docker
        .inspect_container(&name, None::<InspectContainerOptions>)
        .await
        .map_err(|error| error.to_string())?
        .network_settings
        .and_then(|settings| settings.ports)
        .and_then(|ports| ports.get("9000/tcp").cloned().flatten())
        .and_then(|bindings| bindings.first().and_then(|b| b.host_port.clone()))
        .and_then(|port| port.parse().ok())
        .ok_or("RustFS has no published port")?;
    let client = aws_sdk_s3::Client::from_conf(
        aws_sdk_s3::Config::builder()
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
            .region(aws_sdk_s3::config::Region::new("us-east-1"))
            .endpoint_url(format!("http://127.0.0.1:{port}"))
            .credentials_provider(aws_sdk_s3::config::Credentials::new(
                S3_KEY,
                S3_KEY,
                None,
                None,
                "cluster-restore-test",
            ))
            .force_path_style(true)
            .build(),
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match client.create_bucket().bucket(BUCKET).send().await {
            Ok(_) => return Ok(name),
            Err(error) if Instant::now() > deadline => {
                return Err(format!("RustFS never accepted the bucket: {error:?}"))
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
}

fn credentials(store: &str) -> S3Credentials {
    S3Credentials {
        access_key_id: S3_KEY.to_string(),
        secret_key: S3_KEY.to_string(),
        session_token: None,
        region: "us-east-1".to_string(),
        endpoint: Some(format!("http://{store}:9000")),
        bucket_name: BUCKET.to_string(),
        bucket_path: "base".to_string(),
        force_path_style: true,
    }
}

/// A pg_auto_failover cluster of the test: monitor (ordinal 0) and data
/// members 1 and 2, built exactly as Temps builds them.
struct Cluster {
    svc: PostgresClusterService,
    name: String,
    auth: ClusterAuthSecrets,
    config: PostgresClusterConfig,
}

impl Cluster {
    fn new(fixture: &Fixture) -> Self {
        let name = fixture.prefix.clone();
        Self {
            svc: PostgresClusterService::new(name.clone()),
            name,
            auth: ClusterAuthSecrets::generate(),
            config: PostgresClusterConfig {
                database: APP_DB.to_string(),
                username: APP_USER.to_string(),
                password: Some(APP_PASSWORD.to_string()),
                max_connections: 100,
                replicas: 1,
                docker_image: None,
                ssl_mode: "prefer".to_string(),
            },
        }
    }

    fn port(ordinal: i32) -> u16 {
        MONITOR_PORT + ordinal as u16
    }

    fn spec(ordinal: i32, hostname: Option<String>) -> ClusterMemberSpec {
        ClusterMemberSpec {
            role: if ordinal == 0 { "monitor" } else { "replica" }.to_string(),
            node_id: None,
            ordinal,
            hostname,
        }
    }

    fn params(
        &self,
        ordinal: i32,
        hostname: Option<String>,
    ) -> crate::externalsvc::postgres_cluster::ClusterMemberCreateParams {
        self.svc.build_member_params(
            &Self::spec(ordinal, hostname),
            &self.config,
            &format!("postgres-{}-monitor", self.name),
            MONITOR_PORT,
            Self::port(ordinal),
            ServiceResourceLimits::default(),
            &self.auth,
        )
    }

    fn container(&self, ordinal: i32) -> String {
        self.params(ordinal, None).container_name
    }

    fn volume(&self, ordinal: i32) -> String {
        format!("{}_data", self.container(ordinal))
    }

    /// Start member `ordinal` on its named data volume.
    async fn start(&self, fixture: &Fixture, ordinal: i32) -> Result<String, String> {
        let name = self.container(ordinal);
        let params = self.params(ordinal, Some(name.clone()));
        Fixture::track(&fixture.volumes, &self.volume(ordinal));
        fixture
            .start(
                &name,
                ContainerCreateBody {
                    image: Some(params.image.clone()),
                    cmd: params.command.clone(),
                    env: Some(
                        params
                            .environment
                            .iter()
                            .map(|(k, v)| format!("{k}={v}"))
                            .collect(),
                    ),
                    host_config: Some(HostConfig {
                        binds: Some(vec![format!(
                            "{}:{}",
                            self.volume(ordinal),
                            params.volume_path
                        )]),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await?;
        Ok(name)
    }

    /// Remove every member's container and data volume: the restore's
    /// teardown.
    async fn tear_down(&self, fixture: &Fixture) {
        for ordinal in 0..3 {
            fixture.remove_container(&self.container(ordinal)).await;
            let _ = fixture
                .docker
                .remove_volume(
                    &self.volume(ordinal),
                    None::<bollard::query_parameters::RemoveVolumeOptions>,
                )
                .await;
        }
    }

    /// `(node name, reported state, assigned state)` per data node, from
    /// the monitor.
    async fn states(&self, fixture: &Fixture) -> Vec<(String, String, String)> {
        self.states_within(fixture, MONITOR_READ_TIMEOUT).await
    }

    /// [`Self::states`], given up after `timeout` (an exec stream Docker
    /// keeps open would otherwise hold the test past its deadline): no
    /// states, as for an unreadable monitor.
    async fn states_within(
        &self,
        fixture: &Fixture,
        timeout: Duration,
    ) -> Vec<(String, String, String)> {
        let output = tokio::time::timeout(
            timeout,
            run_walg_exec(
                &fixture.docker,
                &self.container(0),
                &format!("gosu postgres pg_autoctl show state --pgdata {MONITOR_PGDATA}"),
                &[],
                &CancellationToken::new(),
            ),
        )
        .await;
        let Ok(Ok(output)) = output else {
            return Vec::new();
        };
        output
            .stdout
            .lines()
            .filter_map(|line| {
                let cols: Vec<&str> = line.split('|').map(str::trim).collect();
                (cols.len() >= 7 && cols[0].starts_with("postgres-")).then(|| {
                    (
                        cols[0].to_string(),
                        cols[5].to_string(),
                        cols[6].to_string(),
                    )
                })
            })
            .collect()
    }

    /// The node the monitor reports and assigns a writable state.
    async fn primary(&self, fixture: &Fixture) -> Option<String> {
        let writable = ["single", "wait_primary", "primary"];
        self.states(fixture)
            .await
            .into_iter()
            .find(|(_, reported, assigned)| {
                writable.contains(&reported.as_str()) && reported == assigned
            })
            .map(|(name, _, _)| name)
    }

    async fn wait_for_primary(
        &self,
        fixture: &Fixture,
        timeout: Duration,
    ) -> Result<String, String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(primary) = self.primary(fixture).await {
                return Ok(primary);
            }
            if Instant::now() > deadline {
                return Err(format!(
                    "no primary within {timeout:?}: {:?}",
                    self.states(fixture).await
                ));
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    /// The monitor's event log, for failure messages.
    async fn events(&self, fixture: &Fixture) -> String {
        match tokio::time::timeout(
            MONITOR_READ_TIMEOUT,
            run_walg_exec(
                &fixture.docker,
                &self.container(0),
                &format!(
                    "gosu postgres pg_autoctl show events --count 20 --pgdata {MONITOR_PGDATA}"
                ),
                &[],
                &CancellationToken::new(),
            ),
        )
        .await
        {
            Ok(Ok(output)) => output.stdout,
            Ok(Err(error)) => format!("events unreadable: {error}"),
            Err(_) => format!("events unreadable: no answer within {MONITOR_READ_TIMEOUT:?}"),
        }
    }

    /// Wait until `seed` reports, and is assigned, `primary`: the state of a
    /// primary with a standby in its quorum. Fail on any read on the way
    /// where `seed` is not the sole node reporting a writable state: the
    /// cluster must never be without its restored writer.
    ///
    /// The steps the monitor's event log shows once a standby catches up:
    /// it assigns the standby `secondary`; the standby reports it; only
    /// then does the monitor assign the seed `primary`, and the seed
    /// reports it on its next keeper pass. Until that report the seed
    /// reports `wait_primary`, first with goal `wait_primary`, then with
    /// goal `primary`. Either way it is the writer, not a gap. Returns the
    /// reads that were not settled yet.
    async fn wait_for_settled_primary(
        &self,
        fixture: &Fixture,
        seed: &str,
        timeout: Duration,
    ) -> Result<Vec<Vec<(String, String, String)>>, String> {
        let writable = ["single", "wait_primary", "primary"];
        let deadline = Instant::now() + timeout;
        let mut unsettled = Vec::new();
        loop {
            // Each read is bounded by what is left of `timeout`.
            let left = deadline
                .saturating_duration_since(Instant::now())
                .clamp(Duration::from_secs(1), MONITOR_READ_TIMEOUT);
            let states = self.states_within(fixture, left).await;
            // An unreadable monitor says nothing about the data nodes.
            if !states.is_empty() {
                let writers: Vec<&str> = states
                    .iter()
                    .filter(|(_, reported, _)| writable.contains(&reported.as_str()))
                    .map(|(name, _, _)| name.as_str())
                    .collect();
                if writers != [seed] {
                    return Err(format!(
                        "'{seed}' is not the sole node reporting a writable state: \
                         {states:?}\n{}",
                        self.events(fixture).await
                    ));
                }
                if states.iter().any(|(name, reported, assigned)| {
                    name == seed && reported == "primary" && assigned == "primary"
                }) {
                    return Ok(unsettled);
                }
                unsettled.push(states);
            }
            if Instant::now() > deadline {
                return Err(format!(
                    "'{seed}' did not settle as primary within {timeout:?}: {unsettled:?}\n{}",
                    self.events(fixture).await
                ));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    async fn wait_for_state(
        &self,
        fixture: &Fixture,
        node: &str,
        state: &str,
        timeout: Duration,
    ) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        loop {
            let states = self.states(fixture).await;
            if states.iter().any(|(name, reported, assigned)| {
                name == node && reported == state && assigned == state
            }) {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(format!(
                    "{node} did not reach {state} within {timeout:?}: {states:?}"
                ));
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    /// Run `sql` as the app user on data member `container`.
    async fn sql(&self, fixture: &Fixture, container: &str, sql: &str) -> Result<String, String> {
        let output = run_walg_exec(
            &fixture.docker,
            container,
            &format!(
                "psql -X -At -h 127.0.0.1 -p \"$NODE_PORT\" -U {APP_USER} -d {APP_DB} -c \"$Q\""
            ),
            &[format!("Q={sql}"), format!("PGPASSWORD={APP_PASSWORD}")],
            &CancellationToken::new(),
        )
        .await
        .map_err(|error| error.to_string())?;
        if output.exit_code != 0 {
            return Err(format!("{sql}: {}{}", output.stdout, output.stderr));
        }
        Ok(output.stdout.trim().to_string())
    }

    async fn sql_eventually(
        &self,
        fixture: &Fixture,
        container: &str,
        sql: &str,
    ) -> Result<String, String> {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            match self.sql(fixture, container, sql).await {
                Ok(out) => return Ok(out),
                Err(error) if Instant::now() > deadline => return Err(error),
                Err(_) => tokio::time::sleep(Duration::from_secs(2)).await,
            }
        }
    }
}

/// A running cluster with [`ROWS`] rows, backed up with Temps' cluster
/// backup, then damaged (rows deleted). Returns the staging request.
async fn backed_up_cluster(
    fixture: &Fixture,
    cluster: &Cluster,
) -> Result<ClusterRestoreStage, String> {
    let store = start_store(fixture).await?;
    cluster.start(fixture, 0).await?;
    cluster.start(fixture, 1).await?;
    let primary = cluster
        .wait_for_primary(fixture, Duration::from_secs(180))
        .await?;
    cluster.start(fixture, 2).await?;
    let standby = if primary == cluster.container(1) {
        cluster.container(2)
    } else {
        cluster.container(1)
    };
    cluster
        .wait_for_state(fixture, &standby, "secondary", Duration::from_secs(240))
        .await?;
    cluster
        .sql_eventually(
            fixture,
            &primary,
            &format!("CREATE TABLE restored (i int); INSERT INTO restored SELECT generate_series(1, {ROWS})"),
        )
        .await?;

    let s3 = credentials(&store);
    let primary_ordinal = if primary == cluster.container(1) {
        1
    } else {
        2
    };
    cluster_walg_base_backup(
        &fixture.docker,
        ClusterWalgBaseBackup {
            service_id: 9,
            service: cluster.name.clone(),
            container_name: primary.clone(),
            pg_port: i32::from(Cluster::port(primary_ordinal)),
            login: PostgresLogin {
                username: APP_USER.to_string(),
                password: APP_PASSWORD.to_string(),
                database: APP_DB.to_string(),
            },
            s3: s3.clone(),
            backup_uuid: uuid::Uuid::new_v4().to_string(),
        },
        &CancellationToken::new(),
    )
    .await
    .map_err(|error| format!("the cluster backup failed: {error}"))?;
    // The damage the restore is meant to undo.
    cluster
        .sql(fixture, &primary, "DELETE FROM restored WHERE i > 100")
        .await?;

    let staging = format!("temps-test-{}-staging", fixture.prefix);
    Fixture::track(&fixture.volumes, &staging);
    Ok(ClusterRestoreStage {
        service_id: 9,
        service: cluster.name.clone(),
        volume: staging,
        image: DEFAULT_CLUSTER_IMAGE.to_string(),
        walg_env: vec![
            format!(
                "WALG_S3_PREFIX={}",
                walg_prefix(BUCKET, "base", &cluster.name)
            ),
            format!("AWS_ACCESS_KEY_ID={S3_KEY}"),
            format!("AWS_SECRET_ACCESS_KEY={S3_KEY}"),
            "AWS_REGION=us-east-1".to_string(),
            format!("AWS_ENDPOINT=http://{store}:9000"),
            "AWS_S3_FORCE_PATH_STYLE=true".to_string(),
        ],
        fetch: StageFetch::Latest,
        labels: HashMap::new(),
        volume_labels: HashMap::new(),
        network_mode: Some(fixture.network.clone()),
        deadline: Duration::from_secs(600),
    })
}

/// Stage the backup, tear the cluster down and seed member 2's volume, as
/// the restore does up to its rebuild.
async fn staged_and_seeded(
    fixture: &Fixture,
    cluster: &Cluster,
    stage: &ClusterRestoreStage,
) -> Result<StagedClusterBackup, String> {
    let staged = stage_cluster_backup(&fixture.docker, stage, &|| false)
        .await
        .map_err(|error| format!("staging failed: {error}"))?;
    assert!(staged.databases.iter().any(|db| db == APP_DB), "{staged:?}");
    cluster.tear_down(fixture).await;
    seed_member_volume(
        &fixture.docker,
        9,
        &cluster.name,
        &staged,
        &cluster.volume(2),
        DEFAULT_CLUSTER_IMAGE,
        &HashMap::new(),
        Duration::from_secs(600),
    )
    .await
    .map_err(|error| format!("seeding failed: {error}"))?;
    Ok(staged)
}

/// The reported failure, reproduced: the rebuild created the data members
/// back to back, an empty one registered with the monitor first and
/// initialised a new database, and the member holding the backup was
/// refused. The primary then runs on another system identifier, which is
/// what the restore's verification now checks before reporting success.
#[tokio::test]
async fn an_empty_member_that_registers_first_takes_over_the_restored_cluster() {
    let Some(fixture) = fixture().await else {
        return;
    };
    let body = async {
        let cluster = Cluster::new(&fixture);
        let stage = backed_up_cluster(&fixture, &cluster).await?;
        let staged = staged_and_seeded(&fixture, &cluster, &stage).await?;

        // The old order: monitor, then member 1 (empty) ahead of member 2
        // (seeded), without waiting for the seeded one.
        cluster.start(&fixture, 0).await?;
        cluster.start(&fixture, 1).await?;
        let primary = cluster
            .wait_for_primary(&fixture, Duration::from_secs(180))
            .await?;
        cluster.start(&fixture, 2).await?;
        tokio::time::sleep(Duration::from_secs(20)).await;

        assert_eq!(
            primary,
            cluster.container(1),
            "the empty member registered first"
        );
        let served = member_system_identifier(&fixture.docker, 9, &cluster.name, &primary)
            .await
            .map_err(|error| error.to_string())?;
        assert_ne!(
            served, staged.system_identifier,
            "the empty member must have initialised a new system"
        );
        let table = cluster
            .sql_eventually(
                &fixture,
                &primary,
                "SELECT count(*) FROM pg_class WHERE relname = 'restored'",
            )
            .await?;
        assert_eq!(table, "0", "the primary does not serve the restored data");
        Ok(())
    };
    fixture.finish(body).await;
}

/// The fix: the seeded member is registered first, and the other data
/// member is created only once the monitor reports the seeded one primary
/// with the staged system identifier. Every backed-up row is back, the
/// deletion after the backup is undone, and the other member joins as its
/// standby.
#[tokio::test]
async fn the_seeded_member_registered_first_serves_the_restored_backup() {
    let Some(fixture) = fixture().await else {
        return;
    };
    let body = async {
        let cluster = Cluster::new(&fixture);
        let stage = backed_up_cluster(&fixture, &cluster).await?;
        let staged = staged_and_seeded(&fixture, &cluster, &stage).await?;
        assert!(
            !fixture.volume_exists(&cluster.volume(1)).await,
            "teardown removed member 1's volume"
        );

        let seed = cluster.container(2);
        cluster.start(&fixture, 0).await?;
        cluster.start(&fixture, 2).await?;
        let primary = cluster
            .wait_for_primary(&fixture, Duration::from_secs(180))
            .await?;
        assert_eq!(primary, seed, "{:?}", cluster.states(&fixture).await);
        let served = member_system_identifier(&fixture.docker, 9, &cluster.name, &seed)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(served, staged.system_identifier);

        cluster.start(&fixture, 1).await?;
        cluster
            .wait_for_state(
                &fixture,
                &cluster.container(1),
                "secondary",
                Duration::from_secs(240),
            )
            .await?;
        // Not a single read: member 1 reports `secondary` before the seed
        // is even assigned `primary` (see `wait_for_settled_primary`), and
        // a read in between, with the seed at `wait_primary` and goal
        // `primary`, saw no settled primary (a flaky failure in CI). Every
        // read must still show the seed as the sole writer.
        let unsettled = cluster
            .wait_for_settled_primary(&fixture, &seed, Duration::from_secs(60))
            .await?;
        eprintln!(
            "seed settled as primary after {} unsettled reads: {unsettled:?}\n{}",
            unsettled.len(),
            cluster.events(&fixture).await
        );
        assert_eq!(
            cluster
                .sql_eventually(&fixture, &seed, "SELECT count(*) FROM restored")
                .await?,
            ROWS.to_string(),
            "every backed-up row is served, the later deletion undone"
        );
        let standby =
            member_system_identifier(&fixture.docker, 9, &cluster.name, &cluster.container(1))
                .await
                .map_err(|error| error.to_string())?;
        assert_eq!(
            standby, staged.system_identifier,
            "the standby was cloned from the restored primary"
        );
        // A write on the restored primary is acknowledged: nothing waits for
        // a synchronous standby the backup named.
        cluster
            .sql(&fixture, &seed, "INSERT INTO restored VALUES (0)")
            .await?;
        Ok(())
    };
    fixture.finish(body).await;
}

/// A bare base backup with no WAL (what cluster backups were before they
/// carried their WAL) cannot be started: staging fails at `recover`, names
/// it, and removes its scratch volume. Nothing of a cluster would have been
/// touched. A cancelled staging stops its helper and removes its volume too.
#[tokio::test]
async fn a_backup_that_cannot_start_fails_staging_and_leaves_nothing() {
    let Some(fixture) = fixture().await else {
        return;
    };
    let body = async {
        let store = start_store(&fixture).await?;
        let member = format!("temps-test-{}-plain", fixture.prefix);
        let prefix = walg_prefix(BUCKET, "base", "plain");
        let walg_env = vec![
            format!("WALG_S3_PREFIX={prefix}"),
            format!("AWS_ACCESS_KEY_ID={S3_KEY}"),
            format!("AWS_SECRET_ACCESS_KEY={S3_KEY}"),
            "AWS_REGION=us-east-1".to_string(),
            format!("AWS_ENDPOINT=http://{store}:9000"),
            "AWS_S3_FORCE_PATH_STYLE=true".to_string(),
        ];
        fixture
            .start(
                &member,
                ContainerCreateBody {
                    image: Some(DEFAULT_CLUSTER_IMAGE.to_string()),
                    user: Some("postgres".to_string()),
                    env: Some(walg_env.clone()),
                    entrypoint: Some(vec!["sh".to_string(), "-c".to_string()]),
                    cmd: Some(vec![format!(
                        "B=$(ls -d /usr/lib/postgresql/*/bin | sort -V | tail -n 1); \
                         $B/initdb -D {CLUSTER_PGDATA} -U postgres --auth=trust >/dev/null && \
                         exec $B/postgres -D {CLUSTER_PGDATA} -c listen_addresses=localhost \
                         -c archive_mode=off -c wal_level=replica"
                    )]),
                    ..Default::default()
                },
            )
            .await?;
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let out = run_walg_exec(
                &fixture.docker,
                &member,
                &format!("PGHOST=localhost PGUSER=postgres wal-g backup-push {CLUSTER_PGDATA}"),
                &[],
                &CancellationToken::new(),
            )
            .await
            .map_err(|error| error.to_string())?;
            if out.exit_code == 0 {
                break;
            }
            if Instant::now() > deadline {
                return Err(format!("bare backup-push failed: {}", out.stderr));
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }

        let volume = format!("temps-test-{}-staging", fixture.prefix);
        Fixture::track(&fixture.volumes, &volume);
        let stage = ClusterRestoreStage {
            service_id: 9,
            service: "plain".to_string(),
            volume: volume.clone(),
            image: DEFAULT_CLUSTER_IMAGE.to_string(),
            walg_env,
            fetch: StageFetch::Latest,
            labels: HashMap::new(),
            volume_labels: HashMap::new(),
            network_mode: Some(fixture.network.clone()),
            deadline: Duration::from_secs(300),
        };
        let error = stage_cluster_backup(&fixture.docker, &stage, &|| false)
            .await
            .err()
            .ok_or("a backup without its WAL was staged")?;
        assert!(
            matches!(error, ClusterRestoreNodeError::StepFailed { ref step, .. } if step == "recover"),
            "{error}"
        );
        assert!(
            !fixture.volume_exists(&volume).await,
            "the failed stage left its volume"
        );

        let cancelled = stage_cluster_backup(&fixture.docker, &stage, &|| true)
            .await
            .err()
            .ok_or("a cancelled stage succeeded")?;
        assert!(
            matches!(cancelled, ClusterRestoreNodeError::Cancelled { .. }),
            "{cancelled}"
        );
        assert!(
            !fixture.volume_exists(&volume).await,
            "the cancelled stage left its volume"
        );
        Ok(())
    };
    fixture.finish(body).await;
}
