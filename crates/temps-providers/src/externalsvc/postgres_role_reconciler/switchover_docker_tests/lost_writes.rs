// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! F-ha-21 end to end: a planned switchover must not lose an acknowledged
//! write, even when pg_auto_failover's monitor races it.
//!
//! The race is injected rather than waited for: the promotion and the
//! monitor's wrong verdict (the primary's goal overwritten with
//! `wait_primary`, "none of the standby nodes in the quorum are healthy")
//! commit in one monitor transaction, so the old primary's keeper never sees
//! `draining`. It turns synchronous replication off, is then assigned
//! `demote_timeout`, cannot reach it from `wait_primary`, and keeps
//! PostgreSQL running while the monitor promotes the standby after its
//! 30 s demote timeout: the exact sequence of the incident, every time.
//!
//! A writer opens a new connection per write with the members' direct
//! addresses and `target_session_attrs=read-write`, the fallback part of an
//! app's `POSTGRES_URL` that reached the old primary in the incident. Three
//! switchovers run back and forth; every write the writer saw acknowledged
//! must be on the final primary.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

use bollard::container::LogOutput;

use super::*;
use crate::externalsvc::postgres_switchover::command::{CommandError, MemberScriptError};
use crate::externalsvc::postgres_switchover::driver::{
    start_switchover, supervise_promotion, PromotionEnd, ScriptOutput, SwitchoverHost,
    SwitchoverTimings,
};
use crate::externalsvc::postgres_switchover::stuck_demotions;
use temps_service_protocol::ServiceOperation;

/// Run `cmd` in `container` as `user`, keeping stdout and stderr apart.
pub(super) async fn exec_split(
    docker: &Docker,
    container: &str,
    cmd: Vec<String>,
    user: &str,
) -> ScriptOutput {
    let exec = docker
        .create_exec(
            container,
            CreateExecOptions {
                cmd: Some(cmd),
                user: Some(user.to_string()),
                attach_stdout: Some(true),
                attach_stderr: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap_or_else(|e| panic!("exec in {container}: {e}"));
    let (mut stdout, mut stderr) = (String::new(), String::new());
    if let Ok(StartExecResults::Attached { mut output, .. }) =
        docker.start_exec(&exec.id, None).await
    {
        while let Some(Ok(chunk)) = output.next().await {
            match chunk {
                LogOutput::StdErr { message } => {
                    stderr.push_str(&String::from_utf8_lossy(&message))
                }
                other => stdout.push_str(&other.to_string()),
            }
        }
    }
    let exit_code = docker
        .inspect_exec(&exec.id)
        .await
        .ok()
        .and_then(|i| i.exit_code)
        .unwrap_or(-1);
    ScriptOutput {
        exit_code,
        stdout,
        stderr,
    }
}

/// The test cluster as a [`SwitchoverHost`], whose promotion call carries
/// the monitor's wrong verdict with it when `race` is set, and which keeps
/// every monitor view it read.
pub(super) struct RacingHost {
    pub(super) docker: Arc<Docker>,
    pub(super) monitor: String,
    pub(super) monitor_port: u16,
    pub(super) auth: ClusterAuthSecrets,
    pub(super) seen: std::sync::Mutex<Vec<Vec<MonitorNode>>>,
    /// Inject the monitor's wrong `wait_primary` verdict with the promotion.
    pub(super) race: bool,
}

impl RacingHost {
    /// Whether some view showed `node` stuck: being demoted while it still
    /// reported a writable state.
    fn saw_stuck(&self, node: &str) -> bool {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .any(|nodes| stuck_demotions(nodes).iter().any(|n| n.nodename == node))
    }
}

#[async_trait::async_trait]
impl SwitchoverHost for RacingHost {
    async fn monitor_nodes(&self) -> Result<Vec<MonitorNode>, CommandError> {
        let nodes = query_monitor(
            7,
            "127.0.0.1",
            i32::from(self.monitor_port),
            Some(&self.auth),
        )
        .await
        .map_err(|e| CommandError::NotStarted {
            command: "reading the failover monitor".to_string(),
            reason: e.to_string(),
        })?;
        self.seen.lock().unwrap().push(nodes.clone());
        Ok(nodes)
    }

    async fn run_in_member(
        &self,
        nodename: &str,
        operation: &ServiceOperation,
    ) -> Result<ScriptOutput, CommandError> {
        // The very command the control plane and a worker's agent run.
        let built = crate::services::service_operation_command(operation)
            .expect("the driver's parameters are valid");
        // Members register under their container names.
        Ok(exec_split(
            &self.docker,
            nodename,
            built.command,
            built.user.expect("switchover steps run as postgres"),
        )
        .await)
    }

    async fn perform_promotion(
        &self,
        formation: &str,
        nodename: &str,
    ) -> Result<bool, CommandError> {
        let race = if self.race {
            format!(
                "UPDATE pgautofailover.node SET goalstate = 'wait_primary' \
                  WHERE formationid = '{formation}' AND nodename <> '{nodename}' \
                    AND goalstate = 'draining'; "
            )
        } else {
            String::new()
        };
        let sql = format!(
            "BEGIN; \
             SELECT pgautofailover.perform_promotion('{formation}', '{nodename}'); \
             {race}COMMIT;"
        );
        let out = exec_split(
            &self.docker,
            &self.monitor,
            vec![
                "psql".into(),
                "-X".into(),
                "-At".into(),
                "-v".into(),
                "ON_ERROR_STOP=1".into(),
                "-p".into(),
                self.monitor_port.to_string(),
                "-d".into(),
                "pg_auto_failover".into(),
                "-c".into(),
                sql,
            ],
            "postgres",
        )
        .await;
        if out.exit_code != 0 {
            return Err(CommandError::Refused {
                command: format!("perform_promotion('{formation}', '{nodename}')"),
                reason: format!("{} {}", out.stdout, out.stderr),
            });
        }
        // psql prints the function's result, then the UPDATE's tag.
        Ok(out.stdout.lines().any(|line| line.trim() == "t"))
    }

    fn fence_token(&self) -> crate::externalsvc::postgres_switchover::fence::FenceToken {
        Default::default()
    }
}

/// A writer like the incident's app: a new connection per write, the
/// members' direct addresses, `target_session_attrs=read-write`. Returns
/// every sequence number a write was acknowledged for, with the port of
/// the member that acknowledged it.
fn spawn_writer(
    member_ports: [u16; 2],
    stop: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<BTreeMap<i64, String>> {
    tokio::spawn(async move {
        let url = format!(
            "host=127.0.0.1,127.0.0.1 port={},{} user=appuser password={APP_PASSWORD} \
             dbname=appdb connect_timeout=2 target_session_attrs=read-write",
            member_ports[0], member_ports[1]
        );
        let mut acked = BTreeMap::new();
        let mut seq: i64 = 0;
        while !stop.load(Ordering::Relaxed) {
            seq += 1;
            if let Ok((client, connection)) =
                tokio_postgres::connect(&url, tokio_postgres::NoTls).await
            {
                let driver = tokio::spawn(connection);
                if let Ok(row) = client
                    .query_one(
                        "INSERT INTO acked (seq, member_port) VALUES ($1, current_setting('port')) \
                         RETURNING member_port",
                        &[&seq],
                    )
                    .await
                {
                    acked.insert(seq, row.get::<_, String>(0));
                }
                drop(client);
                let _ = driver.await;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        acked
    })
}

#[tokio::test]
async fn a_switchover_the_monitor_races_loses_no_acknowledged_write() {
    let Some(mut fx) = Fixture::new().await else {
        return;
    };
    let ports = free_ports(3);
    let monitor_port = ports[0];
    let member_ports = [ports[1], ports[2]];
    let cluster = TestCluster::new(&fx, monitor_port);
    let monitor = cluster.monitor.clone();

    let result = std::panic::AssertUnwindSafe(async {
        cluster.start_member(&mut fx, 0, monitor_port).await;
        let n1 = cluster.start_member(&mut fx, 1, member_ports[0]).await;
        fx.wait_for(&monitor, &n1, "single", Duration::from_secs(240))
            .await;
        let n2 = cluster.start_member(&mut fx, 2, member_ports[1]).await;
        fx.wait_for(&monitor, &n1, "primary", Duration::from_secs(240))
            .await;
        fx.wait_for(&monitor, &n2, "secondary", Duration::from_secs(240))
            .await;

        // The app's table, on the primary (the app user is applied in the
        // background once PostgreSQL answers).
        let started = Instant::now();
        loop {
            let created = tokio_postgres::connect(
                &format!(
                    "host=127.0.0.1 port={} user=appuser password={APP_PASSWORD} dbname=appdb \
                     connect_timeout=3",
                    member_ports[0]
                ),
                tokio_postgres::NoTls,
            )
            .await;
            if let Ok((client, connection)) = created {
                tokio::spawn(connection);
                client
                    .batch_execute(
                        "CREATE TABLE IF NOT EXISTS acked (seq bigint PRIMARY KEY, member_port text)",
                    )
                    .await
                    .expect("create the writer's table");
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(120), "the app user never worked");
            tokio::time::sleep(Duration::from_secs(1)).await;
        }

        let stop = Arc::new(AtomicBool::new(false));
        let writer = spawn_writer(member_ports, stop.clone());
        let host = RacingHost {
            docker: fx.docker.clone(),
            monitor: monitor.clone(),
            monitor_port,
            auth: cluster.auth.clone(),
            seen: std::sync::Mutex::new(Vec::new()),
            race: true,
        };
        let timings = SwitchoverTimings {
            promotion: Duration::from_secs(150),
            ..SwitchoverTimings::default()
        };

        let mut primary = n1.clone();
        let mut standby = n2.clone();
        for round in 1..=3 {
            // Only this round's monitor reads show whether its race left the
            // old primary stuck: round 3's primary was round 1's too.
            host.seen.lock().unwrap().clear();
            // Let writes land on the current primary first.
            tokio::time::sleep(Duration::from_secs(3)).await;
            // Wait for the cluster to be protected: the previous old
            // primary rejoined and the new one replicates synchronously.
            let protected_by = Instant::now();
            let switched = loop {
                match start_switchover(&host, &standby, |n| n == standby, &timings, &|_| {}).await {
                    Ok(started) => break started,
                    Err(crate::externalsvc::postgres_switchover::driver::SwitchoverError::Refused(
                        refusal,
                    )) if protected_by.elapsed() < Duration::from_secs(120) => {
                        eprintln!("round {round}: not protected yet: {refusal}");
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                    Err(error) => panic!("round {round}: switchover to {standby}: {error}"),
                }
            };
            assert_eq!(switched.primary, primary);
            let end = supervise_promotion(&host, &switched, &timings).await;
            assert_eq!(end, PromotionEnd::Completed, "round {round}");
            assert!(
                host.saw_stuck(&primary),
                "round {round}: the injected race did not leave {primary} stuck writable"
            );
            eprintln!(
                "round {round}: {standby} promoted; {primary} was fenced at {} ({} sessions ended)",
                crate::externalsvc::postgres_switchover::format_lsn(switched.fence_lsn),
                switched.sessions_ended
            );
            std::mem::swap(&mut primary, &mut standby);
        }
        // Writes land on the final primary.
        tokio::time::sleep(Duration::from_secs(3)).await;
        stop.store(true, Ordering::Relaxed);
        let acked = writer.await.expect("the writer ran");

        let primary_port = if primary == n1 { member_ports[0] } else { member_ports[1] };
        let (client, connection) = tokio_postgres::connect(
            &format!(
                "host=127.0.0.1 port={primary_port} user=appuser password={APP_PASSWORD} \
                 dbname=appdb connect_timeout=3"
            ),
            tokio_postgres::NoTls,
        )
        .await
        .expect("connect to the final primary");
        tokio::spawn(connection);
        let kept: std::collections::BTreeSet<i64> = client
            .query("SELECT seq FROM acked", &[])
            .await
            .expect("read the writes")
            .iter()
            .map(|row| row.get(0))
            .collect();
        let lost: Vec<(&i64, &String)> =
            acked.iter().filter(|(seq, _)| !kept.contains(seq)).collect();
        let on_each: BTreeMap<&String, usize> = acked.values().fold(BTreeMap::new(), |mut m, p| {
            *m.entry(p).or_default() += 1;
            m
        });
        eprintln!("acknowledged writes per member port: {on_each:?}");
        assert!(
            on_each.len() == 2,
            "writes must have landed on both members across the switchovers: {on_each:?}"
        );
        assert!(
            lost.is_empty(),
            "{} acknowledged writes are missing from the final primary: {lost:?}",
            lost.len()
        );
    })
    .catch_unwind()
    .await;
    fx.cleanup().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// `operation` in `nodename` through `host`, its result read with `parse`.
async fn member_script<T>(
    host: &RacingHost,
    nodename: &str,
    what: &str,
    operation: &ServiceOperation,
    parse: impl FnOnce(&str) -> Result<T, String>,
) -> Result<T, MemberScriptError> {
    let out = host
        .run_in_member(nodename, operation)
        .await
        .map_err(|source| MemberScriptError::Command {
            what: what.to_string(),
            member: nodename.to_string(),
            source,
        })?;
    if out.exit_code != 0 {
        return Err(MemberScriptError::Exited {
            what: what.to_string(),
            member: nodename.to_string(),
            exit_code: out.exit_code,
            detail: out.stderr,
        });
    }
    parse(&out.stdout).map_err(|reason| MemberScriptError::Unparsed {
        what: what.to_string(),
        member: nodename.to_string(),
        reason,
    })
}

/// [`RacingHost`] as the reconciler's fence, recording when it first fenced
/// each member.
struct RecordingFence<'a> {
    host: &'a RacingHost,
    fenced_at: std::sync::Mutex<HashMap<String, Instant>>,
}

#[async_trait::async_trait]
impl super::super::MemberFence for RecordingFence<'_> {
    async fn fence(
        &self,
        _service_id: i32,
        node: &MonitorNode,
    ) -> Result<crate::externalsvc::postgres_switchover::fence::FenceReport, MemberScriptError>
    {
        use crate::externalsvc::postgres_switchover::fence::{parse_fence, FenceToken};
        let report = member_script(
            self.host,
            &node.nodename,
            "the fence",
            &ServiceOperation::FencePrimary {
                token: FenceToken::default().into(),
            },
            parse_fence,
        )
        .await?;
        self.fenced_at
            .lock()
            .unwrap()
            .entry(node.nodename.clone())
            .or_insert_with(Instant::now);
        Ok(report)
    }

    async fn still_demoting(
        &self,
        _service_id: i32,
        nodename: &str,
    ) -> Result<bool, MemberScriptError> {
        let nodes =
            self.host
                .monitor_nodes()
                .await
                .map_err(|source| MemberScriptError::Command {
                    what: "the demotion check".to_string(),
                    member: nodename.to_string(),
                    source,
                })?;
        Ok(stuck_demotions(&nodes)
            .iter()
            .any(|n| n.nodename == nodename))
    }

    async fn restore_if_fenced(
        &self,
        _service_id: i32,
        node: &MonitorNode,
        _seen: crate::externalsvc::postgres_role_reconciler::SwitchoverEpoch,
    ) -> Result<
        Option<crate::externalsvc::postgres_switchover::fence::RestoreOutcome>,
        MemberScriptError,
    > {
        use crate::externalsvc::postgres_switchover::fence::{parse_restore, FenceToken};
        member_script(
            self.host,
            &node.nodename,
            "the read-write check",
            &ServiceOperation::RestoreFencedPrimary {
                token: FenceToken::default().into(),
            },
            parse_restore,
        )
        .await
        .map(Some)
    }

    async fn repair_rejoin(
        &self,
        _service_id: i32,
        _node: &MonitorNode,
    ) -> Result<u64, MemberScriptError> {
        Ok(0)
    }

    fn switchover_epoch(
        &self,
        _service_id: i32,
    ) -> crate::externalsvc::postgres_role_reconciler::SwitchoverEpoch {
        Default::default()
    }

    fn still_fenced(&self, _service_id: i32, _nodenames: &[&str]) {}
}

/// A failover Temps did not start (here pg_autoctl's own promotion, raced
/// as in the incident) is guarded by the role reconciler: once it fenced
/// the stuck old primary, that member acknowledges no write, through any
/// address, although its keeper never stops PostgreSQL.
#[tokio::test]
async fn a_member_stuck_in_a_demotion_takes_no_write_once_the_reconciler_fences_it() {
    let Some(mut fx) = Fixture::new().await else {
        return;
    };
    let ports = free_ports(3);
    let monitor_port = ports[0];
    let member_ports = [ports[1], ports[2]];
    let cluster = TestCluster::new(&fx, monitor_port);
    let monitor = cluster.monitor.clone();

    let result = std::panic::AssertUnwindSafe(async {
        cluster.start_member(&mut fx, 0, monitor_port).await;
        let n1 = cluster.start_member(&mut fx, 1, member_ports[0]).await;
        fx.wait_for(&monitor, &n1, "single", Duration::from_secs(240))
            .await;
        let n2 = cluster.start_member(&mut fx, 2, member_ports[1]).await;
        fx.wait_for(&monitor, &n1, "primary", Duration::from_secs(240))
            .await;
        fx.wait_for(&monitor, &n2, "secondary", Duration::from_secs(240))
            .await;
        let started = Instant::now();
        loop {
            let created = tokio_postgres::connect(
                &format!(
                    "host=127.0.0.1 port={} user=appuser password={APP_PASSWORD} dbname=appdb \
                     connect_timeout=3",
                    member_ports[0]
                ),
                tokio_postgres::NoTls,
            )
            .await;
            if let Ok((client, connection)) = created {
                tokio::spawn(connection);
                client
                    .batch_execute(
                        "CREATE TABLE IF NOT EXISTS acked (seq bigint PRIMARY KEY, member_port text)",
                    )
                    .await
                    .expect("create the writer's table");
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(120), "the app user never worked");
            tokio::time::sleep(Duration::from_secs(1)).await;
        }

        // A writer that records, for each acknowledged write, when it
        // started the attempt: a write acknowledged after the fence may
        // still have committed before it, but one started after the fence
        // (on a new connection) must never be acknowledged by the old
        // primary.
        let stop = Arc::new(AtomicBool::new(false));
        let acks: Arc<std::sync::Mutex<Vec<(Instant, String)>>> = Arc::default();
        let writer = {
            let (stop, acks) = (stop.clone(), acks.clone());
            tokio::spawn(async move {
                let url = format!(
                    "host=127.0.0.1,127.0.0.1 port={},{} user=appuser password={APP_PASSWORD} \
                     dbname=appdb connect_timeout=2 target_session_attrs=read-write",
                    member_ports[0], member_ports[1]
                );
                let mut seq: i64 = 0;
                while !stop.load(Ordering::Relaxed) {
                    seq += 1;
                    let attempt_started = Instant::now();
                    if let Ok((client, connection)) =
                        tokio_postgres::connect(&url, tokio_postgres::NoTls).await
                    {
                        let driver = tokio::spawn(connection);
                        if let Ok(row) = client
                            .query_one(
                                "INSERT INTO acked (seq, member_port) VALUES ($1, \
                                 current_setting('port')) RETURNING member_port",
                                &[&seq],
                            )
                            .await
                        {
                            acks.lock().unwrap().push((attempt_started, row.get(0)));
                        }
                        drop(client);
                        let _ = driver.await;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
        };

        let host = RacingHost {
            docker: fx.docker.clone(),
            monitor: monitor.clone(),
            monitor_port,
            auth: cluster.auth.clone(),
            seen: std::sync::Mutex::new(Vec::new()),
            race: true,
        };
        let fence = RecordingFence {
            host: &host,
            fenced_at: std::sync::Mutex::new(HashMap::new()),
        };
        tokio::time::sleep(Duration::from_secs(2)).await;
        // The promotion with the monitor's wrong verdict, no Temps fence.
        assert!(host
            .perform_promotion("default", &n2)
            .await
            .expect("the monitor took the promotion"));

        // The reconciler's guard, ticking until n2 takes writes.
        let memory = std::sync::Mutex::new(super::super::GuardMemory::default());
        let deadline = Instant::now() + Duration::from_secs(150);
        loop {
            if let Ok(nodes) = host.monitor_nodes().await {
                super::super::guard_writes(
                    &fence,
                    7,
                    &nodes,
                    &memory,
                    super::super::MemberFence::switchover_epoch(&fence, 7),
                )
                .await;
                if nodes
                    .iter()
                    .any(|n| n.nodename == n2 && crate::externalsvc::postgres_switchover::settled_writable(n))
                {
                    break;
                }
            }
            assert!(Instant::now() < deadline, "n2 was never promoted");
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        assert!(host.saw_stuck(&n1), "the injected race did not leave n1 stuck writable");
        let fenced_at = *fence
            .fenced_at
            .lock()
            .unwrap()
            .get(&n1)
            .expect("the guard fenced the stuck old primary");
        tokio::time::sleep(Duration::from_secs(3)).await;
        stop.store(true, Ordering::Relaxed);
        writer.await.expect("the writer ran");

        let n1_port = member_ports[0].to_string();
        // Attempts started after the fence took effect.
        let after_fence: Vec<Duration> = acks
            .lock()
            .unwrap()
            .iter()
            .filter(|(at, port)| *port == n1_port && *at > fenced_at)
            .map(|(at, _)| at.duration_since(fenced_at))
            .collect();
        assert!(
            after_fence.is_empty(),
            "the fenced old primary acknowledged {} writes started after the fence: {after_fence:?}",
            after_fence.len()
        );
        assert!(
            acks.lock().unwrap().iter().any(|(_, port)| *port == member_ports[1].to_string()),
            "writes reached the new primary"
        );
    })
    .catch_unwind()
    .await;
    fx.cleanup().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}
