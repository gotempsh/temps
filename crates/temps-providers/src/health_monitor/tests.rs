// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::services::CpuLimit;

#[test]
fn health_status_strings() {
    assert_eq!(HealthProbeStatus::Operational.as_str(), "operational");
    assert_eq!(HealthProbeStatus::Degraded.as_str(), "degraded");
    assert_eq!(HealthProbeStatus::Down.as_str(), "down");
}

fn running_service() -> external_services::Model {
    let now = Utc::now();
    external_services::Model {
        id: 7,
        name: "metrics-svc".to_string(),
        service_type: "postgres".to_string(),
        topology: "standalone".to_string(),
        status: "running".to_string(),
        created_at: now,
        updated_at: now,
        node_id: None,
        version: None,
        slug: None,
        config: None,
        error_message: None,
        health_status: None,
        last_health_check_at: None,
        last_health_error: None,
        consecutive_health_failures: 0,
        health_metadata: None,
        metrics_enabled: true,
        default_backup_provisioned: false,
        container_name: None,
        created_by_user_id: None,
        continuous_archive_s3_source_id: None,
        continuous_archive_pinned_at: None,
        workload_mode: Default::default(),
        log_ingest_lines_per_sec: None,
        log_ingest_kib_per_sec: None,
        healthcheck_interval_secs: None,
        healthcheck_start_interval_secs: None,
        healthcheck_start_period_secs: None,
        healthcheck_timeout_secs: None,
        healthcheck_retries: None,
        claim_token: None,
        claim_heartbeat_at: None,
        requested_members: None,
    }
}

fn polled(cpu_percent: Option<f64>, cpu_limit: Option<CpuLimit>) -> PolledContainerStats {
    PolledContainerStats {
        sample: crate::services::ContainerStatsSample {
            role: "primary".to_string(),
            container_name: "service-postgres".to_string(),
            cpu_percent,
            memory_usage_bytes: Some(8_870_000_000),
            memory_limit_bytes: Some(34_359_738_368),
            memory_percent: Some(25.8),
            online_cpus: Some(16),
            unavailable_reason: None,
        },
        cpu_limit,
    }
}

fn point_value(points: &[MetricPoint], name: &str) -> Option<f64> {
    points.iter().find(|p| p.name == name).map(|p| p.value)
}

/// A capped container records cores used (Docker's 100 == one core), the
/// share of its limit and the limit itself, from one tick, so the tile
/// can read "0.68 / 6 cores" and alerts threshold the share of the limit.
#[test]
fn capped_container_records_cores_utilization_and_limit() {
    let points = container_metric_points(
        &running_service(),
        &[polled(Some(68.1), Some(CpuLimit::Cores(6.0)))],
        Utc::now(),
    );

    assert_eq!(point_value(&points, "container.cpu_percent"), Some(68.1));
    let utilization =
        point_value(&points, "container.cpu_utilization_percent").expect("utilization is recorded");
    assert!((utilization - 11.35).abs() < 1e-9, "{utilization}");
    assert_eq!(point_value(&points, "container.cpu_limit_cores"), Some(6.0));
    assert_eq!(
        point_value(&points, "container.memory_used_bytes"),
        Some(8_870_000_000.0)
    );
    for point in &points {
        assert!(matches!(point.source_kind, SourceKind::Database));
        assert_eq!(point.source_id, 7);
        // No new label keys: one series per container, as before.
        let mut keys: Vec<&str> = point.labels.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["container_name", "role"]);
    }
}

/// Uncapped, utilization is against the host's cores and the limit is
/// recorded as 0, so a removed cap replaces the old value in the latest
/// values instead of lingering there.
#[test]
fn uncapped_container_records_a_zero_limit() {
    let points = container_metric_points(
        &running_service(),
        &[polled(Some(80.0), Some(CpuLimit::Unlimited))],
        Utc::now(),
    );

    assert_eq!(
        point_value(&points, "container.cpu_utilization_percent"),
        Some(5.0)
    );
    assert_eq!(point_value(&points, "container.cpu_limit_cores"), Some(0.0));
}

/// The first tick (no rate yet) and an unknown limit record no CPU
/// utilization, never a zero or a host-relative guess; memory still is.
#[test]
fn first_tick_and_unknown_limit_record_no_cpu_utilization() {
    let first = container_metric_points(
        &running_service(),
        &[polled(None, Some(CpuLimit::Cores(6.0)))],
        Utc::now(),
    );
    assert_eq!(point_value(&first, "container.cpu_percent"), None);
    assert_eq!(
        point_value(&first, "container.cpu_utilization_percent"),
        None
    );
    assert!(point_value(&first, "container.memory_used_bytes").is_some());

    let unknown =
        container_metric_points(&running_service(), &[polled(Some(68.1), None)], Utc::now());
    assert_eq!(point_value(&unknown, "container.cpu_percent"), Some(68.1));
    assert_eq!(
        point_value(&unknown, "container.cpu_utilization_percent"),
        None
    );
    assert_eq!(point_value(&unknown, "container.cpu_limit_cores"), None);
}

fn member(
    name: &str,
    cpu_percent: Option<f64>,
    cpu_limit: Option<CpuLimit>,
) -> PolledContainerStats {
    let mut stats = polled(cpu_percent, cpu_limit);
    stats.sample.container_name = name.to_string();
    stats
}

fn unlabelled_value(points: &[MetricPoint], name: &str) -> Option<f64> {
    points
        .iter()
        .find(|p| p.name == name && p.labels.is_empty())
        .map(|p| p.value)
}

/// A cluster whose members have different caps gets one unlabelled limit
/// and share: the busiest member's own, from one tick. The tile never
/// pairs one member's usage with another member's cap.
#[test]
fn cluster_records_its_busiest_member_as_the_service_reading() {
    let points = container_metric_points(
        &running_service(),
        &[
            member("member-0", Some(150.0), Some(CpuLimit::Cores(2.0))),
            member("member-1", Some(30.0), Some(CpuLimit::Cores(4.0))),
        ],
        Utc::now(),
    );

    // member-0: 1.5 of its 2 cores (75%), busier than 0.3 of 4 (7.5%).
    assert_eq!(
        unlabelled_value(&points, "container.cluster_cpu_percent"),
        Some(150.0)
    );
    assert_eq!(
        unlabelled_value(&points, "container.cpu_limit_cores"),
        Some(2.0)
    );
    assert_eq!(
        unlabelled_value(&points, "container.cpu_utilization_percent"),
        Some(75.0)
    );
    // Per-member series are still recorded under their labels.
    let labelled_cpu = points
        .iter()
        .filter(|p| p.name == "container.cpu_percent" && !p.labels.is_empty())
        .count();
    assert_eq!(labelled_cpu, 2);
}

/// Every `container.cpu_percent` row recorded before the service-wide
/// reading existed is labelled per member. A chart follows the series
/// with the fewest label keys, so an unlabelled `cpu_percent` would hide
/// that history from cluster charts until it aged out of retention.
#[test]
fn cluster_cpu_percent_stays_labelled_so_its_history_still_charts() {
    let capped = Some(CpuLimit::Cores(2.0));
    let points = container_metric_points(
        &running_service(),
        &[
            member("member-0", Some(150.0), capped),
            member("member-1", Some(30.0), capped),
        ],
        Utc::now(),
    );
    assert!(points
        .iter()
        .filter(|p| p.name == "container.cpu_percent")
        .all(|p| p.labels.len() == 2));
    assert_eq!(unlabelled_value(&points, "container.cpu_percent"), None);
}

/// The service reading never sums members, so a threshold keeps one
/// container's meaning: three members at 0.5 of 2 cores read 25%, not
/// 1.5 cores' worth.
#[test]
fn cluster_reading_does_not_grow_with_member_count() {
    let capped = Some(CpuLimit::Cores(2.0));
    let busiest = busiest_member(&[
        member("member-0", Some(50.0), capped),
        member("member-1", Some(50.0), capped),
        member("member-2", Some(50.0), capped),
    ])
    .expect("every member reported");
    assert_eq!(busiest.utilization_percent, 25.0);
    assert_eq!(busiest.limit_cores, 2.0);
}

/// A stopped or unreadable member is left out: the surviving members keep
/// the service reading current every tick, so an older reading never
/// stays "latest" while the cluster runs degraded, and a survivor
/// saturating after failover reaches the alert.
#[test]
fn a_down_member_does_not_freeze_the_service_reading() {
    let capped = Some(CpuLimit::Cores(2.0));
    let points = container_metric_points(
        &running_service(),
        &[
            member("member-0", Some(190.0), capped),
            member("member-1", None, None),
        ],
        Utc::now(),
    );
    assert_eq!(
        unlabelled_value(&points, "container.cpu_utilization_percent"),
        Some(95.0)
    );

    // A member with a rate but no known limit is left out too.
    let busiest = busiest_member(&[
        member("member-0", Some(20.0), capped),
        member("member-1", Some(150.0), None),
    ])
    .expect("member-0 is complete");
    assert_eq!(busiest.utilization_percent, 10.0);
}

/// An uncapped busiest member still has its own cores recorded for the
/// service, so the tile shows them rather than any member's usage beside
/// a zero limit.
#[test]
fn an_uncapped_busiest_member_records_its_own_cores() {
    let points = container_metric_points(
        &running_service(),
        &[
            member("member-0", Some(50.0), Some(CpuLimit::Cores(2.0))),
            member("member-1", Some(800.0), Some(CpuLimit::Unlimited)),
        ],
        Utc::now(),
    );
    assert_eq!(
        unlabelled_value(&points, "container.cluster_cpu_percent"),
        Some(800.0)
    );
    assert_eq!(
        unlabelled_value(&points, "container.cpu_limit_cores"),
        Some(0.0)
    );
}

#[test]
fn an_uncapped_busiest_member_reads_a_zero_limit() {
    let busiest = busiest_member(&[
        member("member-0", Some(50.0), Some(CpuLimit::Cores(2.0))),
        member("member-1", Some(800.0), Some(CpuLimit::Unlimited)),
    ])
    .expect("both members reported");
    // member-1: 8 cores of the host's 16 (50%), busier than 0.5 of 2 (25%).
    assert_eq!(busiest.cpu_percent, 800.0);
    assert_eq!(busiest.limit_cores, 0.0);
    assert_eq!(busiest.utilization_percent, 50.0);
}

/// Nothing when no member reported a rate and a limit, and nothing for a
/// single container, whose own series already pair up.
#[test]
fn no_service_reading_without_a_complete_member_or_for_one_container() {
    let capped = Some(CpuLimit::Cores(2.0));
    assert_eq!(
        busiest_member(&[
            member("member-0", None, capped),
            member("member-1", Some(20.0), None)
        ]),
        None
    );
    assert_eq!(
        busiest_member(&[member("member-0", Some(50.0), capped)]),
        None
    );

    let single = container_metric_points(
        &running_service(),
        &[member("member-0", Some(50.0), capped)],
        Utc::now(),
    );
    assert!(single.iter().all(|p| !p.labels.is_empty()));
}

/// A sampler whose future is dropped mid-pass (a manual check whose
/// client disconnected) leaves the service's baselines in place.
#[tokio::test]
async fn a_dropped_sampler_keeps_the_service_baselines() {
    let store = StatsBaselines::default();
    store.for_service(7).await.lock().await.insert(
        "service-postgres".into(),
        ContainerStatsBaseline::seeded_for_test(),
    );

    let handle = store.for_service(7).await;
    let sampler = async {
        let _baselines = handle.lock().await;
        std::future::pending::<()>().await;
    };
    assert!(tokio::time::timeout(Duration::from_millis(10), sampler)
        .await
        .is_err());

    let baselines = store.for_service(7).await;
    assert!(baselines.lock().await.contains_key("service-postgres"));
}

/// Samplers of one service share its lock and take turns; another
/// service is not blocked by it.
#[tokio::test]
async fn samplers_of_one_service_share_its_lock() {
    let store = StatsBaselines::default();
    let a = store.for_service(7).await;
    let b = store.for_service(7).await;
    assert!(Arc::ptr_eq(&a, &b));

    let _held = a.lock().await;
    assert!(b.try_lock().is_err());
    let other = store.for_service(8).await;
    assert!(other.try_lock().is_ok());
}

#[tokio::test]
async fn baselines_of_unsampled_services_are_dropped() {
    let store = StatsBaselines::default();
    store.for_service(7).await;
    store.for_service(8).await;

    store.retain(&[7].into_iter().collect()).await;

    assert_eq!(store.services.lock().await.len(), 1);
    assert!(store.services.lock().await.contains_key(&7));
}

/// Only running services with metrics on are sampled, on this host or on a
/// worker (through its agent); every other service's baselines are pruned
/// each cycle.
#[test]
fn only_running_services_with_metrics_are_sampled() {
    assert!(samples_container_metrics(&running_service()));
    let on_worker = external_services::Model {
        node_id: Some(3),
        ..running_service()
    };
    assert!(samples_container_metrics(&on_worker));
    let stopped = external_services::Model {
        status: "stopped".to_string(),
        ..running_service()
    };
    let metrics_off = external_services::Model {
        metrics_enabled: false,
        ..running_service()
    };
    for service in [stopped, metrics_off] {
        assert!(!samples_container_metrics(&service));
    }
}

#[test]
fn running_services_are_probed() {
    assert_eq!(lifecycle_probe("running"), LifecycleProbe::Probe);
}

/// A service that is still being created must not produce a failed check:
/// that is what made a brand-new Redis read "Down" with "failed 1 check
/// ... status is 'pending'" and then sit at 50% uptime.
#[test]
fn provisioning_and_stopped_services_are_not_checks() {
    for status in [
        "pending",
        "creating",
        "starting",
        "restarting",
        "stopping",
        "stopped",
    ] {
        assert_eq!(
            lifecycle_probe(status),
            LifecycleProbe::NotApplicable,
            "status '{status}' must not count as a failed check"
        );
    }
}

/// F-ha-20: only a running Postgres cluster found down is checked for a
/// primary that takes no writes; anything else ends such an episode.
#[test]
fn only_a_running_postgres_cluster_found_down_is_checked_for_an_unwritable_primary() {
    let mut cluster = running_service();
    cluster.topology = "cluster".to_string();
    assert!(checks_for_unwritable_primary(
        &cluster,
        HealthProbeStatus::Down
    ));
    assert!(!checks_for_unwritable_primary(
        &cluster,
        HealthProbeStatus::Degraded
    ));
    assert!(!checks_for_unwritable_primary(
        &cluster,
        HealthProbeStatus::Operational
    ));

    let mut stopped = cluster.clone();
    stopped.status = "stopped".to_string();
    assert!(!checks_for_unwritable_primary(
        &stopped,
        HealthProbeStatus::Down
    ));

    let mut redis = cluster.clone();
    redis.service_type = "redis".to_string();
    assert!(!checks_for_unwritable_primary(
        &redis,
        HealthProbeStatus::Down
    ));

    assert!(!checks_for_unwritable_primary(
        &running_service(),
        HealthProbeStatus::Down
    ));
}

fn member_watch_with(down: bool) -> ClusterMemberWatchReport {
    use crate::services::{DownMember, MemberRestartOutcome};
    ClusterMemberWatchReport {
        down: down
            .then(|| DownMember {
                member_id: 1,
                container_name: "postgres-orders-monitor".to_string(),
                role: "monitor".to_string(),
                node_id: None,
                state: "exited (exit code 255)".to_string(),
                outcome: MemberRestartOutcome::Started { attempt: 1 },
            })
            .into_iter()
            .collect(),
        recovered: Vec::new(),
    }
}

/// Regression: a cluster whose monitor container had exited kept an
/// operational-looking record. A member found down makes the verdict at
/// least degraded, and the health history says which member and what Temps
/// did about it.
#[test]
fn a_member_found_down_degrades_the_cluster_verdict() {
    let (status, message) = with_member_watch(
        HealthProbeStatus::Operational,
        None,
        &member_watch_with(true),
    );
    assert_eq!(status, HealthProbeStatus::Degraded);
    let message = message.expect("a message");
    assert!(
        message.starts_with("cluster member 'postgres-orders-monitor' (monitor) was not running"),
        "{message}"
    );
    assert!(message.contains("Temps started it again"), "{message}");

    let (status, message) = with_member_watch(
        HealthProbeStatus::Down,
        Some("monitor connection refused".to_string()),
        &member_watch_with(true),
    );
    assert_eq!(status, HealthProbeStatus::Down);
    assert!(
        message
            .as_deref()
            .is_some_and(|m| m.ends_with("; monitor connection refused")),
        "{message:?}"
    );
}

/// CodeRabbit on #2267: a cluster read while a member restart holds it
/// (`restarting`) kept its outage alarm; clearing the verdict there would
/// resolve the alarm and reset the failure count with no probe succeeding.
/// Provisioning and stopped services are still cleared.
#[test]
fn a_member_restart_claim_keeps_the_health_verdict() {
    assert_eq!(
        lifecycle_probe(MEMBER_RESTART_CLAIM_STATUS),
        LifecycleProbe::NotApplicable
    );
    assert!(!clears_health_verdict(MEMBER_RESTART_CLAIM_STATUS));
    for status in ["pending", "creating", "starting", "stopping", "stopped"] {
        assert!(clears_health_verdict(status), "{status}");
    }
}

/// Greptile on #2267: the member watch ran inside the health check, and
/// the cycle waits for every service, so a slow cluster delayed every other
/// service's checks and alerts. It runs on its own task, one per cluster
/// at a time, and the check uses its last finished report.
#[test]
fn one_member_watch_runs_per_cluster_and_its_report_is_kept() {
    let watches = Arc::new(MemberWatches::default());
    let run = watches.try_start(7).expect("no watch is running");
    assert!(watches.try_start(7).is_none(), "one at a time per cluster");
    assert!(watches.try_start(8).is_some(), "clusters are independent");
    assert_eq!(watches.latest(7), ClusterMemberWatchReport::default());

    run.finish(member_watch_with(true));
    assert_eq!(watches.latest(7), member_watch_with(true));
    let again = watches
        .try_start(7)
        .expect("the finished watch released it");

    // A watch that panics still releases its cluster.
    let panicked = std::thread::spawn(move || {
        let _run = again;
        panic!("watch failed");
    })
    .join();
    assert!(panicked.is_err());
    assert!(watches.try_start(7).is_some());

    watches.retain(&std::collections::HashSet::from([8]));
    assert_eq!(watches.latest(7), ClusterMemberWatchReport::default());
}

/// Greptile and CodeRabbit on #2267: a cluster read as `restarting` had its
/// member report dropped by the end of the same cycle, although its watch
/// published it during that cycle; the next check then lost the restart.
#[test]
fn reports_of_clusters_a_member_restart_holds_are_kept() {
    let cluster = |id: i32, topology: &str, status: &str| {
        let mut service = running_service();
        service.id = id;
        service.topology = topology.to_string();
        service.status = status.to_string();
        service
    };
    let watched = member_watched_clusters(&[
        cluster(1, "cluster", "running"),
        cluster(2, "cluster", MEMBER_RESTART_CLAIM_STATUS),
        cluster(3, "cluster", "stopped"),
        cluster(4, "cluster", "starting"),
        cluster(5, "standalone", "running"),
    ]);
    assert_eq!(watched, std::collections::HashSet::from([1, 2]));
}

#[test]
fn a_watch_that_found_nothing_leaves_the_verdict_alone() {
    let (status, message) = with_member_watch(
        HealthProbeStatus::Operational,
        None,
        &member_watch_with(false),
    );
    assert_eq!(status, HealthProbeStatus::Operational);
    assert_eq!(message, None);
}

#[test]
fn failed_and_unknown_services_are_down() {
    assert_eq!(lifecycle_probe("failed"), LifecycleProbe::Down);
    assert_eq!(lifecycle_probe("something-new"), LifecycleProbe::Down);
}

fn binlog_source(updated_at: chrono::DateTime<Utc>) -> s3_sources::Model {
    s3_sources::Model {
        id: 4,
        name: "archive".to_string(),
        bucket_name: "b".to_string(),
        region: "us-east-1".to_string(),
        endpoint: None,
        bucket_path: "fleet".to_string(),
        access_key_id: String::new(),
        secret_key: String::new(),
        session_token: None,
        credentials_expire_at: None,
        force_path_style: Some(true),
        is_default: false,
        managed_by_cloud: false,
        lifecycle_reconcile_failed_at: None,
        lifecycle_reconcile_generation: 0,
        worker_credentials: s3_sources::WORKER_CREDENTIALS_SCOPED.to_string(),
        created_at: updated_at,
        updated_at,
        backing_service_id: None,
    }
}

/// A worker MariaDB's binary-log credential is reused only for exactly
/// what it was minted for: the same source, unchanged, the same bucket
/// and prefix (the service's name), the same node.
#[test]
fn a_binlog_credential_is_reused_only_for_what_it_was_minted_for() {
    let now = Utc::now();
    let source = binlog_source(now);
    let grant = BinlogCredentialGrant::of("shop", 2, &source);
    assert_eq!(grant.prefix, "fleet/external_services/mariadb/shop/binlog/");
    assert_eq!(grant, BinlogCredentialGrant::of("shop", 2, &source));
    assert_ne!(
        grant,
        BinlogCredentialGrant::of("shop", 3, &source),
        "another node"
    );
    let edited = binlog_source(now + chrono::Duration::seconds(1));
    assert_ne!(
        grant,
        BinlogCredentialGrant::of("shop", 2, &edited),
        "an edited source"
    );
    let moved = s3_sources::Model {
        bucket_name: "other".to_string(),
        ..source.clone()
    };
    assert_ne!(
        grant,
        BinlogCredentialGrant::of("shop", 2, &moved),
        "another bucket"
    );
    assert_ne!(
        grant,
        BinlogCredentialGrant::of("renamed", 2, &source),
        "a renamed service"
    );
}

/// A scoped credential is reused for the refresh interval, cut short
/// before its own expiry; a full one, or one about to expire, never.
#[test]
fn a_binlog_credential_is_reused_within_its_lifetime_only() {
    use crate::worker_s3_scope::{WorkerCredentialScope, ARCHIVE_CREDENTIAL_REFRESH_INTERVAL};
    let now = Utc::now();
    let scoped = |expires_at| WorkerCredentialScope::Scoped {
        minted_by: "sts",
        expires_at,
    };
    assert_eq!(
        binlog_credential_reuse_window(&scoped(None), now),
        Some(ARCHIVE_CREDENTIAL_REFRESH_INTERVAL)
    );
    assert_eq!(
        binlog_credential_reuse_window(&scoped(Some(now + chrono::Duration::hours(24))), now),
        Some(ARCHIVE_CREDENTIAL_REFRESH_INTERVAL)
    );
    assert_eq!(
        binlog_credential_reuse_window(&scoped(Some(now + chrono::Duration::hours(1))), now),
        Some(Duration::from_secs(50 * 60)),
        "a store that grants an hour"
    );
    assert_eq!(
        binlog_credential_reuse_window(&scoped(Some(now + chrono::Duration::minutes(5))), now),
        None
    );
    assert_eq!(
        binlog_credential_reuse_window(&scoped(Some(now - chrono::Duration::minutes(5))), now),
        None
    );
    assert_eq!(
        binlog_credential_reuse_window(
            &WorkerCredentialScope::Full {
                reason: "no STS".to_string()
            },
            now
        ),
        None,
        "the source's own credential is never cached"
    );
}

/// The binary-log archiver addresses a store the way its backups do: an
/// unset `force_path_style` on a hostname endpoint means path style, and an
/// explicit choice is kept.
#[test]
fn binlog_uploads_treat_an_unset_path_style_as_every_other_client_does() {
    let encryption = temps_core::EncryptionService::new(
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    )
    .unwrap();
    let mut source = binlog_source(Utc::now());
    source.access_key_id = encryption.encrypt_string("access").unwrap();
    source.secret_key = encryption.encrypt_string("secret").unwrap();
    source.endpoint = Some("http://objects.example.internal:9000".to_string());

    source.force_path_style = None;
    let creds = s3_credentials_from_source(&encryption, &source).unwrap();
    assert!(creds.force_path_style);
    assert_eq!(creds.access_key_id, "access");

    source.force_path_style = Some(false);
    let creds = s3_credentials_from_source(&encryption, &source).unwrap();
    assert!(!creds.force_path_style);
}

/// A drop that failed this check degrades the verdict and says which member
/// and why; a check with no failed drop leaves the verdict alone, so a drop
/// that succeeds later clears it.
#[test]
fn a_failed_drop_degrades_the_verdict_until_it_succeeds() {
    let failed = [FailedDrop {
        member: "postgres-orders-1".to_string(),
        error: "pg_autoctl drop node did not finish within 30s".to_string(),
    }];
    let (status, message) = with_failed_drops(HealthProbeStatus::Operational, None, &failed);
    assert_eq!(status, HealthProbeStatus::Degraded);
    let message = message.expect("it explains itself");
    assert!(message.contains("postgres-orders-1"), "{message}");
    assert!(message.contains("did not finish within 30s"), "{message}");

    // Down stays down, and the probe's own message is kept.
    let (status, message) = with_failed_drops(
        HealthProbeStatus::Down,
        Some("Cluster has no leader".to_string()),
        &failed,
    );
    assert_eq!(status, HealthProbeStatus::Down);
    assert!(message.is_some_and(|m| m.ends_with("Cluster has no leader")));

    assert_eq!(
        with_failed_drops(HealthProbeStatus::Operational, None, &[]),
        (HealthProbeStatus::Operational, None)
    );
}

/// A cluster that went down and is now failing over still has no writer:
/// that `degraded` verdict holds the outage and its alarm open. A real
/// recovery, or a cluster degraded with a writer, ends it.
#[test]
fn a_failover_without_a_writer_does_not_end_the_outage() {
    let failing_over = format!(
        "{} Node states: node-2 (prepare_promotion).",
        crate::services::FAILOVER_WITHOUT_WRITER
    );
    assert!(!ends_outage(
        HealthProbeStatus::Degraded,
        Some(&failing_over)
    ));
    // Still recognised once a lost member's note leads the message.
    let wrapped = format!("Degraded: 1 of 2 data members lost (postgres-orders-1). {failing_over}");
    assert!(!ends_outage(HealthProbeStatus::Degraded, Some(&wrapped)));
    assert!(!ends_outage(HealthProbeStatus::Down, None));

    assert!(ends_outage(HealthProbeStatus::Operational, None));
    assert!(ends_outage(
        HealthProbeStatus::Degraded,
        Some("Cluster is unprotected: node-2 (catchingup).")
    ));
}

fn probe_result(consecutive_failures: i32) -> HealthResult {
    HealthResult {
        status: HealthProbeStatus::Down.as_str().to_string(),
        error_message: Some("connection refused".to_string()),
        consecutive_failures,
        metadata: None,
        checked_at: Utc::now(),
    }
}

/// CodeRabbit on #2287: a cycle that read a lost service with counter 0,
/// then wrote after a restore raised it to the alert threshold, put `1`
/// back, so the next healthy probe never closed the lost-node alarm. The
/// write lands only while the counter is still the one the cycle read.
#[tokio::test]
async fn a_health_result_is_dropped_when_the_counter_changed_since_it_was_read() {
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 0,
            }])
            .into_connection(),
    );
    let stored = write_health_result(
        db.as_ref(),
        7,
        0,
        "unavailable",
        chrono::Utc::now(),
        &probe_result(1),
    )
    .await
    .expect("write runs");
    assert!(!stored, "the restore's counter is kept");

    let log = Arc::try_unwrap(db)
        .expect("only this test holds the database")
        .into_transaction_log();
    let sql = log[0]
        .statements()
        .iter()
        .map(|stmt| format!("{} {:?}", stmt.sql, stmt.values))
        .collect::<Vec<_>>()
        .join("\n");
    let filter = sql.split("WHERE").nth(1).unwrap_or_default();
    assert!(
        filter.contains("\"consecutive_health_failures\" = $"),
        "compare-and-set on the counter read: {sql}"
    );
    assert!(
        filter.contains("\"status\" = $") && sql.contains("unavailable"),
        "and on the lifecycle status the check decided on: {sql}"
    );
    assert!(
        filter.contains("\"updated_at\" = $"),
        "and on the row version it read: {sql}"
    );
}

#[tokio::test]
async fn a_health_result_is_stored_when_the_counter_is_unchanged() {
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .into_connection();
    assert!(
        write_health_result(&db, 7, 2, "running", chrono::Utc::now(), &probe_result(3))
            .await
            .expect("write runs")
    );
}

/// Greptile on #2287: a background and an on-demand check of one service
/// share its lock, so they cannot interleave their read, alarm and write of
/// the failure counter. Other services are not held up.
#[tokio::test]
async fn checks_of_one_service_share_its_lock() {
    let locks = ServiceCheckLocks::default();
    let first = locks.for_service(7).await;
    let held = first.lock().await;
    let again = locks.for_service(7).await;
    assert!(again.try_lock().is_err(), "a second check of 7 waits");
    assert!(locks.for_service(8).await.try_lock().is_ok());

    // A held lock outlives a cycle that no longer lists its service.
    locks.retain(&std::collections::HashSet::new()).await;
    assert!(locks.for_service(7).await.try_lock().is_err());
    drop(held);
    drop((first, again));
    locks.retain(&std::collections::HashSet::new()).await;
    assert!(locks.services.lock().await.is_empty());
}

#[tokio::test]
async fn the_failure_count_is_read_fresh_and_a_deleted_service_has_none() {
    use sea_orm::{DatabaseBackend, MockDatabase};
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![std::collections::BTreeMap::from([(
            "consecutive_health_failures".to_string(),
            sea_orm::Value::Int(Some(4)),
        )])]])
        .append_query_results([Vec::<std::collections::BTreeMap<String, sea_orm::Value>>::new()])
        .into_connection();
    assert_eq!(
        current_health_failures(&db, 7).await.expect("read"),
        Some(4)
    );
    assert_eq!(current_health_failures(&db, 7).await.expect("read"), None);
}

struct NoNotifications;

#[async_trait::async_trait]
impl temps_core::notifications::NotificationService for NoNotifications {
    async fn send_notification(
        &self,
        _notification: temps_core::notifications::NotificationData,
    ) -> Result<(), temps_core::notifications::NotificationError> {
        Ok(())
    }
    async fn send_email(
        &self,
        _message: temps_core::notifications::EmailMessage,
    ) -> Result<(), temps_core::notifications::NotificationError> {
        Ok(())
    }
    async fn is_configured(&self) -> Result<bool, temps_core::notifications::NotificationError> {
        Ok(false)
    }
}

struct NoQueue;

#[async_trait::async_trait]
impl temps_core::JobQueue for NoQueue {
    async fn send(&self, _job: temps_core::Job) -> Result<(), temps_core::QueueError> {
        Ok(())
    }
    fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
        unimplemented!("not needed for these tests")
    }
}

/// A monitor over `db` that never reaches Docker.
fn monitor_over(db: Arc<sea_orm::DatabaseConnection>) -> ExternalServiceHealthMonitor {
    let encryption = Arc::new(EncryptionService::new_from_password("health-monitor-test"));
    let docker = Arc::new(temps_core::DockerHandle::disabled(
        "control-plane",
        "health monitor test",
    ));
    let manager = Arc::new(ExternalServiceManager::new_with_handle(
        db.clone(),
        encryption.clone(),
        docker.clone(),
        false,
        Arc::new(temps_dns::DnsRegistry::new(db.clone())),
    ));
    let alarms = Arc::new(AlarmService::new(
        db.clone(),
        Arc::new(NoNotifications),
        Arc::new(NoQueue),
    ));
    ExternalServiceHealthMonitor::new(
        db,
        manager,
        alarms,
        ExternalServiceHealthConfig::default(),
        docker,
        encryption,
        Arc::new(temps_core::NoopAuditLogger),
    )
}

/// CodeRabbit on #2287: the cycle's snapshot is read before the check waits
/// for the service's lock. The check decides on the row read under the
/// lock: a service restored or stopped meanwhile is not recorded `Down`
/// from its old status.
#[tokio::test]
async fn a_check_decides_on_the_row_read_under_its_lock() {
    use sea_orm::{DatabaseBackend, MockDatabase};
    let mut stopped = running_service();
    stopped.status = "stopped".to_string();
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![stopped]])
            .into_connection(),
    );
    let monitor = monitor_over(db.clone());
    let mut snapshot = running_service();
    snapshot.status = "unavailable".to_string();

    monitor
        .check_service(&snapshot)
        .await
        .expect("the check runs");

    drop(monitor);
    let log = Arc::try_unwrap(db)
        .unwrap_or_else(|_| panic!("db still has owners"))
        .into_transaction_log();
    assert_eq!(log.len(), 1, "only the reload: {log:?}");
    assert!(
        !format!("{log:?}").contains("INSERT"),
        "no Down result was recorded from the snapshot: {log:?}"
    );
}

/// A service deleted before its check got the lock is not checked.
#[tokio::test]
async fn a_service_deleted_before_its_check_is_skipped() {
    use sea_orm::{DatabaseBackend, MockDatabase};
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<external_services::Model>::new()])
            .into_connection(),
    );
    let monitor = monitor_over(db);
    monitor
        .check_service(&running_service())
        .await
        .expect("nothing to check");
}

/// CodeRabbit on #2287: a deleted service's down alarms (a lost-node one
/// tells the operator to delete it) are closed after the deletion, matched
/// by the service ID they recorded.
#[tokio::test]
async fn a_deleted_service_has_its_down_alarms_closed() {
    use sea_orm::{DatabaseBackend, MockDatabase};
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<temps_entities::alarms::Model>::new()])
            .into_connection(),
    );
    let monitor = monitor_over(db.clone());
    assert!(monitor.resolve_deleted_service_alarms(7).await);
    drop(monitor);
    let log = Arc::try_unwrap(db)
        .unwrap_or_else(|_| panic!("db still has owners"))
        .into_transaction_log();
    let sql = format!("{log:?}");
    assert!(
        sql.contains("metadata->>'service_id'") && sql.contains("external_service_down"),
        "{sql}"
    );
}

/// CodeRabbit on #2287: a result dropped because the service changed under
/// its check must not reach the uptime history either: the history row is
/// written only after the result was stored.
#[tokio::test]
async fn a_dropped_result_writes_no_history() {
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
    let mut lost = running_service();
    lost.status = "unavailable".to_string();
    lost.metrics_enabled = false;
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            // The row read under the lock, then the counter read.
            .append_query_results([vec![lost.clone()]])
            .append_query_results([vec![std::collections::BTreeMap::from([(
                "consecutive_health_failures".to_string(),
                sea_orm::Value::Int(Some(0)),
            )])]])
            // The compare-and-set finds the service changed.
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 0,
            }])
            .into_connection(),
    );
    let monitor = monitor_over(db.clone());
    monitor.check_service(&lost).await.expect("the check runs");
    drop(monitor);
    let log = Arc::try_unwrap(db)
        .unwrap_or_else(|_| panic!("db still has owners"))
        .into_transaction_log();
    let sql = format!("{log:?}");
    assert!(sql.contains("UPDATE"), "the result was offered: {sql}");
    assert!(
        !sql.contains("external_service_health_checks"),
        "no history row for a dropped result: {sql}"
    );
}

/// The down alarms of deleted services are closed by the cycle's sweep,
/// which picks up alarms the delete could not close.
#[tokio::test]
async fn the_sweep_closes_the_down_alarms_of_deleted_services() {
    use sea_orm::{DatabaseBackend, MockDatabase};
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<temps_entities::alarms::Model>::new()])
            .into_connection(),
    );
    let monitor = monitor_over(db.clone());
    monitor.resolve_alarms_of_deleted_services().await;
    drop(monitor);
    let log = Arc::try_unwrap(db)
        .unwrap_or_else(|_| panic!("db still has owners"))
        .into_transaction_log();
    let sql = format!("{log:?}");
    assert!(
        sql.contains("\\\"service_id\\\" IS NULL")
            && sql.contains("NOT EXISTS (SELECT 1 FROM external_services")
            && sql.contains("external_service_down"),
        "only alarms naming a service that no longer exists: {sql}"
    );
}

/// CodeRabbit on #2287: a down alarm raised after a restore reset the
/// failure count is closed by the cycle once a healthy probe follows it.
#[tokio::test]
async fn the_sweep_closes_the_down_alarms_of_services_probed_healthy_since() {
    use sea_orm::{DatabaseBackend, MockDatabase};
    let now = chrono::Utc::now();
    let alarm = temps_entities::alarms::Model {
        id: 31,
        project_id: None,
        environment_id: None,
        deployment_id: None,
        container_id: None,
        service_id: Some(7),
        alarm_type: "external_service_down".to_string(),
        severity: "critical".to_string(),
        status: "firing".to_string(),
        title: "Service down".to_string(),
        message: None,
        metadata: None,
        fired_at: now,
        acknowledged_at: None,
        acknowledged_by: None,
        resolved_at: None,
        silenced_until: None,
        created_at: now,
        updated_at: now,
    };
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![alarm]])
            .append_query_results([[std::collections::BTreeMap::from([(
                "id",
                sea_orm::Value::Int(Some(31)),
            )])]])
            .into_connection(),
    );
    let monitor = monitor_over(db.clone());

    // CodeRabbit on #2287: a check of the service in progress holds its
    // lock, so the close waits for it and cannot act on a stale reading.
    {
        let lock = monitor.check_locks.for_service(7).await;
        let check = lock.lock().await;
        let sweep = monitor.resolve_alarms_of_recovered_services();
        tokio::pin!(sweep);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut sweep)
                .await
                .is_err(),
            "the close waits for the service's check"
        );
        drop(check);
        sweep.await;
    }
    drop(monitor);

    let log = Arc::try_unwrap(db)
        .unwrap_or_else(|_| panic!("db still has owners"))
        .into_transaction_log();
    let statements: Vec<String> = log
        .iter()
        .flat_map(|transaction| transaction.statements().iter().map(|s| s.sql.clone()))
        .collect();
    let values: Vec<String> = log
        .iter()
        .flat_map(|transaction| {
            transaction
                .statements()
                .iter()
                .map(|s| format!("{:?}", s.values))
        })
        .collect();
    // The read, the close, then only the resolved notification's lookup of
    // the service it names.
    assert!(statements.len() >= 2, "{statements:#?}");
    assert!(
        statements[2..]
            .iter()
            .all(|sql| sql.starts_with("SELECT") && sql.contains("FROM \"external_services\"")),
        "{statements:#?}"
    );
    for part in [
        "external_services.status = 'running'",
        "external_services.consecutive_health_failures = 0",
        "external_services.last_health_check_at > alarms.fired_at",
        "external_services.health_status IN ($",
    ] {
        assert!(
            statements[0].contains(part),
            "read {part}: {}",
            statements[0]
        );
        assert!(
            statements[1].contains("UPDATE alarms SET status") && statements[1].contains(part),
            "the close checks again: {part}: {}",
            statements[1]
        );
    }
    assert!(statements[1].contains("id IN (31)"), "{}", statements[1]);
    // Greptile on #2287: the statuses are bound, not written into the SQL.
    for (index, bound) in values.iter().take(2).enumerate() {
        assert!(
            bound.contains("operational") && bound.contains("degraded"),
            "statement {index}: {bound}"
        );
        assert!(
            !statements[index].contains("'operational'"),
            "{}",
            statements[index]
        );
    }
}

/// CodeRabbit on #2287: before a service is deleted, its open down alarms
/// record it in their metadata, so the sweep can match them once the foreign
/// key clears their `service_id`.
#[tokio::test]
async fn deleting_a_service_records_it_in_its_down_alarms_first() {
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection(),
    );
    let monitor = monitor_over(db.clone());
    assert!(monitor.prepare_service_deletion(42).await);
    drop(monitor);
    let log = Arc::try_unwrap(db)
        .unwrap_or_else(|_| panic!("db still has owners"))
        .into_transaction_log();
    let sql = format!("{log:?}");
    assert!(
        sql.contains("jsonb_set") && sql.contains("{service_id}") && sql.contains("42"),
        "{sql}"
    );
}

/// CodeRabbit on #2287: when the alarms cannot record the service, the
/// preparation reports it, so the deletion is refused instead of leaving an
/// alarm no sweep can match to the deleted service.
#[tokio::test]
async fn a_failed_preparation_refuses_the_deletion() {
    use sea_orm::{DatabaseBackend, MockDatabase};
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_errors([sea_orm::DbErr::Custom("connection reset".to_string())])
            .into_connection(),
    );
    let monitor = monitor_over(db);
    assert!(!monitor.prepare_service_deletion(42).await);
}

/// CodeRabbit on #2287, against a real database: a healthy result read
/// before a lost node was marked and restored is not stored, even though the
/// restore put the status and failure count back as the check read them.
/// The count stays at the alert threshold and the last check time is not
/// moved, so the down-alarm sweep (which needs a later healthy probe with no
/// failures) cannot close that outage's alarm on the stale result.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn a_result_read_before_a_lost_node_was_restored_is_dropped() {
    use sea_orm::{ActiveModelTrait, EntityTrait, Set};
    let database = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(database) => database,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker runtime unavailable, skipping");
            return;
        }
        Err(error) => panic!("could not create the test database: {error}"),
    };
    let db = database.connection_arc();
    let read_at = chrono::Utc::now() - chrono::Duration::minutes(5);
    let service = external_services::ActiveModel {
        name: Set("orders-db".to_string()),
        service_type: Set("postgres".to_string()),
        status: Set("running".to_string()),
        topology: Set("standalone".to_string()),
        consecutive_health_failures: Set(6),
        last_health_check_at: Set(Some(read_at)),
        created_at: Set(read_at),
        updated_at: Set(read_at),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("service");

    // Failover marks it lost, then the node's heartbeat restores it with the
    // count kept at the threshold: status and count as the check read them.
    for status in ["unavailable", "running"] {
        let mut changed: external_services::ActiveModel =
            external_services::Entity::find_by_id(service.id)
                .one(db.as_ref())
                .await
                .expect("load")
                .expect("service")
                .into();
        changed.status = Set(status.to_string());
        changed.updated_at = Set(chrono::Utc::now());
        changed.update(db.as_ref()).await.expect("lifecycle write");
    }

    let stored = write_health_result(
        db.as_ref(),
        service.id,
        6,
        "running",
        service.updated_at,
        &HealthResult {
            status: HealthProbeStatus::Operational.as_str().to_string(),
            error_message: None,
            consecutive_failures: 0,
            metadata: None,
            checked_at: chrono::Utc::now(),
        },
    )
    .await
    .expect("write runs");
    assert!(!stored, "the result predates the outage");
    let row = external_services::Entity::find_by_id(service.id)
        .one(db.as_ref())
        .await
        .expect("load")
        .expect("service");
    assert_eq!(row.consecutive_health_failures, 6);
    assert_eq!(
        row.last_health_check_at.map(|at| at.timestamp_micros()),
        Some(read_at.timestamp_micros()),
        "no healthy probe is recorded after the alarm"
    );
}

/// CodeRabbit on #2323: a check that finds a cluster not running (a Stop,
/// a member restart) ends its unwritable-primary episode, so time from
/// before never counts towards a failover once it runs again.
#[tokio::test]
async fn a_cluster_found_not_running_ends_its_unwritable_primary_episode() {
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
    let mut stopped = running_service();
    stopped.topology = "cluster".to_string();
    stopped.status = "stopped".to_string();
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![stopped.clone()]])
            .append_exec_results([
                MockExecResult::default(),
                MockExecResult::default(),
                MockExecResult::default(),
            ])
            .into_connection(),
    );
    let monitor = monitor_over(db);
    let primary = crate::services::ClusterMemberHealth {
        nodename: "app-ha-1".to_string(),
        nodehost: "app-ha-1".to_string(),
        nodeport: 5432,
        reported_state: "primary".to_string(),
        goal_state: "primary".to_string(),
        health: 0,
        seconds_since_report: 4,
        candidate_priority: 50,
        replication_quorum: true,
        sync_state: None,
        replay_lag_ms: None,
        reported_lsn: Some(1),
    };
    let report = crate::services::ClusterHealthReport {
        configured_standbys: 1,
        down_members: Vec::new(),
        data_members: Vec::new(),
        primary_app_access: None,
        primary_refusal: None,
        checked_at: Utc::now(),
        monitor_response_ms: 1,
        monitor_error: None,
        members: vec![primary],
    };
    let verdict = crate::services::UnwritablePrimaryVerdict::FailOver {
        primary: "app-ha-1".to_string(),
        standby: "app-ha-2".to_string(),
    };
    monitor.unwritable_primaries.should_ask(
        stopped.id,
        &verdict,
        &crate::services::FormationState::of(&report),
        std::time::Instant::now(),
    );
    assert_eq!(monitor.unwritable_primaries.len(), 1);

    let mut snapshot = stopped.clone();
    snapshot.status = "running".to_string();
    monitor
        .check_service(&snapshot)
        .await
        .expect("the check runs");
    assert!(monitor.unwritable_primaries.is_empty());
}
