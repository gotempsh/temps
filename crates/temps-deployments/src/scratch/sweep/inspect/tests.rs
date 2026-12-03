// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;

fn expectation(root: &Path) -> Expectation<'static> {
    let metadata = std::fs::metadata(root).unwrap();
    Expectation::owned_by(std::os::unix::fs::MetadataExt::uid(&metadata))
}

fn inspect(root: &Path, expected: &Expectation<'_>) -> Result<Contents, KeptReason> {
    super::inspect(Dir::open_path(root).unwrap(), root, expected)
}

fn tree() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("repository/src")).unwrap();
    std::fs::write(root.path().join("repository/src/main.go"), "package main").unwrap();
    root
}

fn inspected(root: &Path) -> Contents {
    inspect(root, &expectation(root)).unwrap()
}

#[test]
fn an_ordinary_checkout_has_nothing_to_report() {
    let root = tree();
    std::os::unix::fs::symlink("src", root.path().join("repository/link")).unwrap();
    let contents = inspected(root.path());
    assert_eq!(contents.fingerprint.entries, 5);
    for found in [
        contents.other_owner,
        contents.unusual,
        contents.data,
        contents.changed,
        contents.unexpected,
    ] {
        assert_eq!(found, None);
    }
}

#[test]
fn files_of_databases_are_found_wherever_they_are() {
    for name in [
        "PG_VERSION",
        "ibdata1",
        "ib_logfile0",
        "binlog.000001",
        "mongod.lock",
        "WiredTiger.wt",
        "dump.rdb",
        "appendonly.aof",
        "data.mdb",
        "app.sqlite",
        "app.SQLite3",
        "app.sqlite3-wal",
        "app.db",
        "app.db-shm",
        "app.db.bak",
        "backup.dump.gz",
        "app.db.1",
        "users.ibd",
    ] {
        let root = tree();
        let file = root.path().join("repository/src").join(name);
        std::fs::write(&file, "x").unwrap();
        assert_eq!(inspected(root.path()).data, Some(file), "{name}");
    }
    for name in ["pg_wal", "pgdata", "PGDATA", "appendonlydir"] {
        let root = tree();
        let directory = root.path().join("repository").join(name);
        std::fs::create_dir(&directory).unwrap();
        assert_eq!(inspected(root.path()).data, Some(directory), "{name}");
    }
    for name in [
        "schema.db.ts",
        "db",
        "wal.go",
        "package.json",
        "v1.2",
        "1",
        ".bak",
    ] {
        let root = tree();
        std::fs::write(root.path().join("repository/src").join(name), "x").unwrap();
        assert_eq!(inspected(root.path()).data, None, "{name}");
    }
}

/// By the inode change time: unpacking an archive or a restore can set any
/// modification time.
#[test]
fn what_changed_after_the_deadline_is_found_even_with_an_old_modification_time() {
    let root = tree();
    let file = root.path().join("repository/src/main.go");
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(old)
        .unwrap();
    for directory in ["repository/src", "repository", "."] {
        std::fs::File::open(root.path().join(directory))
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    let mut expected = expectation(root.path());

    expected.deadline = Some(SystemTime::now() + Duration::from_secs(60));
    assert_eq!(inspect(root.path(), &expected).unwrap().changed, None);

    expected.deadline = Some(SystemTime::now() - Duration::from_secs(60));
    let changed = inspect(root.path(), &expected).unwrap().changed;
    assert_eq!(changed, Some(file));
}

#[test]
fn sockets_pipes_and_hard_links_are_unusual() {
    let root = tree();
    // Unix socket paths are short, so bind it by a relative one elsewhere.
    let sockets = tempfile::Builder::new()
        .prefix("s")
        .tempdir_in("/tmp")
        .unwrap();
    let socket = sockets.path().join("s");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    assert_eq!(inspected(sockets.path()).unusual, Some(socket));

    let elsewhere = root.path().join("elsewhere");
    std::fs::hard_link(root.path().join("repository/src/main.go"), &elsewhere).unwrap();
    assert!(inspected(root.path()).unusual.is_some());

    let root = tree();
    let pipe = root.path().join("pipe");
    let name = std::ffi::CString::new(pipe.as_os_str().as_bytes()).unwrap();
    // SAFETY: `name` is a valid C string for the duration of the call.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    assert_eq!(inspected(root.path()).unusual, Some(pipe));
}

#[test]
fn files_of_another_user_are_found() {
    let root = tree();
    let mut expected = expectation(root.path());
    expected.owner += 1;
    assert!(inspect(root.path(), &expected)
        .unwrap()
        .other_owner
        .is_some());
}

#[test]
fn unknown_entries_at_the_top_are_found_but_not_deeper_ones() {
    let root = tree();
    std::fs::write(root.path().join("source.tar.gz"), "x").unwrap();
    let mut expected = expectation(root.path());
    expected.top_level = Some(&["repository", "source.tar.gz"]);
    assert_eq!(inspect(root.path(), &expected).unwrap().unexpected, None);

    let rescued = root.path().join("rescued.tar");
    std::fs::write(&rescued, "x").unwrap();
    assert_eq!(
        inspect(root.path(), &expected).unwrap().unexpected,
        Some(rescued)
    );
}

#[test]
fn links_are_not_followed() {
    let root = tree();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("PG_VERSION"), "17").unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("repository/data")).unwrap();
    assert_eq!(inspected(root.path()).data, None);
}

#[test]
fn a_tree_too_large_or_too_deep_to_check_is_an_error() {
    let root = tree();
    let expected = expectation(root.path());
    let bounded = |entries| {
        let opened = Dir::open_path(root.path()).unwrap();
        inspect_bounded(opened, root.path(), &expected, entries)
    };
    assert!(matches!(
        bounded(3),
        Err(KeptReason::Unproven(why)) if why.contains("more than 3 entries")
    ));
    assert!(bounded(4).is_ok());

    let mut deep = root.path().to_path_buf();
    for _ in 0..=MAX_DEPTH {
        deep.push("d");
    }
    std::fs::create_dir_all(deep).unwrap();
    assert!(matches!(
        inspect(root.path(), &expected),
        Err(KeptReason::Unproven(why)) if why.contains("deep")
    ));
}

#[test]
fn an_unreadable_directory_is_an_error() {
    use std::os::unix::fs::PermissionsExt;
    let root = tree();
    let sealed = root.path().join("repository/src");
    std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&sealed).is_err() {
        assert!(matches!(
            inspect(root.path(), &expectation(root.path())),
            Err(KeptReason::Unproven(_))
        ));
    }
    std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// A filesystem of its own, which every Linux process can see.
#[test]
fn another_filesystem_is_an_error() {
    let outer = Dir::open_path(Path::new("/")).unwrap();
    let proc = Dir::open_path(Path::new("/proc")).unwrap();
    let mut contents = inspect(tree().path(), &Expectation::owned_by(0)).unwrap();
    let visited = visit(
        Path::new("/proc"),
        proc.entry(),
        &outer.identity(),
        &Expectation::owned_by(0),
        &mut contents,
    );
    assert!(matches!(visited, Err(KeptReason::NotOurs(_))));
}

/// Files that are moved along with their directory keep all their times.
#[test]
fn what_is_in_a_directory_that_was_moved_in_counts_as_changed() {
    let root = tree();
    let elsewhere = tempfile::tempdir().unwrap();
    let old = elsewhere.path().join("data/base");
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(old.join("16384"), "rows").unwrap();
    std::thread::sleep(Duration::from_millis(30));
    let deadline = SystemTime::now();
    std::thread::sleep(Duration::from_millis(30));
    let into = root.path().join("repository/data");
    std::fs::rename(elsewhere.path().join("data"), &into).unwrap();
    let mut expected = expectation(root.path());
    expected.deadline = Some(deadline);
    assert!(inspect(root.path(), &expected).unwrap().changed.is_some());

    // The directory itself, with all it holds.
    let moved = elsewhere.path().join("deployment");
    let old = tree();
    std::fs::create_dir(&moved).unwrap();
    std::thread::sleep(Duration::from_millis(30));
    let tree = old.path().join("repository");
    expected.deadline = Some(SystemTime::now());
    std::thread::sleep(Duration::from_millis(30));
    let moved = moved.join("repository");
    std::fs::rename(&tree, &moved).unwrap();
    std::fs::set_permissions(&moved, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let changed = inspect(&moved, &expected).unwrap().changed;
    assert_eq!(changed, Some(moved.join("src/main.go")));
    expected.deadline = Some(deadline);

    // An empty directory, as Docker makes for a mount, holds nothing.
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("repository/data")).unwrap();
    assert_eq!(inspect(root.path(), &expected).unwrap().changed, None);
}
