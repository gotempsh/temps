// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! F-ha-21's rejoin end to end: an old primary whose data directory holds
//! what a WAL-G run as root left there (`pg_wal/walg_data/
//! walg_archive_status`, owned by root) must rejoin as a standby after a
//! failover with no manual step, and must never lose its data directory on
//! the way. pg_auto_failover rejoins it with `pg_rewind`, else with a full
//! copy that removes the data directory before moving the copy in; both
//! stopped part way on the root-owned entries, and the member was left with
//! a gutted data directory that every later attempt failed on.

use bollard::query_parameters::LogsOptionsBuilder;
use futures::StreamExt;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::externalsvc::postgres_cluster_walg_backup::CLUSTER_PGDATA;
use crate::externalsvc::postgres_role_reconciler::{
    guard_writes, query_monitor, GuardMemory, MemberFence, MonitorNode, SwitchoverEpoch,
};
use crate::externalsvc::postgres_switchover::command::{CommandError, MemberScriptError};
use crate::externalsvc::postgres_switchover::fence::{FenceReport, RestoreOutcome};
use crate::externalsvc::postgres_walg_backup::repair_pgdata_ownership;

/// The role reconciler's write guard with Temps' own ownership repair of a
/// member stuck rejoining. Fencing is not what this test is about.
struct RepairingFence {
    docker: Arc<Docker>,
}

#[async_trait::async_trait]
impl MemberFence for RepairingFence {
    async fn fence(
        &self,
        _service_id: i32,
        _node: &MonitorNode,
    ) -> Result<FenceReport, MemberScriptError> {
        Ok(FenceReport::InRecovery)
    }

    async fn restore_if_fenced(
        &self,
        _service_id: i32,
        _node: &MonitorNode,
        _seen: SwitchoverEpoch,
    ) -> Result<Option<RestoreOutcome>, MemberScriptError> {
        Ok(Some(RestoreOutcome::AlreadyWritable))
    }

    async fn still_demoting(
        &self,
        _service_id: i32,
        _nodename: &str,
    ) -> Result<bool, MemberScriptError> {
        Ok(true)
    }

    async fn repair_rejoin(
        &self,
        _service_id: i32,
        node: &MonitorNode,
    ) -> Result<u64, MemberScriptError> {
        // Members register under their container names.
        repair_pgdata_ownership(
            &self.docker,
            &node.nodename,
            Some(CLUSTER_PGDATA),
            &CancellationToken::new(),
        )
        .await
        .map_err(|error| MemberScriptError::Command {
            what: "the data directory's ownership repair".to_string(),
            member: node.nodename.clone(),
            source: CommandError::OutcomeUnknown {
                command: "the ownership repair".to_string(),
                reason: error.to_string(),
            },
        })
    }

    fn switchover_epoch(&self, _service_id: i32) -> SwitchoverEpoch {
        SwitchoverEpoch::default()
    }

    fn still_fenced(&self, _service_id: i32, _nodenames: &[&str]) {}
}

/// The last `lines` lines `container` wrote, stdout and stderr.
async fn container_log(docker: &Docker, container: &str, lines: usize) -> String {
    let options = LogsOptionsBuilder::default()
        .stdout(true)
        .stderr(true)
        .tail(&lines.to_string())
        .build();
    let mut stream = docker.logs(container, Some(options));
    let mut text = String::new();
    while let Some(Ok(chunk)) = stream.next().await {
        text.push_str(&chunk.to_string());
    }
    text
}

/// A row count on the member listening on `port`, as the app's user.
async fn count_on(port: u16, label: &str) -> Result<i64, tokio_postgres::Error> {
    let (client, connection) = tokio_postgres::connect(
        &format!(
            "host=127.0.0.1 port={port} user=appuser password={APP_PASSWORD} dbname=appdb \
             connect_timeout=3"
        ),
        tokio_postgres::NoTls,
    )
    .await?;
    let driver = tokio::spawn(connection);
    let count = client
        .query_one("SELECT count(*) FROM writes WHERE label = $1", &[&label])
        .await
        .map(|row| row.get::<_, i64>(0));
    drop(client);
    let _ = driver.await;
    count
}

#[tokio::test]
async fn an_old_primary_walg_left_root_owned_files_in_rejoins_as_a_standby_without_losing_its_data_directory(
) {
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
        let started = Instant::now();
        while let Err(error) = write_on(ports[1], "before").await {
            assert!(
                started.elapsed() < Duration::from_secs(120),
                "the primary never took a write: {error}"
            );
            tokio::time::sleep(Duration::from_secs(1)).await;
        }

        // ---- what a WAL-G run as root left in the primary's data ----
        let status_dir = format!("{CLUSTER_PGDATA}/pg_wal/walg_data/walg_archive_status");
        let (code, out) = fx
            .exec(
                &n1,
                vec![
                    "sh".into(),
                    "-c".into(),
                    format!(
                        "mkdir -p {status_dir} && touch {status_dir}/000000010000000000000001.done"
                    ),
                ],
                Some("root"),
            )
            .await;
        assert_eq!(code, 0, "{out}");

        // ---- a failover to the standby ----
        let client = temps_providers_postgres::query::connect_with_self_signed_tls(
            &crate::externalsvc::postgres_cluster::monitor_connection_string(
                "127.0.0.1",
                i32::from(cluster.monitor_port),
                Some(&cluster.auth),
            ),
        )
        .await
        .expect("connect to the monitor");
        let accepted =
            crate::externalsvc::postgres_switchover::request_promotion(&client, "default", &n2)
                .await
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
        let started = Instant::now();
        while let Err(error) = write_on(ports[2], "after").await {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "the new primary never took a write: {error}"
            );
            tokio::time::sleep(Duration::from_secs(1)).await;
        }

        let nodes = || async {
            query_monitor(
                7,
                "127.0.0.1",
                i32::from(cluster.monitor_port),
                Some(&cluster.auth),
            )
            .await
            .expect("read the monitor")
        };

        // ---- before Temps repairs anything: n1 keeps its data ----
        let started = Instant::now();
        loop {
            if nodes()
                .await
                .iter()
                .any(|n| n.nodename == n1 && n.goal_state == "catchingup")
            {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(120),
                "the monitor never asked {n1} to rejoin:\n{}",
                fx.state(&monitor).await
            );
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        // Several rewind and copy attempts.
        tokio::time::sleep(Duration::from_secs(30)).await;
        let (intact, listing) = fx
            .exec(
                &n1,
                vec![
                    "sh".into(),
                    "-c".into(),
                    format!(
                        "test -f {d}/PG_VERSION && test -f {d}/global/pg_control && \
                         test -d {d}/base || {{ ls -la {d}; exit 1; }}",
                        d = CLUSTER_PGDATA
                    ),
                ],
                Some("root"),
            )
            .await;
        assert_eq!(
            intact,
            0,
            "{n1}'s data directory was removed part way while it could not be replaced:\n\
             {listing}\n{}",
            container_log(&fx.docker, &n1, 80).await
        );
        let log = container_log(&fx.docker, &n1, 400).await;
        assert!(
            log.contains("temps: refusing to let pg_autoctl replace")
                || log.contains("temps: not rewinding"),
            "pg_autoctl's rejoin was not stopped by Temps' wrappers:\n{log}"
        );

        // ---- the reconciler's guard repairs it: n1 rejoins on its own ----
        let fence = RepairingFence {
            docker: fx.docker.clone(),
        };
        let memory = std::sync::Mutex::new(GuardMemory::default());
        let started = Instant::now();
        loop {
            let current = nodes().await;
            if current
                .iter()
                .any(|n| n.nodename == n1 && n.reported_state == "secondary")
            {
                break;
            }
            guard_writes(&fence, 7, &current, &memory, fence.switchover_epoch(7)).await;
            assert!(
                started.elapsed() < Duration::from_secs(240),
                "{n1} did not rejoin as a standby within 240s:\n{}\n{}",
                fx.state(&monitor).await,
                container_log(&fx.docker, &n1, 80).await
            );
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        let started = Instant::now();
        loop {
            match count_on(ports[1], "after").await {
                Ok(1) => break,
                other => assert!(
                    started.elapsed() < Duration::from_secs(60),
                    "{n1} does not have the new primary's write: {other:?}"
                ),
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
    .catch_unwind()
    .await;

    fx.cleanup().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}
