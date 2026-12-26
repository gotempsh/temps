// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! F-ha-22 end to end: a switchover's fence must not outlive it.
//!
//! The fence that keeps an old primary from taking writes a promotion
//! would lose (a `pg_hba.conf` block refusing every app login, and
//! `default_transaction_read_only`) used to stay on the old primary after
//! it rejoined as a standby: it refused every app read, and when a later
//! switchover promoted it back, every app write too, until the write
//! guard's next pass lifted it. A switch-back then stopped writes for
//! several times the switchover itself.
//!
//! On a real pg_auto_failover 2.2 / PostgreSQL 18 cluster of two members,
//! with a writer like an app (a new connection per write, both members'
//! addresses, `target_session_attrs=read-write`):
//!
//! 1. a switchover leaves no fence on the old primary once it is a standby,
//!    and that standby serves the app's reads;
//! 2. a switch-back to a standby still carrying a fence (as one a lift
//!    never reached would) stops writes for less than 10 s: the fence is
//!    lifted before the promotion, not after;
//! 3. the health verdict of a fenced primary, built from the app's own
//!    login, is "Not accepting writes", never "Protected";
//! 4. F-ha-23: a fenced standby that a failover promotes while the old
//!    primary's keeper is frozen (its container paused, so the monitor keeps
//!    its demotion goal forever) takes writes within one write-guard pass:
//!    the guard lifts the new primary's fence without waiting for the old
//!    primary to report it stepped down.

use std::sync::atomic::{AtomicBool, Ordering};

use super::lost_writes::{exec_split, RacingHost};
use super::*;
use crate::externalsvc::postgres_role_reconciler::{
    guard_writes, GuardMemory, MemberFence, SwitchoverEpoch,
};
use crate::externalsvc::postgres_switchover::command::{CommandError, MemberScriptError};
use crate::externalsvc::postgres_switchover::driver::ScriptOutput;
use crate::externalsvc::postgres_switchover::driver::{
    lift_fence_once_standby, start_switchover, supervise_promotion, OldPrimaryFence, PromotionEnd,
    SwitchoverError, SwitchoverHost, SwitchoverTimings,
};
use crate::externalsvc::postgres_switchover::fence::{
    fence_script, parse_fence, parse_unfence, FenceReport, FenceToken,
};
use crate::externalsvc::postgres_switchover::fence::{
    parse_restore, restore_if_fenced_script, RestoreOutcome,
};
use crate::externalsvc::postgres_switchover::{primary_may_resume_writes, stuck_demotions};
use crate::services::{
    ClusterProtectionState, LocalClusterHealth, PrimaryAppAccess, NOT_ACCEPTING_WRITES,
};
use temps_service_protocol::ServiceOperation;

/// Writes taking longer than this to come back after a switch-back fail
/// the test (F-ha-22's target).
const MAX_WRITE_GAP: Duration = Duration::from_secs(10);

/// Whether `member`'s `pg_hba.conf` holds the fence's block.
async fn has_fence_block(docker: &Docker, member: &str) -> bool {
    let out = exec_split(
        docker,
        member,
        vec![
            "sh".into(),
            "-c".into(),
            "hba=$(psql -X -At -p \"${NODE_PORT:-5432}\" -d postgres -c 'SHOW hba_file') && \
             grep -c '^# temps-fence begin' \"$hba\" || true"
                .into(),
        ],
        "postgres",
    )
    .await;
    out.stdout.trim().lines().last().unwrap_or("0") != "0"
}

/// `operation` in `member` through `host`, its output parsed with `parse`.
async fn run<T>(
    host: &RacingHost,
    member: &str,
    operation: &ServiceOperation,
    parse: impl FnOnce(&str) -> Result<T, String>,
) -> T {
    let out = host
        .run_in_member(member, operation)
        .await
        .unwrap_or_else(|e| panic!("run a script in {member}: {e}"));
    assert_eq!(out.exit_code, 0, "{member}: {}{}", out.stdout, out.stderr);
    parse(&out.stdout).unwrap_or_else(|e| panic!("{member}: {e}"))
}

/// A writer like an app: a new connection per write, both members'
/// addresses, `target_session_attrs=read-write`. Returns when each write
/// it saw acknowledged was, with the port of the member that took it.
fn spawn_timed_writer(
    member_ports: [u16; 2],
    stop: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<Vec<(Instant, String)>> {
    tokio::spawn(async move {
        let url = format!(
            "host=127.0.0.1,127.0.0.1 port={},{} user=appuser password={APP_PASSWORD} \
             dbname=appdb connect_timeout=2 target_session_attrs=read-write",
            member_ports[0], member_ports[1]
        );
        let mut acked = Vec::new();
        while !stop.load(Ordering::Relaxed) {
            // `connect_timeout` bounds only the TCP connect: a member whose
            // PostgreSQL is frozen accepts it (Docker's port proxy does) and
            // never answers the startup, so the whole attempt is bounded.
            let attempt = async {
                let (client, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
                    .await
                    .ok()?;
                let driver = tokio::spawn(connection);
                let row = client
                    .query_one(
                        "INSERT INTO timed (member_port) VALUES (current_setting('port')) \
                         RETURNING member_port",
                        &[],
                    )
                    .await;
                drop(client);
                driver.abort();
                row.ok().map(|row| row.get::<_, String>(0))
            };
            if let Ok(Some(port)) = tokio::time::timeout(Duration::from_secs(3), attempt).await {
                acked.push((Instant::now(), port));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        acked
    })
}

/// Switch over to `target` as Temps runs it: start (retrying while the
/// cluster is not protected yet), follow the promotion, then lift the old
/// primary's fence once it is a standby. The switchover itself ends when
/// the promotion does; the lift is what the switchover task does next.
async fn switch_over(
    host: &RacingHost,
    target: &str,
    timings: &SwitchoverTimings,
) -> (String, OldPrimaryFence) {
    let started_at = Instant::now();
    let started = loop {
        match start_switchover(host, target, |n| n == target, timings, &|_| {}).await {
            Ok(started) => break started,
            Err(SwitchoverError::Refused(refusal))
                if started_at.elapsed() < Duration::from_secs(120) =>
            {
                eprintln!("switchover to {target}: not protected yet: {refusal}");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(error) => panic!("switchover to {target}: {error}"),
        }
    };
    let end = supervise_promotion(host, &started, timings).await;
    assert_eq!(end, PromotionEnd::Completed, "switchover to {target}");
    let old_primary = lift_fence_once_standby(host, &started.primary, timings).await;
    (started.primary, old_primary)
}

/// Read on the member listening on `port` as the app's user, retrying for
/// up to 60 s while it restarts as a standby. Each attempt is bounded as a
/// whole, like the writer's: `connect_timeout` covers only the TCP connect,
/// and a member that accepts it but never answers the startup would
/// otherwise hold the attempt past the deadline.
async fn app_reads_on(port: u16) {
    let started = Instant::now();
    loop {
        let read = async {
            let (client, connection) =
                tokio_postgres::connect(&app_conn_string(port), tokio_postgres::NoTls)
                    .await
                    .map_err(|error| error.to_string())?;
            let driver = tokio::spawn(connection);
            let read = client.query_one("SELECT count(*) FROM timed", &[]).await;
            drop(client);
            driver.abort();
            read.map_err(|error| error.to_string())
        };
        let error = match tokio::time::timeout(Duration::from_secs(5), read).await {
            Ok(Ok(_)) => return,
            Ok(Err(error)) => error,
            Err(_) => "no answer within 5s".to_string(),
        };
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the app cannot read on the standby at port {port}: {error}"
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[tokio::test]
async fn a_switchover_leaves_no_fence_behind_and_a_switch_back_stops_writes_for_under_10s() {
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

        // The writer's table, on the primary (the app user is applied in
        // the background once PostgreSQL answers).
        let started = Instant::now();
        loop {
            let created =
                tokio_postgres::connect(&app_conn_string(member_ports[0]), tokio_postgres::NoTls)
                    .await;
            if let Ok((client, connection)) = created {
                tokio::spawn(connection);
                client
                    .batch_execute(
                        "CREATE TABLE IF NOT EXISTS timed (id bigserial PRIMARY KEY, \
                         member_port text NOT NULL)",
                    )
                    .await
                    .expect("create the writer's table");
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(120),
                "the app user never worked"
            );
            tokio::time::sleep(Duration::from_secs(1)).await;
        }

        let stop = Arc::new(AtomicBool::new(false));
        let writer = spawn_timed_writer(member_ports, stop.clone());
        let host = RacingHost {
            docker: fx.docker.clone(),
            monitor: monitor.clone(),
            monitor_port,
            auth: cluster.auth.clone(),
            seen: std::sync::Mutex::new(Vec::new()),
            race: false,
        };
        let timings = SwitchoverTimings::default();
        tokio::time::sleep(Duration::from_secs(3)).await;

        // ---- 1. the old primary keeps no fence once it is a standby ----
        let (old, lifted) = switch_over(&host, &n2, &timings).await;
        assert_eq!(old, n1);
        assert!(
            matches!(lifted, OldPrimaryFence::Lifted | OldPrimaryFence::NoFence),
            "{lifted:?}"
        );
        assert!(
            !has_fence_block(&fx.docker, &n1).await,
            "{n1} kept the switchover's fence after rejoining as a standby"
        );
        app_reads_on(member_ports[0]).await;

        // ---- 2. a switch-back to a standby still fenced ----
        //
        // As a lift that never reached it (Temps restarted, its host did
        // not answer) would leave it.
        let report = run(
            &host,
            &n1,
            &ServiceOperation::FencePrimary {
                token: FenceToken::default().into(),
            },
            parse_fence,
        )
        .await;
        assert_eq!(report, FenceReport::InRecovery, "{n1} is a standby");
        assert!(has_fence_block(&fx.docker, &n1).await, "the test's fence");
        tokio::time::sleep(Duration::from_secs(3)).await;
        let switch_back = Instant::now();
        let (old, lifted) = switch_over(&host, &n1, &timings).await;
        assert_eq!(old, n2);
        assert!(
            matches!(lifted, OldPrimaryFence::Lifted | OldPrimaryFence::NoFence),
            "{lifted:?}"
        );
        assert!(
            !has_fence_block(&fx.docker, &n2).await,
            "{n2} kept the switchover's fence after rejoining as a standby"
        );
        tokio::time::sleep(Duration::from_secs(3)).await;
        stop.store(true, Ordering::Relaxed);
        let acked = writer.await.expect("the writer ran");

        let n1_port = member_ports[0].to_string();
        assert!(
            acked
                .iter()
                .any(|(at, port)| *at > switch_back && *port == n1_port),
            "no write was acknowledged by {n1} after the switch-back"
        );
        // The longest stretch without an acknowledged write around the
        // switch-back: from the last write before it to the first after
        // each gap. Without a write before it, the first stretch would go
        // unmeasured.
        assert!(
            acked.iter().any(|(at, _)| *at <= switch_back),
            "no write was acknowledged before the switch-back, so its gap cannot be measured"
        );
        let longest = acked
            .windows(2)
            .filter(|pair| pair[1].0 > switch_back)
            .map(|pair| pair[1].0 - pair[0].0)
            .max()
            .unwrap_or_default();
        eprintln!(
            "switch-back: {} writes acknowledged, longest gap {longest:?}",
            acked.len()
        );
        assert!(
            longest < MAX_WRITE_GAP,
            "writes stopped for {longest:?} during the switch-back (at most {MAX_WRITE_GAP:?})"
        );

        // ---- 3. the console says a fenced primary is "Not accepting writes" ----
        //
        // Read as the console reads it, through `cluster_health`: a Temps
        // database holding this cluster's service row and members.
        let console = LocalClusterHealth::new(
            &cluster.auth,
            ("appuser", APP_PASSWORD, "appdb"),
            (&monitor, monitor_port),
            &[(&n1, member_ports[0]), (&n2, member_ports[1])],
        )
        .await
        .unwrap_or_else(|e| panic!("the console's view of the cluster: {e}"));
        // First with the primary writable: "Protected" once the standby is
        // `secondary`, so the verdict below comes from the fence alone.
        let started = Instant::now();
        loop {
            let health = console.report().await;
            let protection = health.protection();
            if protection.state == ClusterProtectionState::Protected {
                assert_eq!(health.primary_app_access, Some(PrimaryAppAccess::Writable));
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(120),
                "the console never read the cluster as protected with {n1} writable: {}",
                protection.detail
            );
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        let report = run(
            &host,
            &n1,
            &ServiceOperation::FencePrimary {
                token: FenceToken::default().into(),
            },
            parse_fence,
        )
        .await;
        assert!(
            matches!(report, FenceReport::Fenced { .. }),
            "{n1} is the primary: {report:?}"
        );
        let health = console.report().await;
        assert_eq!(health.primary_app_access, Some(PrimaryAppAccess::Rejected));
        assert!(health.primary_refusal.is_some(), "the refusal is dated");
        let protection = health.protection();
        assert_eq!(protection.state, ClusterProtectionState::NotProtected);
        assert!(
            protection.detail.starts_with(NOT_ACCEPTING_WRITES),
            "{}",
            protection.detail
        );

        run(
            &host,
            &n1,
            &ServiceOperation::LiftPrimaryFence {
                token: FenceToken::default().into(),
            },
            parse_unfence,
        )
        .await;
        let health = console.report().await;
        assert_eq!(health.primary_app_access, Some(PrimaryAppAccess::Writable));
        assert_eq!(
            health.protection().state,
            ClusterProtectionState::Protected,
            "{}",
            health.protection().detail
        );
    })
    .catch_unwind()
    .await;
    fx.cleanup().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// The role reconciler's tick: how often the write guard runs a pass.
const GUARD_TICK: Duration = Duration::from_secs(5);

/// How long after the monitor shows the new primary settled the app may
/// wait for its first write: one guard tick, the pass itself, and the
/// writer's own pace.
const WRITES_BACK_WITHIN: Duration = Duration::from_secs(10);

/// `script` in `member` as `postgres`, failing (not panicking) when Docker
/// refuses to run it, as it does in a paused container.
async fn try_script(
    docker: &Docker,
    member: &str,
    script: &str,
) -> Result<ScriptOutput, CommandError> {
    let not_run = |reason: String| CommandError::NotStarted {
        command: "a script in the member".to_string(),
        reason,
    };
    let exec = docker
        .create_exec(
            member,
            CreateExecOptions {
                cmd: Some(vec!["sh".to_string(), "-c".to_string(), script.to_string()]),
                user: Some("postgres".to_string()),
                attach_stdout: Some(true),
                attach_stderr: Some(true),
                ..Default::default()
            },
        )
        .await
        .map_err(|e| not_run(e.to_string()))?;
    let (mut stdout, mut stderr) = (String::new(), String::new());
    match docker
        .start_exec(&exec.id, None)
        .await
        .map_err(|e| not_run(e.to_string()))?
    {
        StartExecResults::Attached { mut output, .. } => {
            while let Some(Ok(chunk)) = output.next().await {
                match chunk {
                    bollard::container::LogOutput::StdErr { message } => {
                        stderr.push_str(&String::from_utf8_lossy(&message))
                    }
                    other => stdout.push_str(&other.to_string()),
                }
            }
        }
        StartExecResults::Detached => {}
    }
    let exit_code = docker
        .inspect_exec(&exec.id)
        .await
        .ok()
        .and_then(|i| i.exit_code)
        .unwrap_or(-1);
    Ok(ScriptOutput {
        exit_code,
        stdout,
        stderr,
    })
}

/// The write guard's platform as `ExternalServiceManager` gives it: the
/// restore reads the monitor again and lifts only what
/// [`primary_may_resume_writes`] confirms.
struct GuardFence<'a> {
    host: &'a RacingHost,
}

impl GuardFence<'_> {
    async fn script<T>(
        &self,
        member: &str,
        what: &str,
        script: &str,
        parse: impl FnOnce(&str) -> Result<T, String>,
    ) -> Result<T, MemberScriptError> {
        let out = try_script(&self.host.docker, member, script)
            .await
            .map_err(|source| MemberScriptError::Command {
                what: what.to_string(),
                member: member.to_string(),
                source,
            })?;
        if out.exit_code != 0 {
            return Err(MemberScriptError::Exited {
                what: what.to_string(),
                member: member.to_string(),
                exit_code: out.exit_code,
                detail: out.stderr,
            });
        }
        parse(&out.stdout).map_err(|reason| MemberScriptError::Unparsed {
            what: what.to_string(),
            member: member.to_string(),
            reason,
        })
    }

    async fn monitor(
        &self,
        what: &str,
        member: &str,
    ) -> Result<Vec<MonitorNode>, MemberScriptError> {
        self.host
            .monitor_nodes()
            .await
            .map_err(|source| MemberScriptError::Command {
                what: what.to_string(),
                member: member.to_string(),
                source,
            })
    }
}

#[async_trait::async_trait]
impl MemberFence for GuardFence<'_> {
    async fn fence(&self, _: i32, node: &MonitorNode) -> Result<FenceReport, MemberScriptError> {
        self.script(
            &node.nodename,
            "the fence",
            &fence_script(FenceToken::default()),
            parse_fence,
        )
        .await
    }

    async fn still_demoting(&self, _: i32, nodename: &str) -> Result<bool, MemberScriptError> {
        let nodes = self.monitor("the demotion check", nodename).await?;
        Ok(stuck_demotions(&nodes)
            .iter()
            .any(|n| n.nodename == nodename))
    }

    async fn restore_if_fenced(
        &self,
        _: i32,
        node: &MonitorNode,
        _: SwitchoverEpoch,
    ) -> Result<Option<RestoreOutcome>, MemberScriptError> {
        let nodes = self.monitor("the read-write check", &node.nodename).await?;
        if !primary_may_resume_writes(&nodes, &node.nodename) {
            return Ok(Some(RestoreOutcome::NotConfirmed));
        }
        self.script(
            &node.nodename,
            "the read-write check",
            &restore_if_fenced_script(FenceToken::default()),
            parse_restore,
        )
        .await
        .map(Some)
    }

    async fn repair_rejoin(&self, _: i32, _: &MonitorNode) -> Result<u64, MemberScriptError> {
        Ok(0)
    }

    fn switchover_epoch(&self, _: i32) -> SwitchoverEpoch {
        SwitchoverEpoch::default()
    }

    fn still_fenced(&self, _: i32, _: &[&str]) {}
}

#[tokio::test]
async fn a_fenced_standby_promoted_while_the_old_primarys_keeper_is_frozen_takes_writes_within_a_guard_pass(
) {
    let Some(mut fx) = Fixture::new().await else {
        return;
    };
    let ports = free_ports(3);
    let monitor_port = ports[0];
    let member_ports = [ports[1], ports[2]];
    let cluster = TestCluster::new(&fx, monitor_port);
    let monitor = cluster.monitor.clone();
    let mut paused: Option<String> = None;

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
            let created =
                tokio_postgres::connect(&app_conn_string(member_ports[0]), tokio_postgres::NoTls)
                    .await;
            if let Ok((client, connection)) = created {
                tokio::spawn(connection);
                client
                    .batch_execute(
                        "CREATE TABLE IF NOT EXISTS timed (id bigserial PRIMARY KEY, \
                         member_port text NOT NULL)",
                    )
                    .await
                    .expect("create the writer's table");
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(120),
                "the app user never worked"
            );
            tokio::time::sleep(Duration::from_secs(1)).await;
        }

        let host = RacingHost {
            docker: fx.docker.clone(),
            monitor: monitor.clone(),
            monitor_port,
            auth: cluster.auth.clone(),
            seen: std::sync::Mutex::new(Vec::new()),
            race: false,
        };
        // A fence a switchover left on the standby (F-ha-22).
        let report = run(
            &host,
            &n2,
            &ServiceOperation::FencePrimary {
                token: FenceToken::default().into(),
            },
            parse_fence,
        )
        .await;
        assert_eq!(report, FenceReport::InRecovery, "{n2} is a standby");

        // The new primary first, so the writer does not wait out the frozen
        // old one's connect timeout once the new one takes writes.
        let stop = Arc::new(AtomicBool::new(false));
        let writer = spawn_timed_writer([member_ports[1], member_ports[0]], stop.clone());
        tokio::time::sleep(Duration::from_secs(3)).await;

        // ---- the old primary's keeper (and PostgreSQL) freeze ----
        fx.docker
            .pause_container(&n1)
            .await
            .unwrap_or_else(|e| panic!("pause {n1}: {e}"));
        paused = Some(n1.clone());

        // The reconciler: a guard pass every tick, on the monitor's latest
        // rows. The test reads the monitor every second on its own, so a
        // guard pass that waits on the frozen member never delays the read
        // that dates the promotion.
        let fence = GuardFence { host: &host };
        let memory = std::sync::Mutex::new(GuardMemory::default());
        let latest = std::sync::Mutex::new(None::<Vec<MonitorNode>>);
        let sampling_done = AtomicBool::new(false);
        let started = Instant::now();
        let n2_port = member_ports[1].to_string();
        // The clock starts no later than the promotion settled: at the
        // start of the last monitor read that still showed it unsettled,
        // not at the first read that shows it settled.
        let sampler = async {
            let mut last_unsettled_read = started;
            let promoted_at = loop {
                let read_at = Instant::now();
                let nodes = host.monitor_nodes().await.expect("read the monitor");
                let seen = nodes
                    .iter()
                    .map(|n| format!("{} {} -> {}", n.nodename, n.reported_state, n.goal_state))
                    .collect::<Vec<_>>()
                    .join(", ");
                eprintln!("{:>4}s: {seen}", started.elapsed().as_secs());
                let settled = nodes.iter().any(|n| {
                    n.nodename == n2
                        && n.reported_state == n.goal_state
                        && matches!(n.reported_state.as_str(), "wait_primary" | "primary")
                });
                *latest.lock().expect("latest rows") = Some(nodes);
                if settled {
                    eprintln!(
                        "the monitor promoted {n2} at most {:?} ago: {seen}",
                        last_unsettled_read.elapsed()
                    );
                    break last_unsettled_read;
                }
                last_unsettled_read = read_at;
                assert!(
                    started.elapsed() < Duration::from_secs(300),
                    "the monitor never promoted {n2} within 300s; it shows {seen}"
                );
                tokio::time::sleep(Duration::from_secs(1)).await;
            };
            // Keep feeding the guard fresh rows while the writes come back.
            while promoted_at.elapsed() <= WRITES_BACK_WITHIN + Duration::from_secs(5) {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let nodes = host.monitor_nodes().await.expect("read the monitor");
                *latest.lock().expect("latest rows") = Some(nodes);
            }
            sampling_done.store(true, Ordering::Relaxed);
            promoted_at
        };
        let guard = async {
            while !sampling_done.load(Ordering::Relaxed) {
                let nodes = latest.lock().expect("latest rows").clone();
                let Some(nodes) = nodes else {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                };
                let pass_started = Instant::now();
                let pass = tokio::time::timeout(
                    Duration::from_secs(60),
                    guard_writes(&fence, 7, &nodes, &memory, SwitchoverEpoch::default()),
                )
                .await;
                assert!(pass.is_ok(), "a guard pass did not end within 60s");
                while pass_started.elapsed() < GUARD_TICK && !sampling_done.load(Ordering::Relaxed)
                {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        };
        let (promoted_at, ()) = tokio::join!(sampler, guard);
        stop.store(true, Ordering::Relaxed);
        let acked = writer.await.expect("the writer ran");
        let first_write = acked
            .iter()
            .find(|(at, port)| *at > promoted_at && *port == n2_port)
            .map(|(at, _)| *at - promoted_at);
        eprintln!("first write on {n2} after the promotion: {first_write:?}");
        assert!(
            first_write.is_some_and(|after| after < WRITES_BACK_WITHIN),
            "{n2} took no write within {WRITES_BACK_WITHIN:?} of its promotion ({first_write:?}): \
             its fence was kept while the old primary's keeper was frozen"
        );
        assert!(!has_fence_block(&fx.docker, &n2).await);
    })
    .catch_unwind()
    .await;
    if let Some(container) = paused {
        let _ = fx.docker.unpause_container(&container).await;
    }
    fx.cleanup().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}
