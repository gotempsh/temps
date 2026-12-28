// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Removing a member of a real cluster whose monitor does not confirm the
//! drop: the removal the console runs, against a real monitor, a real
//! standby and its data volume. Only the monitor's worker is a stand-in, an
//! agent that refuses the drop or hangs up on it.

use super::*;
use crate::services::{ExternalServiceError, LocalClusterHealth, DENIED, HANGS_UP};
use temps_providers_postgres::cluster_membership::{drop_node_command, MonitorDrop};

/// Whether the monitor lists `node`.
async fn listed(fx: &Fixture, monitor: &str, node: &str) -> bool {
    fx.state(monitor)
        .await
        .lines()
        .any(|line| line.split('|').next().map(str::trim) == Some(node))
}

/// Wait until the monitor lists `count` members, all checked and healthy: a
/// removal counts no others.
async fn every_member_is_checked(console: &LocalClusterHealth, count: usize) {
    let started = Instant::now();
    loop {
        let health = console.report().await;
        if health.members.len() == count && health.members.iter().all(|row| row.health == 1) {
            return;
        }
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "the monitor did not check every member: {health:?}"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// Whether `container` exists and, if so, runs.
async fn runs(fx: &Fixture, container: &str) -> Option<bool> {
    fx.docker
        .inspect_container(
            container,
            None::<bollard::query_parameters::InspectContainerOptions>,
        )
        .await
        .ok()
        .and_then(|found| found.state)
        .and_then(|state| state.running)
}

/// With the monitor unreadable no reachable member is removed, the primary
/// included. A refused drop leaves the standby serving. One whose answer is lost leaves
/// it registered, stopped at most, with its volume. Only once the monitor
/// drops it are the container and the volume deleted.
#[tokio::test]
async fn a_member_keeps_its_data_until_a_real_monitor_drops_it() {
    let Some(mut fx) = Fixture::new().await else {
        return;
    };
    let ports = free_ports(6);
    let cluster = TestCluster::new(&fx, ports[0]);
    let monitor = cluster.monitor.clone();

    let result = std::panic::AssertUnwindSafe(async {
        cluster.start_member(&mut fx, 0, ports[0]).await;
        let n1 = cluster.start_member(&mut fx, 1, ports[1]).await;
        fx.wait_for(&monitor, &n1, "single", Duration::from_secs(240))
            .await;
        let n2 = cluster
            .start_member_keeping_data(&mut fx, 2, ports[2], true)
            .await;
        fx.wait_for(&monitor, &n2, "secondary", Duration::from_secs(240))
            .await;
        let n3 = cluster.start_member(&mut fx, 3, ports[3]).await;
        fx.wait_for(&monitor, &n3, "secondary", Duration::from_secs(240))
            .await;
        let n4 = cluster.start_member(&mut fx, 4, ports[4]).await;
        fx.wait_for(&monitor, &n4, "secondary", Duration::from_secs(240))
            .await;
        fx.wait_for(&monitor, &n1, "primary", Duration::from_secs(240))
            .await;
        let volume = format!("{n2}_data");

        let console = LocalClusterHealth::new(
            &cluster.auth,
            ("appuser", APP_PASSWORD, "appdb"),
            (&monitor, ports[0]),
            &[
                (&n1, ports[1]),
                (&n2, ports[2]),
                (&n3, ports[3]),
                (&n4, ports[4]),
            ],
        )
        .await
        .unwrap_or_else(|e| panic!("the console's view of the cluster: {e}"));
        every_member_is_checked(&console, 4).await;

        // ---- The monitor cannot be read: not even the primary, stored as a
        // `replica`, is dropped, though the drop itself would still work ----
        console
            .read_monitor_at(ports[5])
            .await
            .expect("a monitor that cannot be read");
        for node in [&n1, &n2] {
            let refusal = console
                .remove_member(node)
                .await
                .expect_err("a removal without the monitor");
            assert!(
                matches!(
                    &refusal,
                    ExternalServiceError::ClusterMemberRemovalNeedsMonitor {
                        container_name, ..
                    } if container_name == node
                ),
                "{refusal:?}"
            );
            let member = console.member(node).await.expect("its row is kept");
            assert_eq!(
                (member.role.as_str(), member.status.as_str()),
                ("replica", "running")
            );
            assert_eq!(runs(&fx, node).await, Some(true));
            assert!(listed(&fx, &monitor, node).await);
        }
        let (code, out) = member_psql(&fx, &n1, ports[1], "SELECT pg_is_in_recovery()").await;
        assert_eq!(
            (code, out.trim()),
            (0, "f"),
            "{n1} is the primary as before"
        );
        console
            .read_monitor_at(ports[0])
            .await
            .expect("the monitor is readable again");

        // ---- The monitor's worker refuses: the standby goes on serving ----
        let _refuses = console
            .put_monitor_on_worker(DENIED)
            .await
            .expect("a worker that refuses");
        let refusal = console
            .remove_member(&n2)
            .await
            .expect_err("a refused removal");
        assert!(refusal.refused_service_operation(), "{refusal:?}");
        assert_eq!(
            console.member(&n2).await.map(|member| member.status),
            Some("running".to_string())
        );
        assert_eq!(runs(&fx, &n2).await, Some(true));
        assert!(listed(&fx, &monitor, &n2).await);
        let (code, out) = member_psql(&fx, &n2, ports[2], "SELECT pg_is_in_recovery()").await;
        assert_eq!((code, out.trim()), (0, "t"), "{n2} is a standby as before");

        // ---- The answer is lost: still registered, its data in place ----
        let _hangs_up = console
            .put_monitor_on_worker(HANGS_UP)
            .await
            .expect("a worker that hangs up");
        let incomplete = console
            .remove_member(&n2)
            .await
            .expect_err("a removal without an answer");
        assert!(
            matches!(
                incomplete,
                ExternalServiceError::ClusterMemberRemovalIncomplete { .. }
            ),
            "{incomplete:?}"
        );
        assert_eq!(
            console.member(&n2).await.map(|member| member.status),
            Some("removing".to_string())
        );
        assert!(runs(&fx, &n2).await.is_some(), "its container is kept");
        assert!(
            fx.docker.inspect_volume(&volume).await.is_ok(),
            "its data volume is kept"
        );
        assert!(listed(&fx, &monitor, &n2).await);

        // ---- The monitor dropped it after all: it is deleted, although its
        // worker refuses to be asked again ----
        let (code, out) = fx
            .exec(
                &monitor,
                drop_node_command(&n2, MonitorDrop::Force),
                Some("postgres"),
            )
            .await;
        assert_eq!(code, 0, "drop {n2}: {out}");
        assert!(!listed(&fx, &monitor, &n2).await);
        let _refuses = console
            .put_monitor_on_worker(DENIED)
            .await
            .expect("a worker that refuses");
        console
            .remove_member(&n2)
            .await
            .unwrap_or_else(|e| panic!("finish removing {n2}: {e}"));
        assert_eq!(runs(&fx, &n2).await, None);
        assert!(fx.docker.inspect_volume(&volume).await.is_err());
        assert!(console.member(&n2).await.is_none());

        // ---- A drop the monitor confirms: the member goes in one request ----
        console
            .place_monitor(None)
            .await
            .expect("the monitor is reachable again");
        every_member_is_checked(&console, 3).await;
        console
            .remove_member(&n4)
            .await
            .unwrap_or_else(|e| panic!("remove {n4}: {e}"));
        assert!(!listed(&fx, &monitor, &n4).await);
        assert_eq!(runs(&fx, &n4).await, None);
        assert!(console.member(&n4).await.is_none());
        assert_eq!(runs(&fx, &n1).await, Some(true));
        assert_eq!(runs(&fx, &n3).await, Some(true));
    })
    .catch_unwind()
    .await;
    fx.cleanup().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}
