// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;

fn path() -> PathBuf {
    PathBuf::from("/etc/docker/daemon.json")
}

fn updated(contents: &str) -> String {
    match merge_pool(&path(), contents).unwrap() {
        Merge::Updated(text) => text,
        Merge::AlreadySet | Merge::SetEmpty => {
            panic!("expected the pool to be added to {contents:?}")
        }
    }
}

fn parse(text: &str) -> serde_json::Value {
    serde_json::from_str(text).unwrap()
}

fn net(cidr: &str) -> Ipv4Net {
    cidr.parse().unwrap()
}

fn temps_pool_json() -> serde_json::Value {
    serde_json::json!([{ "base": "10.204.0.0/14", "size": 24 }])
}

// ── merge ───────────────────────────────────────────────────────────

#[test]
fn an_empty_file_gets_only_the_pool() {
    for empty in ["", "  \n", "{}", "{ }\n"] {
        let merged = parse(&updated(empty));
        assert_eq!(
            merged,
            serde_json::json!({ "default-address-pools": temps_pool_json() }),
            "from {empty:?}"
        );
    }
}

#[test]
fn every_other_key_is_kept_in_place() {
    let original = "{\n    \"log-driver\": \"json-file\",\n    \"log-opts\": { \"max-size\": \"10m\" },\n    \"registry-mirrors\": [\"https://mirror.example.com\"]\n}\n";
    let merged = updated(original);

    let value = parse(&merged);
    assert_eq!(value["log-driver"], "json-file");
    assert_eq!(value["log-opts"]["max-size"], "10m");
    assert_eq!(
        value["registry-mirrors"],
        serde_json::json!(["https://mirror.example.com"])
    );
    assert_eq!(value["default-address-pools"], temps_pool_json());
    // The original text survives untouched after the inserted line, with its
    // indentation reused for the new key.
    assert!(
        merged.starts_with("{\n    \"default-address-pools\": "),
        "{merged}"
    );
    assert!(merged.ends_with(&original[1..]), "{merged}");
}

#[test]
fn a_one_line_file_stays_valid() {
    let merged = updated(r#"{"live-restore":true}"#);
    let value = parse(&merged);
    assert_eq!(value["live-restore"], true);
    assert_eq!(value["default-address-pools"], temps_pool_json());
}

#[test]
fn existing_pools_are_left_alone() {
    let original = r#"{ "default-address-pools": [{ "base": "10.99.0.0/16", "size": 24 }] }"#;
    assert_eq!(merge_pool(&path(), original).unwrap(), Merge::AlreadySet);
}

#[test]
fn invalid_json_is_refused() {
    let error = merge_pool(&path(), "{ \"log-driver\": \"json-file\", }").unwrap_err();
    assert!(
        matches!(error, DockerPoolsError::InvalidJson { .. }),
        "{error:?}"
    );
    let message = error.to_string();
    assert!(message.contains("/etc/docker/daemon.json"), "{message}");
    assert!(message.contains("left unchanged"), "{message}");
}

#[test]
fn a_file_that_is_not_an_object_is_refused() {
    let error = merge_pool(&path(), "[1, 2]").unwrap_err();
    assert!(
        matches!(error, DockerPoolsError::NotAnObject { found: "array", .. }),
        "{error:?}"
    );
}

// ── write ───────────────────────────────────────────────────────────

#[test]
fn a_missing_file_is_created_with_its_directory_and_no_backup() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("docker").join("daemon.json");

    let outcome = write_pool(&file).unwrap();

    let WriteOutcome::Written {
        backup: None,
        contents,
    } = outcome
    else {
        panic!("expected a new file without a backup, got {outcome:?}");
    };
    assert_eq!(contents, std::fs::read_to_string(&file).unwrap());
    let value = parse(&std::fs::read_to_string(&file).unwrap());
    assert_eq!(value["default-address-pools"], temps_pool_json());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
    }
}

#[test]
fn an_existing_file_is_backed_up_and_merged() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("daemon.json");
    let original = "{\n  \"log-driver\": \"journald\"\n}\n";
    std::fs::write(&file, original).unwrap();

    let WriteOutcome::Written {
        backup: Some(backup),
        ..
    } = write_pool(&file).unwrap()
    else {
        panic!("expected a backup");
    };

    assert_eq!(std::fs::read_to_string(&backup).unwrap(), original);
    assert!(backup
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("daemon.json.temps-backup-"));
    let value = parse(&std::fs::read_to_string(&file).unwrap());
    assert_eq!(value["log-driver"], "journald");
    assert_eq!(value["default-address-pools"], temps_pool_json());
    // No temporary file is left beside it.
    let names: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
}

#[test]
fn writing_twice_changes_nothing_the_second_time() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("daemon.json");
    std::fs::write(&file, "{\"debug\": false}").unwrap();

    write_pool(&file).unwrap();
    let after_first = std::fs::read_to_string(&file).unwrap();
    let entries_after_first = std::fs::read_dir(dir.path()).unwrap().count();

    assert_eq!(write_pool(&file).unwrap(), WriteOutcome::AlreadySet);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), after_first);
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        entries_after_first,
        "no second backup"
    );
}

#[test]
fn invalid_json_is_not_written_or_backed_up() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("daemon.json");
    let original = "{ this is not json";
    std::fs::write(&file, original).unwrap();

    let error = write_pool(&file).unwrap_err();

    assert!(
        matches!(error, DockerPoolsError::InvalidJson { .. }),
        "{error:?}"
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn existing_pools_in_the_file_are_not_touched() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("daemon.json");
    let original = r#"{"default-address-pools":[{"base":"10.99.0.0/16","size":24}]}"#;
    std::fs::write(&file, original).unwrap();

    assert_eq!(write_pool(&file).unwrap(), WriteOutcome::AlreadySet);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn restore_puts_back_the_backup_or_removes_a_created_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("daemon.json");
    std::fs::write(&file, "{\"debug\": true}").unwrap();
    let WriteOutcome::Written { backup, contents } = write_pool(&file).unwrap() else {
        panic!("expected a write");
    };
    restore(&file, backup.as_deref(), &contents).unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\"debug\": true}");

    let created = dir.path().join("new").join("daemon.json");
    let WriteOutcome::Written {
        backup: None,
        contents,
    } = write_pool(&created).unwrap()
    else {
        panic!("expected no backup for a new file");
    };
    restore(&created, None, &contents).unwrap();
    assert!(!created.exists());
}

#[test]
fn backup_names_carry_the_utc_time() {
    let now = chrono::DateTime::parse_from_rfc3339("2026-12-05T09:08:07Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    assert_eq!(
        backup_path(Path::new("/etc/docker/daemon.json"), now),
        PathBuf::from("/etc/docker/daemon.json.temps-backup-20261205T090807Z")
    );
}

// ── the running daemon ──────────────────────────────────────────────

#[test]
fn the_config_file_comes_from_dockerds_arguments() {
    let args = |list: &[&str]| list.iter().map(ToString::to_string).collect::<Vec<_>>();
    assert_eq!(
        config_file_from_args(&args(&[
            "/usr/bin/dockerd",
            "-H",
            "fd://",
            "--config-file=/srv/docker.json"
        ])),
        Some(PathBuf::from("/srv/docker.json"))
    );
    assert_eq!(
        config_file_from_args(&args(&["dockerd", "--config-file", "/srv/docker.json"])),
        Some(PathBuf::from("/srv/docker.json"))
    );
    assert_eq!(
        config_file_from_args(&args(&["/usr/bin/dockerd", "-H", "fd://"])),
        None
    );
    assert_eq!(
        config_file_from_args(&args(&["/usr/bin/containerd", "--config-file=/x"])),
        None
    );
}

#[test]
fn validation_tells_a_rejection_from_an_old_dockerd() {
    assert_eq!(
        classify_validation(true, "configuration OK"),
        Validation::Accepted
    );
    assert_eq!(
        classify_validation(false, "unknown flag: --validate\nSee 'dockerd --help'."),
        Validation::Unavailable
    );
    assert_eq!(
        classify_validation(false, "invalid default address pool: bad CIDR\n"),
        Validation::Rejected("invalid default address pool: bad CIDR".to_string())
    );
}

#[test]
fn docker_is_restarted_only_when_asked_or_empty() {
    use RestartChoice::*;
    // --restart-docker wins.
    assert_eq!(restart_choice(true, Some(5), false, false), Requested);
    // Install and join restart a Docker that has no containers.
    assert_eq!(restart_choice(false, Some(0), true, false), NoContainers);
    // Doctor never restarts unasked, even an empty Docker.
    assert_eq!(restart_choice(false, Some(0), false, true), Ask);
    assert_eq!(restart_choice(false, Some(0), false, false), Leave);
    // Containers present: ask a person, or leave Docker running.
    assert_eq!(restart_choice(false, Some(3), true, true), Ask);
    assert_eq!(restart_choice(false, Some(3), true, false), Leave);
    // An unknown count is not "empty".
    assert_eq!(restart_choice(false, None, true, false), Leave);
}

#[test]
fn parses_docker_reported_pools_and_skips_ipv6() {
    use bollard::models::SystemInfoDefaultAddressPools as Pool;
    let pools = parse_pools(&[
        Pool {
            base: Some("10.204.0.0/14".into()),
            size: Some(24),
        },
        Pool {
            base: Some("fd00:1::/48".into()),
            size: Some(64),
        },
        Pool {
            base: None,
            size: Some(24),
        },
    ]);
    assert_eq!(pools, vec![TEMPS_POOL]);
}

// ── doctor's assessment ─────────────────────────────────────────────

#[test]
fn the_built_in_pools_hold_31_networks() {
    let assessment = assess(&[], &[net("172.17.0.0/16"), net("172.18.0.0/16")], false);
    assert!(assessment.built_in);
    assert_eq!(assessment.capacity, 31);
    assert_eq!(assessment.used, 2);
    assert_eq!(assessment.free, 29);
    assert!(!assessment.healthy());
    let message = assessment.message(None);
    assert!(message.contains("built-in address pools"), "{message}");
    assert!(
        message.contains("room for up to 29 more networks of 31"),
        "{message}"
    );
    assert!(
        message.contains("sudo temps doctor docker-pools --fix"),
        "{message}"
    );
}

#[test]
fn the_temps_pool_is_reported_healthy() {
    let subnets = [
        net("10.204.0.0/24"),
        net("10.204.1.0/24"),
        net("10.202.4.0/24"),
    ];
    let assessment = assess(&[TEMPS_POOL], &subnets, false);
    assert!(!assessment.built_in);
    assert_eq!(assessment.capacity, 1024);
    // The overlay's 10.202.4.0/24 is not Docker's to hand out.
    assert_eq!(assessment.used, 2);
    assert_eq!(assessment.free, 1022);
    assert!(assessment.healthy());
}

#[test]
fn a_small_configured_pool_is_reported_short() {
    let small = AddressPool::new(net("10.50.0.0/16"), 24);
    let subnets: Vec<Ipv4Net> = (0..=10u8)
        .map(|third| Ipv4Net::new(Ipv4Addr::new(10, 50, third, 0), 24).unwrap())
        .collect();
    let assessment = assess(&[small], &subnets, false);
    assert_eq!(assessment.capacity, 256);
    assert_eq!(assessment.free, 245);
    assert!(!assessment.healthy());
    let message = assessment.message(None);
    assert!(message.contains("nearly full"), "{message}");
}

#[test]
fn a_written_but_unapplied_pool_says_docker_must_restart() {
    let message = assess(&[], &[], false).message(Some(Path::new("/etc/docker/daemon.json")));
    assert!(
        message.contains("/etc/docker/daemon.json already sets `default-address-pools`"),
        "{message}"
    );
    assert!(message.contains("systemctl restart docker"), "{message}");
    assert!(message.contains("stops every container"), "{message}");
}

#[test]
fn the_pool_overlaps_no_range_temps_uses() {
    let taken = [
        temps_network::mesh::DEFAULT_MESH_CIDR,
        net(temps_entities::network_config::DEFAULT_COMPUTE_POOL_CIDR),
        net(temps_entities::network_config::LEGACY_COMPUTE_POOL_CIDR),
        net(temps_wireguard::DEFAULT_WG_SUBNET),
        net("100.64.0.0/10"),
    ];
    for range in taken {
        assert!(
            !TEMPS_POOL_BASE.contains(&range.network())
                && !range.contains(&TEMPS_POOL_BASE.network()),
            "{TEMPS_POOL_BASE} overlaps {range}"
        );
    }
    // And none of Docker's built-in pools, so old and new networks coexist.
    for pool in built_in_pools() {
        assert!(!pool.base.contains(&TEMPS_POOL_BASE.network()));
        assert!(!TEMPS_POOL_BASE.contains(&pool.base.network()));
    }
    assert_eq!(TEMPS_POOL.capacity(), 1024);
}

#[test]
fn describing_a_pending_write_warns_about_the_restart() {
    let text = Ensured::PendingRestart {
        path: path(),
        written: Some(Some(PathBuf::from(
            "/etc/docker/daemon.json.temps-backup-20261205T090807Z",
        ))),
    }
    .describe();
    assert!(text.contains("room for 1024 networks"), "{text}");
    assert!(text.contains("temps-backup-20261205T090807Z"), "{text}");
    assert!(text.contains("stops every container"), "{text}");
    assert!(
        text.contains("Existing networks keep their subnets"),
        "{text}"
    );
}

#[test]
fn a_subnet_covering_the_whole_pool_leaves_no_room() {
    let assessment = assess(&[TEMPS_POOL], &[net("10.204.0.0/14")], false);
    assert_eq!(assessment.used, 1024);
    assert_eq!(assessment.free, 0);
    assert!(!assessment.healthy());
    // Wider still: a /8 that contains the pool.
    assert_eq!(assess(&[TEMPS_POOL], &[net("10.0.0.0/8")], false).free, 0);
}

#[test]
fn a_larger_subnet_takes_every_block_it_covers_once() {
    // A /16 inside the /14 covers 256 of its /24s; a /24 inside that /16 and
    // a duplicate of it add nothing; one /24 elsewhere adds one.
    let subnets = [
        net("10.205.0.0/16"),
        net("10.205.7.0/24"),
        net("10.205.0.0/16"),
        net("10.206.3.0/24"),
    ];
    let assessment = assess(&[TEMPS_POOL], &subnets, false);
    assert_eq!(assessment.used, 257);
    assert_eq!(assessment.free, 1024 - 257);
    // A /26 still takes the whole /24 block it sits in.
    assert_eq!(
        assess(&[TEMPS_POOL], &[net("10.204.9.64/26")], false).used,
        1
    );
}

#[test]
fn the_daemon_is_matched_to_the_live_listening_socket() {
    // /proc/net/unix: Num RefCount Protocol Flags Type St Inode Path.
    let table = "Num       RefCount Protocol Flags    Type St Inode Path
0000000000000000: 00000002 00000000 00010000 0001 01 4242 /run/docker.sock
0000000000000000: 00000002 00000000 00010000 0001 01 5151 /var/srv/docker.sock
0000000000000000: 00000003 00000000 00000000 0001 03 6161 /run/docker.sock
0000000000000000: 00000002 00000000 00010000 0001 01 7171
";
    // Only listening sockets (flag 0x10000) at the path asked for count; a
    // connected socket at the same path does not, nor does /var/srv for /srv.
    assert_eq!(
        listening_inodes(table, |path| path == "/run/docker.sock"),
        vec![4242]
    );
    assert!(listening_inodes(table, |path| path == "/srv/docker.sock").is_empty());
    assert_eq!(socket_inode("socket:[4242]"), Some(4242));
    assert_eq!(socket_inode("pipe:[4242]"), None);
    assert_eq!(socket_inode("/dev/null"), None);
}

#[test]
fn a_path_bound_twice_is_not_trusted() {
    let socket = Path::new("/run/docker.sock");
    assert_eq!(holds_the_listener(socket, &[], [1, 2]), Ok(false));
    assert_eq!(holds_the_listener(socket, &[7], [3, 7]), Ok(true));
    assert_eq!(holds_the_listener(socket, &[7], [3, 8]), Ok(false));
    // A listener unlinked and its path bound again: both stay in the table.
    // Even the daemon holding one of them is not taken for the one there now.
    let error = holds_the_listener(socket, &[7, 9], [7]).unwrap_err();
    assert!(error.contains("2 listening sockets"), "{error}");
    assert!(holds_the_listener(socket, &[7, 9], [5]).is_err());
}

/// The case above, on a real kernel: unlinking a listening socket and
/// binding its path again leaves two listeners recorded at that path.
#[cfg(target_os = "linux")]
#[test]
fn an_unlinked_and_rebound_socket_shows_two_listeners() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("docker.sock");
    let first = std::os::unix::net::UnixListener::bind(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let second = std::os::unix::net::UnixListener::bind(&path).unwrap();

    let table = std::fs::read_to_string("/proc/net/unix").unwrap();
    let wanted = path.to_string_lossy();
    let listeners = listening_inodes(&table, |recorded| recorded == wanted);

    assert_eq!(listeners.len(), 2, "{listeners:?}");
    assert!(holds_the_listener(&path, &listeners, listeners.clone()).is_err());
    drop((first, second));
}

#[test]
fn a_relative_config_file_is_dockerds_not_temps() {
    let args = |list: &[&str]| list.iter().map(ToString::to_string).collect::<Vec<_>>();
    let dockerd_cwd = || Ok(PathBuf::from("/srv/docker"));
    // Relative: against dockerd's working directory, whatever Temps' is.
    assert_eq!(
        daemon_config(
            &args(&["dockerd", "--config-file", "conf/daemon.json"]),
            dockerd_cwd
        ),
        Ok(PathBuf::from("/srv/docker/conf/daemon.json"))
    );
    assert_eq!(
        daemon_config(
            &args(&["/usr/bin/dockerd", "--config-file=d.json"]),
            dockerd_cwd
        ),
        Ok(PathBuf::from("/srv/docker/d.json"))
    );
    // Absolute or absent: the working directory is never read.
    let unread = || -> Result<PathBuf, String> { panic!("cwd read without need") };
    assert_eq!(
        daemon_config(&args(&["dockerd", "--config-file", "/etc/d.json"]), unread),
        Ok(PathBuf::from("/etc/d.json"))
    );
    assert_eq!(
        daemon_config(&args(&["dockerd", "-H", "fd://"]), unread),
        Ok(PathBuf::from(DEFAULT_DAEMON_JSON))
    );
    // An unreadable working directory is an error, not a guess.
    let error = daemon_config(&args(&["dockerd", "--config-file", "d.json"]), || {
        Err("permission denied".to_string())
    })
    .unwrap_err();
    assert!(error.contains("relative --config-file d.json"), "{error}");
}

#[test]
fn validation_uses_the_services_own_flags() {
    let args = |list: &[&str]| list.iter().map(ToString::to_string).collect::<Vec<_>>();
    let daemon = args(&[
        "/usr/bin/dockerd",
        "-H",
        "fd://",
        "--log-level=info",
        "--config-file",
        "/srv/old.json",
    ]);
    assert_eq!(
        validation_args(&daemon, Path::new("/etc/docker/daemon.json")),
        args(&[
            "-H",
            "fd://",
            "--log-level=info",
            "--validate",
            "--config-file",
            "/etc/docker/daemon.json"
        ])
    );
    assert_eq!(
        validation_args(
            &args(&["dockerd", "--config-file=/x.json"]),
            Path::new("/y.json")
        ),
        args(&["--validate", "--config-file", "/y.json"])
    );
}

#[test]
fn an_empty_pool_list_is_the_operators_choice() {
    assert_eq!(
        merge_pool(&path(), r#"{"default-address-pools": []}"#).unwrap(),
        Merge::SetEmpty
    );
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("daemon.json");
    std::fs::write(&file, r#"{"default-address-pools": []}"#).unwrap();
    assert_eq!(write_pool(&file).unwrap(), WriteOutcome::SetEmpty);
    // Not reported as a pool waiting for a restart.
    assert!(!file_sets_pools(&file));
    std::fs::write(
        &file,
        r#"{"default-address-pools": [{"base": "10.9.0.0/16", "size": 24}]}"#,
    )
    .unwrap();
    assert!(file_sets_pools(&file));
}

#[test]
fn a_pool_inside_another_adds_no_networks() {
    let wide = AddressPool::new(net("10.50.0.0/16"), 24);
    let nested = AddressPool::new(net("10.50.0.0/17"), 24);
    assert_eq!(effective_pools(&[wide, nested]), vec![wide]);
    assert_eq!(effective_pools(&[nested, wide]), vec![wide]);
    assert_eq!(effective_pools(&[wide, wide]), vec![wide]);
    let assessment = assess(&[wide, nested], &[net("10.50.1.0/24")], false);
    assert_eq!(assessment.capacity, 256);
    assert_eq!(assessment.free, 255);
}

#[test]
fn rootless_docker_is_told_where_its_own_config_is() {
    let message = assess(&[], &[], true).message(None);
    assert!(
        message.contains("~/.config/docker/daemon.json"),
        "{message}"
    );
    assert!(
        message.contains("systemctl --user restart docker"),
        "{message}"
    );
    assert!(!message.contains("sudo temps doctor"), "{message}");
}

#[cfg(unix)]
#[test]
fn a_symlinked_daemon_json_is_not_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let managed = dir.path().join("managed.json");
    std::fs::write(&managed, "{}").unwrap();
    let link = dir.path().join("daemon.json");
    std::os::unix::fs::symlink(&managed, &link).unwrap();

    let error = write_pool(&link).unwrap_err();

    assert!(
        matches!(error, DockerPoolsError::Symlink { .. }),
        "{error:?}"
    );
    assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
    assert_eq!(std::fs::read_to_string(&managed).unwrap(), "{}");
}

#[test]
fn a_rollback_keeps_a_change_made_in_the_meantime() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("daemon.json");
    std::fs::write(&file, "{\"debug\": true}").unwrap();
    let WriteOutcome::Written { backup, contents } = write_pool(&file).unwrap() else {
        panic!("expected a write");
    };
    let edited = "{\"debug\": false, \"log-level\": \"warn\"}";
    std::fs::write(&file, edited).unwrap();

    let error = restore(&file, backup.as_deref(), &contents).unwrap_err();

    assert!(
        matches!(error, DockerPoolsError::Conflict { .. }),
        "{error:?}"
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), edited);
    // Nor is a created file removed once someone else rewrote it.
    let created = dir.path().join("new.json");
    let WriteOutcome::Written { contents, .. } = write_pool(&created).unwrap() else {
        panic!("expected a write");
    };
    std::fs::write(&created, "{}").unwrap();
    assert!(restore(&created, None, &contents).is_err());
    assert!(created.exists());
}

#[test]
fn a_file_changed_before_the_rename_is_not_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("daemon.json");
    std::fs::write(&file, "{\"b\": 2}").unwrap();
    assert!(!replace_file(&file, Some("{\"a\": 1}"), b"{}").unwrap());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\"b\": 2}");
    // And nothing is left beside it.
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[cfg(unix)]
#[test]
fn a_private_daemon_json_stays_private_in_its_copies() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("daemon.json");
    std::fs::write(&file, "{\"debug\": true}").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();

    let WriteOutcome::Written {
        backup: Some(backup),
        ..
    } = write_pool(&file).unwrap()
    else {
        panic!("expected a backup");
    };

    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&backup), 0o600);
    assert_eq!(mode(&file), 0o600);
}

#[cfg(unix)]
#[test]
fn a_planted_symlink_is_never_written_through() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("precious");
    std::fs::write(&target, "keep me").unwrap();
    let planted = dir.path().join(".daemon.json.temps-tmp");
    std::os::unix::fs::symlink(&target, &planted).unwrap();

    let error = create_exclusive(&planted, b"{}", None).unwrap_err();

    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep me");
    assert!(planted.symlink_metadata().unwrap().file_type().is_symlink());
}

/// Every file in `dir`, by name.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn dockerd_checks_the_new_file_before_it_replaces_the_live_one() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("daemon.json");
    let original = "{\n  \"log-driver\": \"json-file\"\n}\n";
    std::fs::write(&file, original).unwrap();

    let mut checked = None;
    let outcome = stage_pool(&file, async |candidate: &Path| {
        // The live file is untouched while dockerd reads the candidate.
        assert_ne!(candidate, file.as_path());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
        checked = Some(std::fs::read_to_string(candidate).unwrap());
        Validation::Accepted
    })
    .await
    .unwrap();

    let WriteOutcome::Written { contents, .. } = outcome else {
        panic!("expected a write, got {outcome:?}");
    };
    assert_eq!(checked.as_deref(), Some(contents.as_str()));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), contents);
}

#[tokio::test]
async fn a_rejected_candidate_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("daemon.json");
    let original = "{\"debug\": true}";
    std::fs::write(&file, original).unwrap();

    let error = stage_pool(&file, async |_: &Path| {
        Validation::Rejected("unknown key".to_string())
    })
    .await
    .unwrap_err();

    assert!(
        matches!(error, DockerPoolsError::Rejected { pending: false, .. }),
        "{error:?}"
    );
    assert!(
        error.to_string().contains("file was not changed"),
        "{error}"
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
    // No backup, no candidate left behind.
    assert_eq!(names(dir.path()), vec!["daemon.json".to_string()]);

    // Nor is a missing file created.
    let missing = dir.path().join("new").join("daemon.json");
    assert!(stage_pool(&missing, async |_: &Path| Validation::Rejected(
        "no".to_string()
    ))
    .await
    .is_err());
    assert!(!missing.exists());
}

#[tokio::test]
async fn a_rejected_pending_pool_is_left_alone_and_reported() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("daemon.json");
    // Written earlier, never applied, and since broken by a flag clash.
    let pending = "{\"default-address-pools\": [{\"base\": \"10.204.0.0/14\", \"size\": 24}]}";
    std::fs::write(&file, pending).unwrap();

    let mut checked = None;
    let error = stage_pool(&file, async |live: &Path| {
        checked = Some(live.to_path_buf());
        Validation::Rejected("conflicting flag".to_string())
    })
    .await
    .unwrap_err();

    // The live file itself was checked, and the error stops `ensure` before
    // any restart.
    assert_eq!(checked.as_deref(), Some(file.as_path()));
    assert!(
        matches!(error, DockerPoolsError::Rejected { pending: true, .. }),
        "{error:?}"
    );
    assert!(
        error.to_string().contains("Docker was not restarted"),
        "{error}"
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), pending);
    assert_eq!(names(dir.path()), vec!["daemon.json".to_string()]);

    // Accepted, it is reported as already set and still not rewritten.
    let outcome = stage_pool(&file, async |_: &Path| Validation::Accepted)
        .await
        .unwrap();
    assert_eq!(outcome, WriteOutcome::AlreadySet);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), pending);
}

#[test]
fn a_candidate_is_dropped_when_the_file_changes_before_it_is_committed() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("daemon.json");
    std::fs::write(&file, "{\"debug\": true}").unwrap();
    let Prepared::Candidate(candidate) = prepare_pool(&file).unwrap() else {
        panic!("expected a candidate");
    };
    std::fs::write(&file, "{\"debug\": false}").unwrap();

    let error = candidate.commit().unwrap_err();

    assert!(
        matches!(error, DockerPoolsError::Conflict { .. }),
        "{error:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "{\"debug\": false}"
    );
    // Neither the candidate nor a backup is left behind.
    assert_eq!(names(dir.path()), vec!["daemon.json".to_string()]);
}

#[test]
fn a_dropped_candidate_leaves_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("daemon.json");
    std::fs::write(&file, "{\"debug\": true}").unwrap();
    let Prepared::Candidate(candidate) = prepare_pool(&file).unwrap() else {
        panic!("expected a candidate");
    };
    assert!(candidate.file().exists());

    drop(candidate);

    assert_eq!(names(dir.path()), vec!["daemon.json".to_string()]);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\"debug\": true}");
}

#[tokio::test]
async fn a_staging_cancelled_during_validation_leaves_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("daemon.json");
    std::fs::write(&file, "{\"debug\": true}").unwrap();

    // dockerd never answers, and the caller gives up (a timeout, Ctrl-C).
    let staged = tokio::time::timeout(
        std::time::Duration::from_millis(50),
        stage_pool(&file, async |_: &Path| std::future::pending().await),
    )
    .await;

    assert!(staged.is_err(), "expected the staging to be cancelled");
    assert_eq!(names(dir.path()), vec!["daemon.json".to_string()]);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\"debug\": true}");
}

/// A stand-in Docker API on a local port: answers every request with
/// `{"Containers": <count>}` and records each request line.
async fn fake_docker(
    count: i64,
) -> (
    bollard::Docker,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = requests.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 8192];
                let mut read = 0;
                while !buffer[..read].windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buffer[read..]).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => read += n,
                    }
                }
                let text = String::from_utf8_lossy(&buffer[..read]);
                seen.lock()
                    .unwrap()
                    .push(text.lines().next().unwrap_or_default().to_string());
                let body = format!("{{\"Containers\": {count}}}");
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    let docker = bollard::Docker::connect_with_http(
        &format!("http://{address}"),
        5,
        bollard::API_DEFAULT_VERSION,
    )
    .unwrap();
    (docker, requests)
}

#[tokio::test]
async fn the_last_count_before_a_restart_only_asks_for_info() {
    let (docker, requests) = fake_docker(3).await;

    assert_eq!(container_count(&docker).await, Some(3));

    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(requests[0].starts_with("GET /"), "{requests:?}");
    assert!(requests[0].contains("/info "), "{requests:?}");
    assert!(
        !requests.iter().any(|line| line.contains("/networks")),
        "{requests:?}"
    );
}

#[tokio::test]
async fn no_answer_is_no_count() {
    // Nothing listens on port 1.
    let docker =
        bollard::Docker::connect_with_http("http://127.0.0.1:1", 1, bollard::API_DEFAULT_VERSION)
            .unwrap();
    assert_eq!(container_count(&docker).await, None);
}
