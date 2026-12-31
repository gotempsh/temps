// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Tests of the self-updater, beside it rather than inline: with them the
//! updater's file was past the size where they move out.

use super::*;

use crate::commands::upgrade::{update_verdict, update_verdict_with, OrderingEvidence};

fn published(rfc3339: &str) -> Option<chrono::DateTime<Utc>> {
    Some(
        chrono::DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .with_timezone(&Utc),
    )
}

#[test]
fn test_implicit_downgrade_across_channels_is_refused() {
    // A nightly host switched to beta, where the newest beta predates it.
    let nightly = "v0.1.0-nightly.20261004.32a8e9c1";
    let verdict = update_verdict_with(
        nightly,
        "v0.1.0-beta.56",
        &OrderingEvidence {
            current_published_at: published("2026-10-04T03:40:00Z"),
            latest_published_at: published("2026-09-20T12:00:00Z"),
            ..OrderingEvidence::default()
        },
    );
    let err = ensure_not_implicit_downgrade(
        Some(verdict),
        UpgradeChannel::Beta,
        nightly,
        "v0.1.0-beta.56",
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("Refusing to downgrade"), "{err}");
    assert!(err.contains("'beta' channel"), "{err}");
}

#[test]
fn test_newer_beta_is_installed_over_an_older_nightly() {
    // Before the fix every `0.1.0-nightly.*` outranked every
    // `0.1.0-beta.*`, so this was refused as a downgrade.
    let nightly = "v0.1.0-nightly.20261128.4e35ef2b2";
    let verdict = update_verdict_with(
        nightly,
        "v0.1.0-beta.67",
        &OrderingEvidence {
            current_published_at: published("2026-11-28T03:40:00Z"),
            latest_published_at: published("2026-12-01T10:00:00Z"),
            ..OrderingEvidence::default()
        },
    );
    assert!(ensure_not_implicit_downgrade(
        Some(verdict),
        UpgradeChannel::Beta,
        nightly,
        "v0.1.0-beta.67",
    )
    .is_ok());
}

#[test]
fn test_release_that_cannot_be_ordered_is_refused_unless_pinned() {
    let err = ensure_not_implicit_downgrade(
        Some(update_verdict(
            "v0.1.0-beta.67",
            "v0.1.0-nightly.20261128.4e35ef2b2",
        )),
        UpgradeChannel::Nightly,
        "v0.1.0-beta.67",
        "v0.1.0-nightly.20261128.4e35ef2b2",
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("Could not establish"), "{err}");
    assert!(
        err.contains("pin v0.1.0-nightly.20261128.4e35ef2b2"),
        "{err}"
    );
}

#[test]
fn test_build_without_a_version_tag_needs_a_pinned_release() {
    // A fork's own tag, or a development build: the release may be older.
    for current in ["v2026.12-custom", "local-dev"] {
        let verdict = update_verdict(current, "v0.1.0");
        assert_eq!(verdict, UpdateVerdict::Incomparable);
        let err =
            ensure_not_implicit_downgrade(Some(verdict), UpgradeChannel::Stable, current, "v0.1.0")
                .unwrap_err()
                .to_string();
        assert!(err.contains("Could not establish"), "{err}");
        assert!(err.contains(current), "{err}");
        assert!(err.contains("pin v0.1.0"), "{err}");
        assert!(
            ensure_not_implicit_downgrade(None, UpgradeChannel::Stable, current, "v0.1.0").is_ok()
        );
    }
}

#[test]
fn test_pinned_rollback_and_real_upgrades_are_allowed() {
    assert!(ensure_not_implicit_downgrade(
        None,
        UpgradeChannel::Beta,
        "v0.1.0-nightly.20261004.32a8e9c1",
        "v0.1.0-beta.56",
    )
    .is_ok());
    assert!(ensure_not_implicit_downgrade(
        Some(update_verdict(
            "v0.1.0-nightly.20261003.6f74680e",
            "v0.1.0-nightly.20261004.32a8e9c1"
        )),
        UpgradeChannel::Nightly,
        "v0.1.0-nightly.20261003.6f74680e",
        "v0.1.0-nightly.20261004.32a8e9c1",
    )
    .is_ok());
}

#[test]
fn test_redact_dsn_strips_credentials() {
    let line = "error connecting to postgresql://app:hunter2@db:5432/temps: connection refused";
    let redacted = redact_dsn(line);
    assert!(!redacted.contains("hunter2"), "{redacted}");
    assert!(!redacted.contains("app:"), "{redacted}");
    assert!(redacted.contains("***@db:5432/temps"), "{redacted}");
}

#[test]
fn test_redact_dsn_withholds_query_and_keyword_passwords() {
    for diagnostic in [
        "connect postgres://db/app?user=app&password=private",
        "postgresql://app:private@db/app?%70assword=private",
        "postgresql://db/app?%70assword=private",
        "host=db user=app password=private",
        "host=db PASSWORD = 'private value' sslmode=require",
        "sslpassword='private value without closing quote",
        "postgres://user:private/part@db/app",
    ] {
        assert_eq!(
            redact_dsn(diagnostic),
            "[database connection details redacted]"
        );
    }
}

#[test]
fn test_redact_dsn_leaves_credential_free_lines_untouched() {
    let line = "FATAL: password authentication failed for user \"app\"";
    assert_eq!(redact_dsn(line), line);
}

#[test]
fn test_redact_dsn_leaves_url_without_userinfo_untouched() {
    let line = "fetching https://example.com/releases/latest";
    assert_eq!(redact_dsn(line), line);
}

#[test]
fn test_redact_dsn_handles_multiple_urls_in_one_line() {
    let line = "postgres://a:b@host1/db and postgres://c:d@host2/db";
    let redacted = redact_dsn(line);
    assert!(!redacted.contains("a:b"), "{redacted}");
    assert!(!redacted.contains("c:d"), "{redacted}");
    assert_eq!(
        redacted,
        "postgres://***@host1/db and postgres://***@host2/db"
    );
}

fn updater(dir: &Path, disabled_by_flag: bool, supervisor: SupervisorKind) -> BinarySelfUpdater {
    BinarySelfUpdater {
        // A path inside the temp dir: present and writable, so the write
        // check passes and the test exercises the blocker being asserted.
        binary_path: dir.join("temps"),
        data_dir: dir.to_path_buf(),
        disabled_by_flag,
        host_policy: temps_host_policy::LocalHostPolicy::unrestricted(),
        supervisor,
        systemd_restart: None,
        topology_caveat: None,
        update_status: Arc::new(UpdateStatusSlot::new()),
        state: Arc::new(RwLock::new(UpdaterState::default())),
        // Tests don't exercise the migrate subprocess, so the URL value
        // doesn't matter — it only needs to be present in the struct.
        database_url: String::new(),
        pre_migration_backup: false,
        public_listeners: Vec::new(),
        listeners_bound: temps_proxy::fatal_service::ListenersBound::new(),
        // No socket handoff: the capability tests cover the exit-and-restart
        // path. `handoff::capability` has the decision's own tests, and
        // `handoff` has the successor-mode and failure-path ones.
        handoff: None,
        systemd_notify: Arc::new(RwLock::new(None)),
        exit: ExitSignal::new(),
    }
}

/// Settings-backed policy for tests: enabled/disabled, channel inferred.
fn policy(enabled: bool) -> SelfUpdatePolicy {
    SelfUpdatePolicy {
        enabled,
        channel: None,
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("temps-self-update-test-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    std::fs::write(dir.join("temps"), b"#!/bin/sh\n").expect("write fake binary");
    dir
}

#[test]
fn test_flag_blocks_even_when_everything_else_is_fine() {
    let dir = temp_dir("flag");
    let cap = updater(&dir, true, SupervisorKind::Systemd).capability(&policy(true));
    assert!(!cap.can_apply);
    assert_eq!(cap.blocker, Some(SelfUpdateBlocker::DisabledByFlag));
    // The reason must say the flag cannot be cleared from the UI, or an
    // admin will hunt for a toggle that does not exist.
    assert!(cap.reason.unwrap().contains("--disable-self-update"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_flag_wins_over_settings_toggle() {
    // Both off: the flag is the one the operator cannot undo in the UI, so
    // it must be the reported blocker.
    let dir = temp_dir("flag-wins");
    let cap = updater(&dir, true, SupervisorKind::Systemd).capability(&policy(false));
    assert_eq!(cap.blocker, Some(SelfUpdateBlocker::DisabledByFlag));
    let _ = std::fs::remove_dir_all(&dir);
}

/// An updater on a host whose policy file denies `self_update` (ADR-135).
fn denied_by_host_policy(dir: &Path) -> BinarySelfUpdater {
    let mut updater = updater(dir, false, SupervisorKind::Systemd);
    updater.host_policy = temps_host_policy::LocalHostPolicy::control_plane(Arc::new(
        temps_host_policy::HostPolicy::from_denials(
            [temps_host_policy::HostCapability::SelfUpdate],
            temps_host_policy::ComposePins::default(),
        ),
    ));
    updater
}

#[test]
fn test_host_policy_blocks_and_wins_over_the_flag_and_the_setting() {
    let dir = temp_dir("host-policy");
    // Everything else allows it: the host policy alone blocks.
    let cap = denied_by_host_policy(&dir).capability(&policy(true));
    assert!(!cap.can_apply);
    assert_eq!(cap.blocker, Some(SelfUpdateBlocker::DisabledByHostPolicy));
    let reason = cap.reason.unwrap();
    assert!(reason.contains("self_update"), "{reason}");
    assert!(reason.contains("control-plane"), "{reason}");
    assert!(reason.contains("host policy"), "{reason}");

    // With the flag and the setting off too, the host policy is reported:
    // it is the one no setting and no restart without editing the file clears.
    let mut both = denied_by_host_policy(&dir);
    both.disabled_by_flag = true;
    assert_eq!(
        both.capability(&policy(false)).blocker,
        Some(SelfUpdateBlocker::DisabledByHostPolicy)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The updater is the execution site: a caller that skipped the handler's
/// check is still refused, and the same updater without the file starts.
#[test]
fn test_start_refused_by_host_policy_and_allowed_without_it() {
    let dir = temp_dir("host-policy-start");
    let err = denied_by_host_policy(&dir)
        .start(None, Some(1), &policy(true))
        .expect_err("must refuse when the host policy denies self_update");
    assert_eq!(err.blocker(), Some(SelfUpdateBlocker::DisabledByHostPolicy));
    assert_eq!(
        updater(&dir, false, SupervisorKind::Systemd)
            .capability(&policy(true))
            .blocker,
        None
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_settings_toggle_blocks() {
    let dir = temp_dir("setting");
    let cap = updater(&dir, false, SupervisorKind::Systemd).capability(&policy(false));
    assert!(!cap.can_apply);
    assert_eq!(cap.blocker, Some(SelfUpdateBlocker::DisabledBySetting));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_container_installs_with_a_caveat_instead_of_being_refused() {
    let dir = temp_dir("container");
    let cap = updater(&dir, false, SupervisorKind::Container).capability(&policy(true));
    // The operator asked for the binary to be updated; a container is a
    // reason to warn, not to refuse.
    assert!(cap.can_apply, "blocked by {:?}", cap.blocker);
    assert_eq!(cap.restart_mode, SelfUpdateRestartMode::Manual);
    // ...but they must be told the swap does not survive a recreate.
    let caveat = cap.caveat.expect("container needs a caveat");
    assert!(
        caveat.contains("recreating") || caveat.contains("recreate"),
        "{caveat}"
    );
    // The durable fix points at the image, not `temps upgrade`.
    assert!(cap.manual_command.contains("docker"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_unsupervised_installs_without_restarting() {
    let dir = temp_dir("unsupervised");
    let cap = updater(&dir, false, SupervisorKind::None).capability(&policy(true));
    // Installing still works with no supervisor — only the restart is out
    // of reach, and that is stated rather than used as a refusal.
    assert!(cap.can_apply, "blocked by {:?}", cap.blocker);
    assert_eq!(cap.blocker, None);
    assert_eq!(cap.restart_mode, SelfUpdateRestartMode::Manual);
    let caveat = cap.caveat.expect("manual restart needs a caveat");
    assert!(caveat.contains("restart it"), "{caveat}");
    assert_eq!(cap.manual_command, "temps upgrade");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_supervised_install_restarts_automatically_and_has_no_caveat() {
    let dir = temp_dir("supervised-mode");
    let cap = updater(&dir, false, SupervisorKind::Systemd).capability(&policy(true));
    assert_eq!(cap.restart_mode, SelfUpdateRestartMode::Automatic);
    assert_eq!(cap.caveat, None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_split_topology_caveat_is_kept_alongside_the_restart_caveat() {
    let dir = temp_dir("caveats");
    let mut u = updater(&dir, false, SupervisorKind::None);
    u.topology_caveat = Some("Console only; restart the proxy too.".to_string());
    let caveat = u.capability(&policy(true)).caveat.expect("both caveats");
    assert!(caveat.contains("restart it"), "{caveat}");
    assert!(caveat.contains("restart the proxy too"), "{caveat}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_supervised_install_can_apply() {
    let dir = temp_dir("ok");
    let cap = updater(&dir, false, SupervisorKind::Systemd).capability(&policy(true));
    assert!(
        cap.can_apply,
        "blocked by {:?}: {:?}",
        cap.blocker, cap.reason
    );
    assert_eq!(cap.blocker, None);
    assert_eq!(cap.phase, SelfUpdatePhase::Idle);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_start_refused_when_disabled_reports_blocker() {
    let dir = temp_dir("start-refused");
    let err = updater(&dir, false, SupervisorKind::Systemd)
        .start(None, Some(1), &policy(false))
        .expect_err("must refuse when disabled in settings");
    assert_eq!(err.blocker(), Some(SelfUpdateBlocker::DisabledBySetting));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_start_rejects_a_bad_version_without_claiming_the_updater() {
    // A typo must fail the request outright and leave the updater free,
    // not occupy it and surface later as a background failure.
    let dir = temp_dir("bad-version");
    let updater = updater(&dir, false, SupervisorKind::Systemd);
    let err = updater
        .start(
            Some("v/../../../../../owner/repo/releases/latest".to_string()),
            Some(1),
            &policy(true),
        )
        .expect_err("must reject a traversal-shaped version");
    assert!(matches!(err, SelfUpdateError::InvalidVersion { .. }));
    assert_eq!(
        err.blocker(),
        None,
        "a bad argument is not an install blocker"
    );
    // Still idle, so a corrected retry works immediately.
    assert_eq!(
        updater.capability(&policy(true)).phase,
        SelfUpdatePhase::Idle
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_start_refused_while_another_attempt_runs() {
    let dir = temp_dir("start-busy");
    let updater = updater(&dir, false, SupervisorKind::Systemd);
    updater.set_phase(SelfUpdatePhase::Downloading, None);
    let err = updater
        .start(None, Some(1), &policy(true))
        .expect_err("must refuse a concurrent attempt");
    assert!(matches!(err, SelfUpdateError::AlreadyRunning { .. }));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_concurrent_starts_claim_the_updater_exactly_once() {
    // Two callers racing on the same updater must not both win: they
    // would share the binary, the .bak and the temp files, and can leave a
    // truncated executable behind. The claim is a test-and-set under one
    // lock, so exactly one wins however they interleave.
    let dir = temp_dir("concurrent-claim");
    let updater = Arc::new(updater(&dir, false, SupervisorKind::Systemd));

    let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let rejected = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let barrier = Arc::new(std::sync::Barrier::new(8));

    let handles: Vec<_> = (0..8)
        .map(|_| {
            let updater = updater.clone();
            let accepted = accepted.clone();
            let rejected = rejected.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                match updater.try_claim() {
                    Ok(()) => accepted.fetch_add(1, std::sync::atomic::Ordering::SeqCst),
                    Err(SelfUpdateError::AlreadyRunning { .. }) => {
                        rejected.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    }
                    Err(e) => panic!("unexpected error: {e}"),
                };
            })
        })
        .collect();
    for handle in handles {
        handle.join().expect("thread");
    }

    assert_eq!(
        accepted.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "exactly one caller may claim the updater"
    );
    assert_eq!(rejected.load(std::sync::atomic::Ordering::SeqCst), 7);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_failed_phase_does_not_block_a_retry() {
    // A previous failure must not wedge the updater — the operator has to
    // be able to try again after fixing whatever broke.
    let dir = temp_dir("retry");
    let updater = updater(&dir, false, SupervisorKind::Systemd);
    updater.set_phase(SelfUpdatePhase::Failed, Some("network down".to_string()));
    let cap = updater.capability(&policy(true));
    assert!(cap.can_apply);
    assert_eq!(cap.phase, SelfUpdatePhase::Failed);
    assert_eq!(cap.phase_error.as_deref(), Some("network down"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_pending_journal_resolves_to_succeeded_on_matching_version() {
    let dir = temp_dir("journal-ok");
    let running = current_version_tag();
    let attempt = SelfUpdateAttempt {
        from_version: "v0.0.1".to_string(),
        to_version: Some(running.clone()),
        status: SelfUpdateStatus::Pending,
        started_at: Utc::now(),
        finished_at: None,
        triggered_by_user_id: Some(3),
        error: None,
        previous_binary_path: None,
        migrations_applied: None,
        migrations_total: None,
    };
    let path = dir.join(SELF_UPDATE_JOURNAL_FILE);
    write_journal(&path, &attempt).expect("write journal");

    let resolved = updater(&dir, false, SupervisorKind::Systemd)
        .reconcile_journal()
        .expect("journal entry");
    assert_eq!(resolved.status, SelfUpdateStatus::Succeeded);
    assert!(resolved.finished_at.is_some());
    // Resolution is persisted, so a later boot doesn't redo it.
    let reread = read_journal(&path).expect("read").expect("entry");
    assert_eq!(reread.status, SelfUpdateStatus::Succeeded);
    let _ = std::fs::remove_dir_all(&dir);
}

/// An attempt that reached the running version, written by the process
/// that installed it, with where the old binary was kept.
fn pending_on_this_version(dir: &Path) -> SelfUpdateAttempt {
    let attempt = SelfUpdateAttempt {
        from_version: "v0.0.1".to_string(),
        to_version: Some(current_version_tag()),
        status: SelfUpdateStatus::Pending,
        started_at: Utc::now(),
        finished_at: None,
        triggered_by_user_id: Some(3),
        error: None,
        previous_binary_path: Some("/usr/local/bin/temps.bak".to_string()),
        migrations_applied: None,
        migrations_total: None,
    };
    write_journal(&dir.join(SELF_UPDATE_JOURNAL_FILE), &attempt).expect("write journal");
    attempt
}

/// The updater a `--role=all` process builds: it serves `listeners`.
fn serving(dir: &Path, listeners: Vec<String>) -> BinarySelfUpdater {
    let mut updater = updater(dir, false, SupervisorKind::Systemd);
    updater.public_listeners = listeners;
    let last_attempt = updater.reconcile_journal();
    updater.state.write().unwrap().last_attempt = last_attempt;
    updater
}

/// Issue #2251: booting on the new version is not a success while the
/// public ports may still not serve; the attempt waits, on disk too, so
/// a process that dies before they do is not recorded as a success.
#[test]
fn test_matching_version_waits_for_the_public_ports_before_succeeding() {
    let dir = temp_dir("journal-awaits-listeners");
    pending_on_this_version(&dir);
    let updater = serving(&dir, vec!["0.0.0.0:80".to_string()]);
    let attempt = updater.state.read().unwrap().last_attempt.clone().unwrap();
    assert_eq!(attempt.status, SelfUpdateStatus::Pending);
    assert_eq!(attempt.finished_at, None);
    let reread = read_journal(&dir.join(SELF_UPDATE_JOURNAL_FILE))
        .expect("read")
        .expect("entry");
    assert_eq!(reread.status, SelfUpdateStatus::Pending);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_public_ports_that_answer_make_the_update_succeed() {
    let dir = temp_dir("journal-listeners-up");
    pending_on_this_version(&dir);
    let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let updater = serving(&dir, vec![http.local_addr().unwrap().to_string()]);
    // This process's proxy holds it, as `ExitOnPanic` reports.
    updater.listeners_bound.mark();

    updater
        .confirm_public_listeners_within(
            std::time::Duration::from_secs(5),
            std::time::Duration::from_millis(50),
        )
        .await;

    let attempt = updater.state.read().unwrap().last_attempt.clone().unwrap();
    assert_eq!(attempt.status, SelfUpdateStatus::Succeeded);
    assert!(attempt.finished_at.is_some());
    let reread = read_journal(&dir.join(SELF_UPDATE_JOURNAL_FILE))
        .expect("read")
        .expect("entry");
    assert_eq!(reread.status, SelfUpdateStatus::Succeeded);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The issue's outage: the process runs the new version, its console
/// answers, and nothing serves the public port. The update fails, names
/// the port and says how to go back.
#[tokio::test]
async fn test_public_ports_that_never_answer_fail_the_update_with_a_rollback() {
    let dir = temp_dir("journal-listeners-down");
    pending_on_this_version(&dir);
    let closed = {
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        socket.local_addr().unwrap().to_string()
    };
    let updater = serving(&dir, vec![closed.clone()]);
    updater.listeners_bound.mark();

    updater
        .confirm_public_listeners_within(
            std::time::Duration::from_millis(200),
            std::time::Duration::from_millis(50),
        )
        .await;

    let attempt = updater.state.read().unwrap().last_attempt.clone().unwrap();
    assert_eq!(attempt.status, SelfUpdateStatus::Failed);
    let error = attempt.error.expect("a failure explains itself");
    assert!(error.contains(&closed), "{error}");
    // Backticks included, so a longer destination cannot pass for this one.
    let rollback = format!(
        "`sudo mv /usr/local/bin/temps.bak {}`",
        dir.join("temps").display()
    );
    assert!(error.contains(&rollback), "{error}");
    let reread = read_journal(&dir.join(SELF_UPDATE_JOURNAL_FILE))
        .expect("read")
        .expect("entry");
    assert_eq!(reread.status, SelfUpdateStatus::Failed);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A port that answers is not enough: another program on it, or the
/// startup check's short-lived bind, would answer too. Until this process's
/// proxy holds its listeners the update is not a success.
#[tokio::test]
async fn test_a_port_answered_by_something_else_does_not_make_the_update_succeed() {
    let dir = temp_dir("journal-listeners-foreign");
    pending_on_this_version(&dir);
    let foreign = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = foreign.local_addr().unwrap().to_string();
    let updater = serving(&dir, vec![address.clone()]);

    updater
        .confirm_public_listeners_within(
            std::time::Duration::from_millis(200),
            std::time::Duration::from_millis(50),
        )
        .await;

    let attempt = updater.state.read().unwrap().last_attempt.clone().unwrap();
    assert_eq!(attempt.status, SelfUpdateStatus::Failed);
    let error = attempt.error.expect("a failure explains itself");
    assert!(error.contains(&address), "{error}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A new update started while the check waits owns the journal: the
/// check's late result must not overwrite it.
#[tokio::test]
async fn test_a_newer_update_is_not_overwritten_by_a_late_check() {
    let dir = temp_dir("journal-listeners-newer");
    pending_on_this_version(&dir);
    let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let updater = serving(&dir, vec![http.local_addr().unwrap().to_string()]);
    let path = dir.join(SELF_UPDATE_JOURNAL_FILE);
    let newer = SelfUpdateAttempt {
        from_version: current_version_tag(),
        to_version: Some("v999.0.0".to_string()),
        status: SelfUpdateStatus::Pending,
        started_at: Utc::now() + chrono::Duration::seconds(5),
        finished_at: None,
        triggered_by_user_id: Some(4),
        error: None,
        previous_binary_path: None,
        migrations_applied: None,
        migrations_total: None,
    };

    let check = updater.confirm_public_listeners_within(
        std::time::Duration::from_secs(5),
        std::time::Duration::from_millis(50),
    );
    let new_update = async {
        // What `start` does before its job writes the new journal.
        updater.try_claim().expect("claim");
        write_journal(&path, &newer).expect("write the newer journal");
        // Only now does the old check get its answer.
        updater.listeners_bound.mark();
    };
    tokio::join!(check, new_update);

    let on_disk = read_journal(&path).expect("read").expect("entry");
    assert_eq!(on_disk, newer, "the newer attempt's journal must survive");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The console waits long enough for the public ports' check to report,
/// so a check still running is not shown as a server that did not return.
#[test]
fn test_the_console_waits_for_the_public_ports_check_too() {
    let dir = temp_dir("restart-budget");
    let mut updater = updater(&dir, false, SupervisorKind::Systemd);
    assert_eq!(updater.estimated_restart_secs(), ESTIMATED_RESTART_SECS);
    updater.public_listeners = vec!["0.0.0.0:80".to_string()];
    assert_eq!(
        updater.estimated_restart_secs(),
        ESTIMATED_RESTART_SECS + LISTENER_CONFIRM_DEADLINE.as_secs()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A newer update past its active phases owns the journal too. Once it has
/// swapped the binary it is `pending` and `restarting`, which is not an
/// active phase, so only its own `started_at` tells it from the attempt the
/// old check is about: the old check's late result must not replace it.
#[tokio::test]
async fn test_a_restarting_newer_update_is_not_overwritten_by_a_late_check() {
    let dir = temp_dir("journal-listeners-newer-restarting");
    pending_on_this_version(&dir);
    let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let updater = serving(&dir, vec![http.local_addr().unwrap().to_string()]);
    let path = dir.join(SELF_UPDATE_JOURNAL_FILE);
    let newer = SelfUpdateAttempt {
        from_version: current_version_tag(),
        to_version: Some("v999.0.0".to_string()),
        status: SelfUpdateStatus::Pending,
        started_at: Utc::now() + chrono::Duration::seconds(5),
        finished_at: None,
        triggered_by_user_id: Some(4),
        error: None,
        previous_binary_path: Some("/usr/local/bin/temps.bak".to_string()),
        migrations_applied: None,
        migrations_total: None,
    };

    let check = updater.confirm_public_listeners_within(
        std::time::Duration::from_secs(5),
        std::time::Duration::from_millis(50),
    );
    let newer_update = async {
        updater.try_claim().expect("claim");
        write_journal(&path, &newer).expect("write the newer journal");
        updater.state.write().unwrap().last_attempt = Some(newer.clone());
        // Swapped and about to exit: no longer an active phase.
        updater.set_phase(SelfUpdatePhase::Restarting, None);
        updater.listeners_bound.mark();
    };
    tokio::join!(check, newer_update);

    let on_disk = read_journal(&path).expect("read").expect("entry");
    assert_eq!(on_disk, newer, "the newer attempt's journal must survive");
    assert_eq!(
        updater.state.read().unwrap().last_attempt.as_ref(),
        Some(&newer)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Record that the check of `attempt` began `ago`, as an earlier boot did.
fn check_began(dir: &Path, attempt: &SelfUpdateAttempt, ago: chrono::Duration) {
    std::fs::write(
        dir.join(LISTENER_CHECK_FILE),
        serde_json::to_vec(&ListenerCheckStart {
            attempt_started_at: attempt.started_at,
            first_check_at: Utc::now() - ago,
        })
        .unwrap(),
    )
    .unwrap();
}

/// The window counts from the first boot on the new version, not from each
/// boot: a process that keeps dying before its ports answer must not leave
/// the update pending forever. Here earlier boots used up all but two
/// seconds of it, so this one waits only that long before failing it.
#[tokio::test]
async fn test_the_window_is_shared_by_every_boot_on_the_new_version() {
    let dir = temp_dir("journal-listeners-window");
    let attempt = pending_on_this_version(&dir);
    check_began(&dir, &attempt, chrono::Duration::seconds(178));
    let closed = {
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        socket.local_addr().unwrap().to_string()
    };
    let updater = serving(&dir, vec![closed]);

    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        updater.confirm_public_listeners_within(
            std::time::Duration::from_secs(180),
            std::time::Duration::from_secs(2),
        ),
    )
    .await
    .expect("no new 180 s window on this boot");

    let resolved = updater.state.read().unwrap().last_attempt.clone().unwrap();
    assert_eq!(resolved.status, SelfUpdateStatus::Failed);
    assert!(
        !dir.join(LISTENER_CHECK_FILE).exists(),
        "a decided attempt leaves no check record behind"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A boot that finds the window already used up fails the update before it
/// starts anything: with a port another program holds, every boot dies at
/// startup, before any check could run.
#[test]
fn test_a_boot_after_the_window_fails_the_update_before_starting() {
    let dir = temp_dir("journal-listeners-expired");
    let attempt = pending_on_this_version(&dir);
    check_began(&dir, &attempt, chrono::Duration::minutes(10));

    let updater = serving(&dir, vec!["0.0.0.0:80".to_string()]);

    let resolved = updater.state.read().unwrap().last_attempt.clone().unwrap();
    assert_eq!(resolved.status, SelfUpdateStatus::Failed);
    let error = resolved.error.expect("a failure explains itself");
    assert!(error.contains("0.0.0.0:80"), "{error}");
    assert!(
        error.contains("sudo mv /usr/local/bin/temps.bak"),
        "{error}"
    );
    let reread = read_journal(&dir.join(SELF_UPDATE_JOURNAL_FILE))
        .expect("read")
        .expect("entry");
    assert_eq!(reread.status, SelfUpdateStatus::Failed);
    assert!(!dir.join(LISTENER_CHECK_FILE).exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// The first boot records the window's start at once, not in the check
/// task: a process that dies before that task runs still uses up its share.
#[test]
fn test_the_first_boot_records_the_window_start_before_any_task_runs() {
    let dir = temp_dir("journal-listeners-first-boot");
    pending_on_this_version(&dir);
    let updater = serving(&dir, vec!["0.0.0.0:80".to_string()]);
    let attempt = updater.state.read().unwrap().last_attempt.clone().unwrap();
    assert_eq!(attempt.status, SelfUpdateStatus::Pending);
    assert!(dir.join(LISTENER_CHECK_FILE).exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// When the outcome cannot be written, the window's start is kept, so the
/// next boot retries within it instead of opening a new one.
#[tokio::test]
async fn test_the_window_start_is_kept_when_the_outcome_cannot_be_saved() {
    let dir = temp_dir("journal-listeners-unsaved");
    pending_on_this_version(&dir);
    let closed = {
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        socket.local_addr().unwrap().to_string()
    };
    let updater = serving(&dir, vec![closed]);
    // The journal cannot be replaced once a directory stands in its place.
    let journal = dir.join(SELF_UPDATE_JOURNAL_FILE);
    std::fs::remove_file(&journal).unwrap();
    std::fs::create_dir(&journal).unwrap();

    updater
        .confirm_public_listeners_within(
            std::time::Duration::from_millis(200),
            std::time::Duration::from_millis(50),
        )
        .await;

    assert!(dir.join(LISTENER_CHECK_FILE).exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_rollback_paths_are_quoted_only_when_they_need_it() {
    assert_eq!(shell_quote("/usr/local/bin/temps"), "/usr/local/bin/temps");
    assert_eq!(
        shell_quote("/opt/Temps Server/temps"),
        "'/opt/Temps Server/temps'"
    );
    assert_eq!(shell_quote("/opt/it's/temps"), r"'/opt/it'\''s/temps'");
    assert_eq!(shell_quote(""), "''");
}

/// The first boot records when the check began; a later boot reads it back.
#[test]
fn test_the_check_start_is_recorded_once_per_attempt() {
    let dir = temp_dir("journal-listeners-start");
    let attempt = pending_on_this_version(&dir);
    let updater = serving(&dir, vec!["0.0.0.0:80".to_string()]);
    let first = updater.listener_check_started(&attempt);
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert_eq!(updater.listener_check_started(&attempt), first);

    // Another attempt starts its own window.
    let other = SelfUpdateAttempt {
        started_at: attempt.started_at + chrono::Duration::seconds(1),
        ..attempt
    };
    assert!(updater.listener_check_started(&other) > first);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Nothing waits when no update is pending: a normal boot never probes.
#[tokio::test]
async fn test_no_pending_update_means_no_check() {
    let dir = temp_dir("journal-listeners-none");
    let updater = serving(&dir, vec!["127.0.0.1:1".to_string()]);
    updater
        .confirm_public_listeners_within(
            std::time::Duration::from_secs(60),
            std::time::Duration::from_secs(1),
        )
        .await;
    assert!(updater.state.read().unwrap().last_attempt.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_pending_journal_resolves_to_failed_on_version_mismatch() {
    let dir = temp_dir("journal-fail");
    let attempt = SelfUpdateAttempt {
        from_version: current_version_tag(),
        // A version we are demonstrably not running.
        to_version: Some("v999.0.0".to_string()),
        status: SelfUpdateStatus::Pending,
        started_at: Utc::now(),
        finished_at: None,
        triggered_by_user_id: None,
        error: None,
        previous_binary_path: Some("/usr/local/bin/temps.bak".to_string()),
        migrations_applied: None,
        migrations_total: None,
    };
    write_journal(&dir.join(SELF_UPDATE_JOURNAL_FILE), &attempt).expect("write journal");

    let resolved = updater(&dir, false, SupervisorKind::Systemd)
        .reconcile_journal()
        .expect("journal entry");
    assert_eq!(resolved.status, SelfUpdateStatus::Failed);
    let error = resolved.error.expect("failure must explain itself");
    assert!(error.contains("v999.0.0"), "{error}");
    // The operator needs to be told where the old binary went.
    assert!(error.contains("/usr/local/bin/temps.bak"), "{error}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_resolved_journal_is_left_alone() {
    // Already-decided attempts must not be re-resolved on every boot,
    // which would rewrite a success into a failure once the NEXT version
    // is installed.
    let dir = temp_dir("journal-stable");
    let attempt = SelfUpdateAttempt {
        from_version: "v0.0.1".to_string(),
        to_version: Some("v0.0.2".to_string()),
        status: SelfUpdateStatus::Succeeded,
        started_at: Utc::now(),
        finished_at: Some(Utc::now()),
        triggered_by_user_id: None,
        error: None,
        previous_binary_path: None,
        migrations_applied: Some(2),
        migrations_total: Some(2),
    };
    write_journal(&dir.join(SELF_UPDATE_JOURNAL_FILE), &attempt).expect("write journal");
    let resolved = updater(&dir, false, SupervisorKind::Systemd)
        .reconcile_journal()
        .expect("journal entry");
    assert_eq!(resolved.status, SelfUpdateStatus::Succeeded);
    assert_eq!(resolved.to_version.as_deref(), Some("v0.0.2"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_installed_pending_restart_survives_a_restart_on_the_old_version() {
    // The operator installed an update but has not restarted yet. Booting
    // the OLD binary must not turn that into a failure — the new binary is
    // still sitting there waiting.
    let dir = temp_dir("journal-pending-restart");
    let attempt = SelfUpdateAttempt {
        from_version: current_version_tag(),
        to_version: Some("v999.0.0".to_string()),
        status: SelfUpdateStatus::InstalledPendingRestart,
        started_at: Utc::now(),
        finished_at: Some(Utc::now()),
        triggered_by_user_id: Some(1),
        error: None,
        previous_binary_path: None,
        migrations_applied: Some(0),
        migrations_total: Some(0),
    };
    write_journal(&dir.join(SELF_UPDATE_JOURNAL_FILE), &attempt).expect("write journal");

    let resolved = updater(&dir, false, SupervisorKind::None)
        .reconcile_journal()
        .expect("journal entry");
    assert_eq!(resolved.status, SelfUpdateStatus::InstalledPendingRestart);
    assert_eq!(resolved.error, None, "waiting is not a failure");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_installed_pending_restart_resolves_once_the_new_version_boots() {
    let dir = temp_dir("journal-pending-done");
    let running = current_version_tag();
    let attempt = SelfUpdateAttempt {
        from_version: "v0.0.1".to_string(),
        to_version: Some(running.clone()),
        status: SelfUpdateStatus::InstalledPendingRestart,
        started_at: Utc::now(),
        finished_at: Some(Utc::now()),
        triggered_by_user_id: Some(1),
        error: None,
        previous_binary_path: None,
        migrations_applied: Some(1),
        migrations_total: Some(1),
    };
    write_journal(&dir.join(SELF_UPDATE_JOURNAL_FILE), &attempt).expect("write journal");

    let resolved = updater(&dir, false, SupervisorKind::None)
        .reconcile_journal()
        .expect("journal entry");
    assert_eq!(resolved.status, SelfUpdateStatus::Succeeded);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_missing_journal_is_not_an_error() {
    let dir = temp_dir("journal-absent");
    assert!(updater(&dir, false, SupervisorKind::Systemd)
        .reconcile_journal()
        .is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_corrupt_journal_degrades_instead_of_failing_startup() {
    let dir = temp_dir("journal-corrupt");
    std::fs::write(dir.join(SELF_UPDATE_JOURNAL_FILE), "{not json").expect("write");
    assert!(updater(&dir, false, SupervisorKind::Systemd)
        .reconcile_journal()
        .is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_preflight_rejects_a_binary_that_cannot_run() {
    let dir = temp_dir("preflight");
    let staged_path = dir.join("staged");
    std::fs::write(&staged_path, b"definitely not an executable").unwrap();
    // Not a valid executable — exec must fail, and the error must say the
    // running version is untouched.
    let err = preflight_staged_binary(&staged_path).expect_err("must reject");
    assert!(err.to_string().contains("left untouched"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn test_preflight_accepts_valid_binary_after_staging_handle_is_closed() {
    use std::io::Write;

    let dir = temp_dir("preflight-valid");
    let mut staged =
        create_upgrade_temp_file(&dir, ".temps-selfupdate-bin.").expect("create staged executable");
    staged
        .as_file_mut()
        .write_all(b"#!/bin/sh\n[ \"$1\" = \"--version\" ] && exit 0\nexit 1\n")
        .expect("write staged executable");

    let staged_path = seal_staged_binary(staged).expect("seal staged executable");
    preflight_staged_binary(staged_path.as_ref())
        .expect("a valid staged binary must execute after its write handle is closed");

    drop(staged_path);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn migrate_child_takes_the_backup_only_when_serve_was_started_with_it() {
    assert_eq!(
        migrate_child_args(None),
        vec!["migrate", "--yes", "--progress-format=json"]
    );
    assert_eq!(
        migrate_child_args(Some(Path::new("/srv/temps-data"))),
        vec![
            "migrate",
            "--yes",
            "--progress-format=json",
            "--pre-migration-backup",
            "--data-dir",
            "/srv/temps-data",
        ]
    );
}

#[test]
fn test_backup_keeps_the_original_in_place() {
    let dir = temp_dir("backup");
    let binary = dir.join("temps");
    let backup = backup_current_binary(&binary)
        .expect("backup")
        .expect("path");
    assert!(binary.exists(), "the original must never be moved away");
    assert!(backup.exists());
    assert_eq!(
        std::fs::read(&binary).unwrap(),
        std::fs::read(&backup).unwrap()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_post_swap_migration_error_carries_to_version_and_backup_path() {
    // This is the one failure mode that did not exist before migrations were
    // added to the update flow: a failure AFTER the binary was replaced.
    // The error must carry the `to_version` so the journal entry can record
    // what binary is now on disk (not None, which would be wrong), and the
    // `backup_path` so the operator knows how to recover.
    let err = ExecuteError::PostSwapMigration {
        to_version: "v0.2.0".to_string(),
        backup_path: Some("/usr/local/bin/temps.bak".to_string()),
        error: "migrate exited with code 1".to_string(),
        migrations_applied: Some(2),
        migrations_total: Some(5),
    };

    let msg = err.to_string();
    // Must name the version that is now on disk.
    assert!(msg.contains("v0.2.0"), "error message: {msg}");
    // Must tell the operator where the old binary is.
    assert!(msg.contains("temps.bak"), "error message: {msg}");
    // Must NOT claim the running binary was untouched.
    assert!(!msg.contains("left untouched"), "error message: {msg}");
    // Must tell the operator to run migrate themselves.
    assert!(
        msg.contains("temps migrate") || msg.contains("migrate"),
        "error message: {msg}"
    );
}

#[test]
fn test_migrating_phase_blocks_a_concurrent_trigger() {
    // `Migrating` must be active (i.e. block a second trigger) so two
    // concurrent updates can't race the migrate step against the same schema.
    let dir = temp_dir("migrating-blocks");
    let u = updater(&dir, false, SupervisorKind::Systemd);
    u.set_phase(SelfUpdatePhase::Migrating, None);
    let err = u
        .start(None, Some(1), &policy(true))
        .expect_err("must refuse while migrating");
    assert!(matches!(err, SelfUpdateError::AlreadyRunning { .. }));
    let cap = u.capability(&policy(true));
    assert_eq!(cap.phase, SelfUpdatePhase::Migrating);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_capability_reports_migration_progress_from_state() {
    // While migrating, the live progress fields should be visible in the
    // capability so the frontend can show "2 of 5 migrations applied".
    let dir = temp_dir("migration-progress");
    let u = updater(&dir, false, SupervisorKind::Systemd);
    {
        let mut state = u.state.write().expect("write lock");
        state.phase = SelfUpdatePhase::Migrating;
        state.migrations_applied = Some(2);
        state.migrations_total = Some(5);
        state.current_migration_name = Some("m20260811_add_column".to_string());
    }
    let cap = u.capability(&policy(true));
    assert_eq!(cap.phase, SelfUpdatePhase::Migrating);
    assert_eq!(cap.migrations_applied, Some(2));
    assert_eq!(cap.migrations_total, Some(5));
    assert_eq!(
        cap.current_migration_name.as_deref(),
        Some("m20260811_add_column")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_capability_says_which_path_an_update_takes_and_why() {
    // The console renders "no downtime" from this, so an install that cannot
    // hand its listeners over must say so — and name what is in the way —
    // before the operator clicks, not after a dropped connection.
    let dir = temp_dir("update-path");
    let u = updater(&dir, false, SupervisorKind::Systemd);
    let cap = u.capability(&policy(true));
    assert_eq!(cap.update_path, temps_core::SelfUpdatePath::Restart);
    assert_eq!(
        cap.handoff_blocker,
        // This fixture holds no public listeners (no handoff support), which
        // is the most fundamental obstacle of the five.
        Some(temps_core::SelfUpdateHandoffBlocker::NotServingPublicPorts)
    );
    assert!(
        cap.update_path_reason.contains("restart"),
        "the reason must say what the operator gets: {}",
        cap.update_path_reason
    );

    // An install nothing would relaunch installs only, and still explains it.
    let u = updater(&dir, false, SupervisorKind::None);
    let cap = u.capability(&policy(true));
    assert_eq!(cap.update_path, temps_core::SelfUpdatePath::Install);
    assert!(cap
        .update_path_reason
        .contains("keep serving the current version"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A system unit `temps.service` with `Restart={restart}` and no exit-status
/// settings.
fn unit_policy(restart: &str) -> SystemdRestartPolicy {
    SystemdRestartPolicy {
        unit: "temps.service".to_string(),
        scope: SystemdScope::System,
        restart: restart.to_string(),
        success_exit_status: Vec::new(),
        prevent_exit_status: Vec::new(),
        force_exit_status: Vec::new(),
    }
}

/// A systemd updater whose unit has this policy.
fn updater_with_policy(dir: &Path, policy: SystemdRestartPolicy) -> BinarySelfUpdater {
    let mut updater = updater(dir, false, SupervisorKind::Systemd);
    updater.systemd_restart = Some(policy);
    updater
}

/// A systemd updater whose unit has `Restart={restart}`.
fn updater_with_restart(dir: &Path, restart: &str) -> BinarySelfUpdater {
    updater_with_policy(dir, unit_policy(restart))
}

/// The default exit must be non-zero: `Restart=on-failure` and launchd's
/// `KeepAlive.SuccessfulExit = false` treat a clean exit as a deliberate stop.
#[test]
fn test_default_update_exit_status_is_non_zero() {
    assert_ne!(RESTART_EXIT_CODE, 0);
}

/// Each unit gets an exit status it restarts on: a clean 0 where that works
/// (as before this policy check existed), 75 where only a failure restarts.
#[test]
fn test_update_exits_with_a_status_the_unit_restarts_on() {
    assert_eq!(unit_policy("always").relaunch_exit_code(), Some(0));
    assert_eq!(unit_policy("on-success").relaunch_exit_code(), Some(0));
    assert_eq!(
        unit_policy("on-failure").relaunch_exit_code(),
        Some(RESTART_EXIT_CODE)
    );
    for restart in ["no", "on-abnormal", "on-abort", "on-watchdog"] {
        assert_eq!(
            unit_policy(restart).relaunch_exit_code(),
            None,
            "Restart={restart}"
        );
    }
}

/// `RestartPreventExitStatus=`, `SuccessExitStatus=` and
/// `RestartForceExitStatus=` change which statuses restart the unit.
#[test]
fn test_exit_status_settings_override_restart() {
    let mut always_but_not_0 = unit_policy("always");
    always_but_not_0.prevent_exit_status = vec![0];
    assert_eq!(
        always_but_not_0.relaunch_exit_code(),
        Some(RESTART_EXIT_CODE)
    );

    let mut always_but_neither = unit_policy("always");
    always_but_neither.prevent_exit_status = vec![0, RESTART_EXIT_CODE];
    assert_eq!(always_but_neither.relaunch_exit_code(), None);

    let mut on_failure_75_is_success = unit_policy("on-failure");
    on_failure_75_is_success.success_exit_status = vec![RESTART_EXIT_CODE];
    assert_eq!(on_failure_75_is_success.relaunch_exit_code(), None);

    let mut on_success_75_is_success = unit_policy("on-success");
    on_success_75_is_success.prevent_exit_status = vec![0];
    on_success_75_is_success.success_exit_status = vec![RESTART_EXIT_CODE];
    assert_eq!(
        on_success_75_is_success.relaunch_exit_code(),
        Some(RESTART_EXIT_CODE)
    );

    let mut no_but_forced = unit_policy("no");
    no_but_forced.force_exit_status = vec![RESTART_EXIT_CODE];
    assert_eq!(no_but_forced.relaunch_exit_code(), Some(RESTART_EXIT_CODE));
}

/// The plan picks the unit's status under systemd, falls back to 75 when the
/// policy is unknown or another supervisor runs temps, and turns manual when
/// the unit would not start temps again.
#[test]
fn test_automatic_restart_plan_follows_the_unit() {
    assert_eq!(
        automatic_restart_plan(SupervisorKind::Systemd, Some(&unit_policy("always"))),
        RestartPlan::Exit(0)
    );
    assert_eq!(
        automatic_restart_plan(SupervisorKind::Systemd, Some(&unit_policy("on-failure"))),
        RestartPlan::Exit(RESTART_EXIT_CODE)
    );
    assert_eq!(
        automatic_restart_plan(SupervisorKind::Systemd, Some(&unit_policy("on-abnormal"))),
        RestartPlan::Manual
    );
    assert_eq!(
        automatic_restart_plan(SupervisorKind::Systemd, None),
        RestartPlan::Exit(RESTART_EXIT_CODE)
    );
    assert_eq!(
        automatic_restart_plan(SupervisorKind::Launchd, Some(&unit_policy("no"))),
        RestartPlan::Exit(RESTART_EXIT_CODE)
    );
}

#[test]
fn test_units_that_relaunch_keep_the_automatic_restart() {
    for restart in ["always", "on-failure", "on-success"] {
        let dir = temp_dir(&format!("restart-{restart}"));
        let cap = updater_with_restart(&dir, restart).capability(&policy(true));
        assert!(cap.can_apply, "Restart={restart}");
        assert_eq!(
            cap.restart_mode,
            SelfUpdateRestartMode::Automatic,
            "Restart={restart}"
        );
        assert!(cap.caveat.is_none(), "Restart={restart}: {:?}", cap.caveat);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// A unit that would not start temps again after the update exits must not
/// be exited: install, keep serving, and say how to finish.
#[test]
fn test_units_that_do_not_relaunch_get_a_manual_restart_and_say_why() {
    for restart in ["no", "on-abnormal", "on-abort", "on-watchdog"] {
        let dir = temp_dir(&format!("restart-{restart}"));
        let cap = updater_with_restart(&dir, restart).capability(&policy(true));
        assert!(cap.can_apply, "Restart={restart} still installs");
        assert_eq!(
            cap.restart_mode,
            SelfUpdateRestartMode::Manual,
            "Restart={restart}"
        );
        let caveat = cap.caveat.unwrap_or_default();
        assert!(
            caveat.contains(&format!("Restart={restart}")),
            "caveat names the policy: {caveat}"
        );
        assert!(
            caveat.contains("sudo systemctl restart temps.service"),
            "caveat gives the command: {caveat}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// `Restart=always` with both candidate statuses prevented is manual too, and
/// the caveat names the setting responsible.
#[test]
fn test_prevented_exit_statuses_get_a_manual_restart() {
    let dir = temp_dir("restart-prevented");
    let mut unit = unit_policy("always");
    unit.prevent_exit_status = vec![0, RESTART_EXIT_CODE];
    let cap = updater_with_policy(&dir, unit).capability(&policy(true));
    assert_eq!(cap.restart_mode, SelfUpdateRestartMode::Manual);
    let caveat = cap.caveat.unwrap_or_default();
    assert!(
        caveat.contains("RestartPreventExitStatus=0 75"),
        "caveat names the setting: {caveat}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A user service is restarted through the user's manager, without sudo.
#[test]
fn test_user_service_caveat_uses_the_user_manager() {
    let dir = temp_dir("restart-user");
    let mut unit = unit_policy("no");
    unit.scope = SystemdScope::User;
    let caveat = updater_with_policy(&dir, unit)
        .capability(&policy(true))
        .caveat
        .unwrap_or_default();
    assert!(
        caveat.contains("`systemctl --user restart temps.service`"),
        "caveat targets the user manager: {caveat}"
    );
    assert!(
        !caveat.contains("sudo"),
        "no sudo for a user unit: {caveat}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An unreadable policy keeps the automatic restart: the non-zero exit
/// already covers the policies that relaunch, and refusing would downgrade
/// every install where `systemctl` is not on the PATH.
#[test]
fn test_unknown_systemd_policy_keeps_the_automatic_restart() {
    let dir = temp_dir("restart-unknown");
    let cap = updater(&dir, false, SupervisorKind::Systemd).capability(&policy(true));
    assert_eq!(cap.restart_mode, SelfUpdateRestartMode::Automatic);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The policy only matters under systemd.
#[test]
fn test_restart_policy_is_ignored_outside_systemd() {
    let dir = temp_dir("restart-launchd");
    let mut updater = updater(&dir, false, SupervisorKind::Launchd);
    updater.systemd_restart = Some(unit_policy("no"));
    let cap = updater.capability(&policy(true));
    assert_eq!(cap.restart_mode, SelfUpdateRestartMode::Automatic);
    let _ = std::fs::remove_dir_all(&dir);
}

/// While an installed update waits for its restart, another install would
/// overwrite the rollback copy of the version still serving. It is refused
/// with the reason and the command that activates the installed one.
#[test]
fn test_install_waiting_for_restart_blocks_another_update() {
    let dir = temp_dir("pending-restart-blocks");
    let updater = updater_with_restart(&dir, "no");
    updater.set_phase(SelfUpdatePhase::PendingRestart, None);

    let cap = updater.capability(&policy(true));
    assert!(!cap.can_apply);
    assert_eq!(cap.blocker, Some(SelfUpdateBlocker::InProgress));
    let reason = cap.reason.unwrap_or_default();
    assert!(
        reason.contains("sudo systemctl restart temps.service"),
        "reason says how to activate it: {reason}"
    );

    let err = updater
        .start(None, Some(1), &policy(true))
        .expect_err("must refuse a second install before the restart");
    assert!(
        matches!(
            err,
            SelfUpdateError::Unavailable {
                blocker: SelfUpdateBlocker::InProgress,
                ..
            }
        ),
        "{err:?}"
    );
    // The claim itself refuses too, so a caller racing past the advisory
    // blocker check cannot start a second install either.
    assert!(matches!(
        updater.try_claim(),
        Err(SelfUpdateError::AlreadyRunning { .. })
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_service_unit_is_read_from_the_cgroup_listing() {
    assert_eq!(
        service_unit_from_cgroup("0::/system.slice/temps.service\n"),
        Some(("temps.service".to_string(), SystemdScope::System))
    );
    // cgroup v1 lists one line per hierarchy.
    assert_eq!(
        service_unit_from_cgroup(
            "12:pids:/system.slice/temps-eu.service\n1:name=systemd:/system.slice/temps-eu.service\n"
        ),
        Some(("temps-eu.service".to_string(), SystemdScope::System))
    );
    // A unit below a user manager belongs to that user's manager.
    assert_eq!(
        service_unit_from_cgroup(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/temps.service\n"
        ),
        Some(("temps.service".to_string(), SystemdScope::User))
    );
    // A shell inside a session scope is not a service.
    assert_eq!(
        service_unit_from_cgroup("0::/user.slice/user-1000.slice/session-3.scope\n"),
        None
    );
}

#[test]
fn test_restart_properties_are_parsed_from_systemctl_show() {
    let parsed = parse_restart_properties(
        "Restart=always\nSuccessExitStatus=75 SIGUSR1\nRestartPreventExitStatus=0 1\n\
         RestartForceExitStatus=\n",
    )
    .expect("Restart= is present");
    assert_eq!(
        parsed,
        RestartProperties {
            restart: "always".to_string(),
            success_exit_status: vec![75],
            prevent_exit_status: vec![0, 1],
            force_exit_status: Vec::new(),
        }
    );
    assert_eq!(parse_restart_properties("Restart=\n"), None);
    assert_eq!(parse_restart_properties(""), None);
}
