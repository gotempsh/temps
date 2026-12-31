// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::ffi::OsString;

use super::*;

/// A scratch data directory with a SHORT name.
///
/// Short on purpose: these directories hold the handoff's unix sockets, whose
/// addresses are capped at [`MAX_SOCKET_PATH_BYTES`], and a long temp-dir name
/// would make `bind` fail for a reason that has nothing to do with the code
/// under test. `socket_paths_fit` is what production checks; the tests stay
/// inside it, like a real data directory does.
fn scratch(name: &str) -> PathBuf {
    let unique = uuid::Uuid::new_v4().simple().to_string();
    let dir = std::env::temp_dir().join(format!("th-{name}-{}", &unique[..8]));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the scratch directory");
    assert!(
        socket_paths_fit(&dir),
        "the test's own data directory must be short enough to bind a handoff socket in: {}",
        longest_socket_path(&dir).display()
    );
    dir
}

fn args(values: &[&str]) -> Vec<OsString> {
    values.iter().map(OsString::from).collect()
}

#[test]
fn the_successor_inherits_every_argument_plus_the_handoff_directory() {
    let argv = args(&[
        "serve",
        "--address=0.0.0.0:80",
        "--tls-address",
        "0.0.0.0:443",
        "--data-dir=/srv/temps",
    ]);
    let rewritten = successor_args(argv.clone(), Path::new("/srv/temps/handoff/one"));
    assert_eq!(
        rewritten,
        args(&[
            "serve",
            "--address=0.0.0.0:80",
            "--tls-address",
            "0.0.0.0:443",
            "--data-dir=/srv/temps",
            "--successor",
            "/srv/temps/handoff/one",
        ])
    );
}

#[test]
fn a_successor_does_not_pass_its_own_finished_handoff_directory_on() {
    // The second update on a host is started by the process the first one
    // created. Its argv still carries `--successor <dir>` for a directory
    // that was removed when that handoff finished, so passing it through
    // would make every update after the first wait on a socket in a
    // directory that no longer exists.
    for argv in [
        args(&[
            "serve",
            "--successor",
            "/srv/temps/handoff/old",
            "--address=:80",
        ]),
        args(&[
            "serve",
            "--successor=/srv/temps/handoff/old",
            "--address=:80",
        ]),
    ] {
        let rewritten = successor_args(argv, Path::new("/srv/temps/handoff/new"));
        assert_eq!(
            rewritten,
            args(&[
                "serve",
                "--address=:80",
                "--successor",
                "/srv/temps/handoff/new"
            ]),
            "the stale handoff directory must not survive into the next successor"
        );
    }
}

/// What an operator allowed once does not become the way every update starts.
#[test]
fn a_successor_does_not_inherit_the_permission_to_start_without_the_keys() {
    use clap::Args;

    let command = crate::key_providers::DataKeyArgs::augment_args(clap::Command::new("serve"));
    let flag = command
        .get_arguments()
        .find_map(|argument| argument.get_long())
        .map(|name| format!("--{name}"))
        .expect("the flag has a name");
    let rewritten = successor_args(
        args(&["serve", &flag, "--address=:80"]),
        Path::new("/srv/temps/handoff/new"),
    );
    assert_eq!(
        rewritten,
        args(&[
            "serve",
            "--address=:80",
            "--successor",
            "/srv/temps/handoff/new"
        ])
    );
}

#[test]
fn both_sockets_live_under_an_owner_only_directory() {
    let data_dir = scratch("paths");
    let root = ensure_handoff_root(&data_dir).expect("create the handoff root");
    let paths = HandoffPaths::for_attempt(&data_dir, chrono::Utc::now());
    paths.create().expect("create the handoff directory");

    // Both halves of a handoff derive the upgrade socket from the data
    // directory alone, because the predecessor's Pingora server is
    // configured with it at startup, before any attempt directory exists.
    assert_eq!(upgrade_socket(&data_dir).parent(), Some(root.as_path()));
    assert!(paths.dir().starts_with(&root));
    assert_eq!(paths.control_socket().parent(), Some(paths.dir()));
    assert_ne!(upgrade_socket(&data_dir), paths.control_socket());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Pingora chmods its own upgrade socket to 0666 when it binds it, so
        // the directory is the only place the permission can be enforced:
        // another local user must not be able to reach either socket.
        for dir in [root.as_path(), paths.dir()] {
            let mode = std::fs::metadata(dir)
                .expect("stat the handoff directory")
                .permissions()
                .mode();
            assert_eq!(
                mode & 0o777,
                0o700,
                "{} was {:o}",
                dir.display(),
                mode & 0o777
            );
        }
    }

    paths.remove();
    assert!(!paths.dir().exists());
    assert!(
        root.exists(),
        "the root holds the upgrade socket the running proxy is configured with; only the \
         attempt directory goes"
    );
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[test]
fn two_attempts_never_share_a_directory() {
    // A path a killed attempt left behind must not be the one the next
    // attempt binds: `bind` would fail, or an unrelated start would wait for
    // sockets nobody is holding.
    let data_dir = scratch("distinct");
    let first = HandoffPaths::for_attempt(&data_dir, chrono::Utc::now());
    let second = HandoffPaths::for_attempt(
        &data_dir,
        chrono::Utc::now() + chrono::Duration::microseconds(1),
    );
    assert_ne!(first.dir(), second.dir());
    let _ = std::fs::remove_dir_all(&data_dir);
}

/// The successor could neither adopt sockets it was not told about nor bind
/// their addresses, so it must not be started.
#[test]
fn a_handoff_stops_when_the_inherited_console_sockets_cannot_be_named() {
    let dir = scratch("inherited-unwritable");
    let paths = HandoffPaths::for_attempt(&dir, chrono::Utc::now());
    paths.create().unwrap();
    // Something the file cannot replace.
    std::fs::create_dir(paths.inherited_listeners()).unwrap();

    let with_sockets = InheritedListeners {
        tunnel_origin: None,
        console_sockets: vec![3, 4],
    };
    let reason = with_sockets.announce(&paths).unwrap_err();
    assert!(reason.contains("console sockets"), "{reason}");
    // The port of the tunnel origin alone is worth no aborted update.
    let without = InheritedListeners {
        console_sockets: Vec::new(),
        ..with_sockets
    };
    assert_eq!(without.announce(&paths), Ok(()));

    std::fs::remove_dir(paths.inherited_listeners()).unwrap();
    let with_sockets = InheritedListeners {
        console_sockets: vec![3, 4],
        ..without
    };
    assert_eq!(with_sockets.announce(&paths), Ok(()));
    assert_eq!(InheritedListeners::read(&paths).console_sockets, [3, 4]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn removing_a_directory_that_is_already_gone_is_not_an_error() {
    let data_dir = scratch("remove-twice");
    let paths = HandoffPaths::for_attempt(&data_dir, chrono::Utc::now());
    paths.create().expect("create the handoff directory");
    paths.remove();
    // The journal write and the cleanup both run on the way out; a second
    // removal must not log an error or panic.
    paths.remove();
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[test]
fn a_data_directory_too_deep_for_a_unix_socket_is_reported_rather_than_discovered() {
    // The handoff binds `<data dir>/self-update-handoff/<attempt>/control.sock`.
    // Past `sun_path` that fails with an errno naming neither the data
    // directory nor the limit, and the handoff would be promised and then
    // abandoned on every attempt, so the length is answered up front.
    let shallow = Path::new("/var/lib/temps");
    assert!(socket_paths_fit(shallow));

    let deep = PathBuf::from("/var/lib/temps").join("x".repeat(80));
    assert!(
        !socket_paths_fit(&deep),
        "{} is {} bytes",
        longest_socket_path(&deep).display(),
        longest_socket_path(&deep).as_os_str().len()
    );

    // The bound is measured against the longest socket an attempt binds, and
    // the attempt's name is a fixed-width timestamp, so it is the same for
    // every attempt rather than only for the one measured.
    let first = HandoffPaths::for_attempt(shallow, chrono::Utc::now()).control_socket();
    let later =
        HandoffPaths::for_attempt(shallow, chrono::Utc::now() + chrono::Duration::days(400))
            .control_socket();
    assert_eq!(first.as_os_str().len(), later.as_os_str().len());
    assert!(first.as_os_str().len() >= upgrade_socket(shallow).as_os_str().len());
}

#[test]
fn a_failed_handoff_reports_the_end_of_the_successors_log() {
    let dir = scratch("log-tail");
    let log = dir.join("successor.log");
    let noise = "a line of startup chatter\n".repeat(4_000);
    std::fs::write(
        &log,
        format!("{noise}FATAL: could not bind the console listener\n"),
    )
    .expect("write the successor log");

    let tail = read_log_tail(&log).expect("the log has content");
    assert!(
        tail.ends_with("FATAL: could not bind the console listener"),
        "the reason the successor died must survive the truncation"
    );
    assert!(
        tail.len() as u64 <= LOG_TAIL_BYTES,
        "a loud boot must not put {} bytes into the attempt record",
        tail.len()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_empty_or_missing_successor_log_reports_nothing() {
    let dir = scratch("log-empty");
    assert_eq!(read_log_tail(&dir.join("absent.log")), None);
    std::fs::write(dir.join("empty.log"), b"   \n\n").expect("write an empty log");
    assert_eq!(read_log_tail(&dir.join("empty.log")), None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_aborted_handoff_puts_the_previous_binary_back() {
    let dir = scratch("restore");
    let binary = dir.join("temps");
    let backup = dir.join("temps.bak");
    std::fs::write(&binary, b"the new release that could not boot").expect("write the binary");
    std::fs::write(&backup, b"the release that was serving").expect("write the backup");

    restore_previous_binary(&binary, Some(&backup));

    assert_eq!(
        std::fs::read(&binary).expect("read the binary"),
        b"the release that was serving",
        "the binary on disk must be the one this process is running"
    );
    assert!(
        backup.exists(),
        "the backup stays, so a second attempt can still fall back to it"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn without_a_backup_the_new_binary_is_left_on_disk() {
    // Keeping the backup is best effort, so an aborted handoff can find none.
    // Deleting the binary instead would leave the host with nothing to start.
    let dir = scratch("restore-none");
    let binary = dir.join("temps");
    std::fs::write(&binary, b"the new release").expect("write the binary");
    restore_previous_binary(&binary, None);
    assert_eq!(
        std::fs::read(&binary).expect("read the binary"),
        b"the new release"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The successor's side, with the predecessor played by the test.
///
/// Covers ADR-130's guarantee that nothing a successor would bind or write
/// starts before the predecessor releases it.
mod successor_mode {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[tokio::test]
    async fn nothing_starts_until_the_predecessor_releases_its_listeners() {
        let data_dir = scratch("gate");
        let paths = HandoffPaths::for_attempt(&data_dir, chrono::Utc::now());
        paths.create().expect("create the handoff directory");
        let gates = HandoffGates::successor();

        // Everything a successor must not do before it is released: bind a
        // listener, run a scheduler, elect a leader, write a row. Each is
        // spawned exactly as startup spawns it — behind `start` — so this
        // asserts the gate, not a copy of it.
        let started = Arc::new(AtomicBool::new(false));
        let wrote = Arc::new(AtomicBool::new(false));
        for name in ["console listeners", "job scheduler", "leader election"] {
            let gates = gates.clone();
            let started = started.clone();
            tokio::spawn(async move {
                gates.start.wait().await;
                tracing::debug!(name, "started after release");
                started.store(true, Ordering::SeqCst);
            });
        }

        let at_the_socket = Arc::new(tokio::sync::Notify::new());
        let successor = tokio::spawn({
            let paths = paths.clone();
            let gates = gates.clone();
            let at_the_socket = at_the_socket.clone();
            let (started, wrote) = (started.clone(), wrote.clone());
            async move {
                let first_writes = async {
                    // Long enough for a task that does not wait to get ahead.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    assert!(!started.load(Ordering::SeqCst), "nothing gets ahead of it");
                    wrote.store(true, Ordering::SeqCst);
                };
                let serving = std::future::ready(());
                run_successor(&paths, &gates, at_the_socket, first_writes, serving).await
            }
        });

        // The predecessor connects, as the real one does once the socket exists.
        let mut predecessor = loop {
            match HandoffChannel::connect_to(&paths.control_socket()).await {
                Ok(channel) => break channel,
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        };

        // Pingora is at the upgrade socket; the successor announces it.
        at_the_socket.notify_one();
        assert!(matches!(
            predecessor.recv().await.expect("read").expect("a message"),
            HandoffMessage::ReadyForSockets { .. }
        ));

        // The sockets have moved, but the rest has NOT been released: nothing
        // of the successor's own may be running.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !started.load(Ordering::SeqCst),
            "a successor must not bind a listener or start a task before it is released"
        );
        assert!(
            !wrote.load(Ordering::SeqCst),
            "the previous version may still write"
        );
        assert!(gates.is_successor());

        predecessor
            .send(&HandoffMessage::ListenersReleased)
            .await
            .expect("release the listeners");
        assert_eq!(
            predecessor.recv().await.expect("read").expect("a message"),
            HandoffMessage::Serving
        );
        assert!(
            started.load(Ordering::SeqCst),
            "the release is what starts them"
        );
        assert!(wrote.load(Ordering::SeqCst));
        assert!(!gates.is_successor());

        // The predecessor exits, which is what ends the successor's driver.
        drop(predecessor);
        successor
            .await
            .expect("the successor driver finishes")
            .expect("a clean handoff");
        paths.remove();
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn a_predecessor_that_dies_without_releasing_still_lets_the_successor_serve() {
        // The alternative is a process holding ports 80/443 and nothing else,
        // for good: the predecessor's listeners are gone with it, so starting
        // is correct, only unsequenced.
        let data_dir = scratch("orph");
        let paths = HandoffPaths::for_attempt(&data_dir, chrono::Utc::now());
        paths.create().expect("create the handoff directory");
        let gates = HandoffGates::successor();
        let at_the_socket = Arc::new(tokio::sync::Notify::new());

        let successor = tokio::spawn({
            let paths = paths.clone();
            let gates = gates.clone();
            let at_the_socket = at_the_socket.clone();
            async move {
                let (first_writes, serving) = (std::future::ready(()), std::future::ready(()));
                run_successor(&paths, &gates, at_the_socket, first_writes, serving).await
            }
        });

        let mut predecessor = loop {
            match HandoffChannel::connect_to(&paths.control_socket()).await {
                Ok(channel) => break channel,
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        };
        at_the_socket.notify_one();
        predecessor.recv().await.expect("read").expect("a message");
        drop(predecessor);

        successor
            .await
            .expect("the successor driver finishes")
            .expect("the successor starts anyway");
        assert!(gates.start.is_fired());
        paths.remove();
        let _ = std::fs::remove_dir_all(&data_dir);
    }
}
