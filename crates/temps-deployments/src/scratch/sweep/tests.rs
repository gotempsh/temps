// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::super::LOCK_FILE_NAME;
use super::*;
use std::os::unix::fs::PermissionsExt;

struct Mounts(Option<MountInventory>);

#[async_trait]
impl ContainerMounts for Mounts {
    async fn inventory(&self) -> Result<MountInventory, SweepError> {
        self.0
            .clone()
            .ok_or(SweepError::ListContainersTimedOut { seconds: 30 })
    }
}

fn mounting(sources: &[PathBuf]) -> Option<MountInventory> {
    Some(MountInventory::Known(sources.to_vec()))
}

/// A data directory, a stand-in for `/tmp/temps-deployments` and one for the
/// OS temp directory, swept with no minimum ages unless a test sets them.
struct Host {
    data: tempfile::TempDir,
    tmp: tempfile::TempDir,
}

impl Host {
    fn new() -> Self {
        let host = Self {
            data: tempfile::tempdir().unwrap(),
            tmp: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir(host.legacy()).unwrap();
        host
    }

    fn scratch(&self) -> DeploymentScratchRoot {
        DeploymentScratchRoot::new(&self.data.path().canonicalize().unwrap())
    }

    fn legacy(&self) -> PathBuf {
        self.tmp
            .path()
            .canonicalize()
            .unwrap()
            .join("temps-deployments")
    }

    fn sources(&self) -> PathBuf {
        self.tmp.path().canonicalize().unwrap()
    }

    fn sweeper(&self, mounts: Option<MountInventory>) -> ScratchSweeper {
        let mut sweeper = ScratchSweeper::new(&self.scratch(), Arc::new(Mounts(mounts)));
        sweeper.roots[1].path = self.legacy();
        sweeper.roots[2].path = self.sources();
        sweeper.locked_min_age = Duration::ZERO;
        sweeper.unlocked_min_age = Duration::ZERO;
        sweeper
    }

    /// A scratch directory whose owner was killed.
    async fn orphan(&self) -> PathBuf {
        let dir = self.scratch().create(1).await.unwrap();
        let path = dir.path().to_path_buf();
        fill(&path);
        drop(dir.take());
        path
    }
}

fn fill(path: &Path) {
    std::fs::create_dir_all(path.join("repository")).unwrap();
    std::fs::write(path.join("repository/blob"), vec![1u8; 256 * 1024]).unwrap();
}

fn legacy_dir(root: &Path, name: &str) -> PathBuf {
    let path = root.join(name);
    fill(&path);
    path
}

const OLD_NAME: &str = "deployment-12-1700000000-0123456789ab";

fn kept(report: &SweepReport, path: &Path) -> KeptReason {
    report
        .kept
        .iter()
        .find(|(kept, _)| kept == path)
        .unwrap_or_else(|| panic!("{} not in {report:?}", path.display()))
        .1
        .clone()
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn removes_what_a_killed_process_left_and_nothing_in_use() {
    let host = Host::new();
    let orphan = host.orphan().await;
    let live = host.scratch().create(2).await.unwrap();

    let report = host.sweeper(mounting(&[])).sweep().await.unwrap();

    assert!(!orphan.exists());
    assert_eq!(report.removed.len(), 1);
    assert_eq!(report.removed[0].path, orphan);
    assert!(report.removed[0].bytes >= 256 * 1024, "{report:?}");
    assert!(live.path().is_dir());
    assert_eq!(kept(&report, live.path()), KeptReason::InUse);
}

/// The process that owned it may be gone only a moment, or may not have taken
/// its lock yet.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn leaves_a_recent_directory_to_a_later_sweep() {
    let host = Host::new();
    let orphan = host.orphan().await;
    let mut sweeper = host.sweeper(mounting(&[]));
    sweeper.locked_min_age = LOCKED_MIN_AGE;

    let report = sweeper.sweep().await.unwrap();
    assert_eq!(kept(&report, &orphan), KeptReason::Recent);
    assert!(orphan.exists());
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn removes_untouched_leftovers_of_older_versions() {
    let host = Host::new();
    let with_nonce = legacy_dir(&host.legacy(), OLD_NAME);
    let without_nonce = legacy_dir(&host.legacy(), "deployment-12-1700000000");
    let source = legacy_dir(
        &host.sources(),
        "uploaded-source-my-app-3f2504e0-4f89-41d3-9a0c-0305e82c3301",
    );

    let report = host.sweeper(mounting(&[])).sweep().await.unwrap();

    assert_eq!(report.removed.len(), 3, "{report:?}");
    for path in [with_nonce, without_nonce, source] {
        assert!(!path.exists(), "{}", path.display());
    }
    assert!(host.legacy().is_dir());
}

/// An older Temps process sharing the directory may still be deploying from
/// one it created long ago.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn leaves_legacy_directories_something_still_writes_to() {
    let host = Host::new();
    let active = legacy_dir(&host.legacy(), OLD_NAME);
    let source = legacy_dir(
        &host.sources(),
        "uploaded-source-my-app-3f2504e0-4f89-41d3-9a0c-0305e82c3301",
    );
    let mut sweeper = host.sweeper(mounting(&[]));
    sweeper.unlocked_min_age = UNLOCKED_MIN_AGE;

    let report = sweeper.sweep().await.unwrap();
    for path in [active, source] {
        assert_eq!(kept(&report, &path), KeptReason::Recent);
        assert!(path.exists());
    }
}

/// Compose stacks of older versions ran from the checkout, with their data in
/// relative bind mounts.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn never_removes_a_directory_a_container_mounts() {
    let host = Host::new();
    let mounted = legacy_dir(&host.legacy(), OLD_NAME);
    // The mounted path itself need not exist: Docker recreates it.
    let source = mounted.join("repository/data");
    let recreated = host.scratch().path().join(OLD_NAME);
    std::fs::create_dir_all(recreated.join("repository/config")).unwrap();
    std::fs::set_permissions(
        host.scratch().path(),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let orphan = host.orphan().await;

    let report = host
        .sweeper(mounting(&[
            source,
            recreated.join("repository/config"),
            orphan.clone(),
        ]))
        .sweep()
        .await
        .unwrap();

    assert!(report.removed.is_empty(), "{report:?}");
    for path in [mounted, recreated, orphan] {
        assert_eq!(kept(&report, &path), KeptReason::Mounted);
        assert!(path.exists());
    }
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_mount_spelled_through_a_link_still_counts() {
    let host = Host::new();
    let mounted = legacy_dir(&host.legacy(), OLD_NAME);
    let links = tempfile::tempdir().unwrap();
    let alias = links.path().join("alias");
    std::os::unix::fs::symlink(host.legacy(), &alias).unwrap();

    let report = host
        .sweeper(mounting(&[alias.join(OLD_NAME).join("repository/gone")]))
        .sweep()
        .await
        .unwrap();
    assert_eq!(kept(&report, &mounted), KeptReason::Mounted);
}

/// Mounting a parent (a node exporter's `/`) or a sibling says nothing about
/// the directory.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn mounts_outside_the_directory_do_not_keep_it() {
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    let sibling = host.legacy().join(format!("{OLD_NAME}0"));

    host.sweeper(mounting(&[PathBuf::from("/"), host.legacy(), sibling]))
        .sweep()
        .await
        .unwrap();
    assert!(!path.exists());
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn removes_nothing_when_container_mounts_cannot_be_listed() {
    let host = Host::new();
    let orphan = host.orphan().await;
    let legacy = legacy_dir(&host.legacy(), OLD_NAME);

    let error = host.sweeper(None).sweep().await.unwrap_err();
    assert!(error.to_string().contains("container mounts"), "{error}");
    assert!(orphan.exists());
    assert!(legacy.exists());
}

/// A control plane without Docker runs no Compose stacks, so its own
/// abandoned directories are safe to remove; what an older version left could
/// still be mounted by a daemon this process cannot see.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn without_a_docker_daemon_only_released_locks_count() {
    let host = Host::new();
    let orphan = host.orphan().await;
    let legacy = legacy_dir(&host.legacy(), OLD_NAME);

    let report = host
        .sweeper(Some(MountInventory::NoDaemon))
        .sweep()
        .await
        .unwrap();
    assert!(!orphan.exists());
    assert!(matches!(kept(&report, &legacy), KeptReason::Unproven(_)));
    assert!(legacy.exists());
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn leaves_every_other_name_alone() {
    let host = Host::new();
    let mut others = Vec::new();
    for (root, name) in [
        (host.legacy(), "deployment-12"),
        (host.legacy(), "deployment-12-1700000000-backup"),
        (host.legacy(), "notes"),
        (host.sources(), "uploaded-source-my-app"),
        (
            host.sources(),
            "uploaded-source--3f2504e0-4f89-41d3-9a0c-0305e82c3301",
        ),
        (
            host.sources(),
            "uploaded-source-app-3F2504E0-4F89-41D3-9A0C-0305E82C3301",
        ),
        (host.sources(), OLD_NAME),
        (host.sources(), "uploaded-source-é"),
    ] {
        others.push(legacy_dir(&root, name));
    }

    let report = host.sweeper(mounting(&[])).sweep().await.unwrap();
    assert!(report.removed.is_empty(), "{report:?}");
    assert!(report.kept.is_empty(), "{report:?}");
    for path in others {
        assert!(path.exists(), "{}", path.display());
    }
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn follows_no_links() {
    let host = Host::new();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("keep"), "x").unwrap();
    let link = host.legacy().join(OLD_NAME);
    std::os::unix::fs::symlink(outside.path(), &link).unwrap();
    let file = host.legacy().join("deployment-13-1700000000");
    std::fs::write(&file, "x").unwrap();

    let report = host.sweeper(mounting(&[])).sweep().await.unwrap();
    assert_eq!(kept(&report, &link), KeptReason::NotOurs);
    assert_eq!(kept(&report, &file), KeptReason::NotOurs);
    assert!(outside.path().join("keep").exists());

    // Nor a root that is a link.
    std::fs::remove_file(&link).unwrap();
    std::fs::remove_file(&file).unwrap();
    std::fs::remove_dir(host.legacy()).unwrap();
    let victim = legacy_dir(outside.path(), OLD_NAME);
    std::os::unix::fs::symlink(outside.path(), host.legacy()).unwrap();
    let report = host.sweeper(mounting(&[])).sweep().await.unwrap();
    assert!(report.removed.is_empty(), "{report:?}");
    assert!(victim.exists());
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn skips_a_root_other_users_can_rename_entries_of() {
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    std::fs::set_permissions(host.legacy(), std::fs::Permissions::from_mode(0o777)).unwrap();
    let report = host.sweeper(mounting(&[])).sweep().await.unwrap();
    assert!(report.removed.is_empty(), "{report:?}");
    assert!(path.exists());

    // The sticky bit, as on `/tmp`, takes that away.
    std::fs::set_permissions(host.legacy(), std::fs::Permissions::from_mode(0o1777)).unwrap();
    host.sweeper(mounting(&[])).sweep().await.unwrap();
    assert!(!path.exists());
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn the_keep_flag_disables_the_sweep() {
    let host = Host::new();
    let orphan = host.orphan().await;
    // SAFETY: serialized with every test that reads or writes this variable.
    unsafe {
        std::env::set_var("TEMPS_DEPLOYMENT_KEEP_TEMP_FILES", "1");
    }
    let report = host.sweeper(mounting(&[])).sweep().await;
    // SAFETY: see above.
    unsafe {
        std::env::remove_var("TEMPS_DEPLOYMENT_KEEP_TEMP_FILES");
    }
    let report = report.unwrap();
    assert!(report.removed.is_empty() && report.kept.is_empty());
    assert!(orphan.exists());
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn what_cannot_be_removed_is_reported_and_retried() {
    let host = Host::new();
    let orphan = host.orphan().await;
    let sealed = orphan.join("sealed");
    std::fs::create_dir(&sealed).unwrap();
    std::fs::write(sealed.join("file"), "x").unwrap();
    std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&sealed).is_ok() {
        println!("running as root; skipping");
        return;
    }

    let mut sweeper = host.sweeper(mounting(&[]));
    let report = sweeper.sweep().await.unwrap();
    assert!(
        matches!(kept(&report, &orphan), KeptReason::RemoveFailed(_)),
        "{report:?}"
    );
    sweeper.report(&report);
    assert!(sweeper.reported.contains(&orphan));
    assert!(orphan.join(LOCK_FILE_NAME).exists());

    std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o700)).unwrap();
    let report = sweeper.sweep().await.unwrap();
    sweeper.report(&report);
    assert!(!orphan.exists());
    assert!(sweeper.reported.is_empty());
}

#[test]
fn a_time_in_the_future_is_never_old() {
    let future = SystemTime::now() + Duration::from_secs(3600);
    assert!(!is_older_than(future, Duration::ZERO));
    assert!(is_older_than(SystemTime::UNIX_EPOCH, UNLOCKED_MIN_AGE));
}

/// Changing an owner takes root, so the expected owner is changed instead.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn leaves_legacy_directories_that_hold_files_of_another_user() {
    let host = Host::new();
    let legacy = legacy_dir(&host.legacy(), OLD_NAME);
    let orphan = host.orphan().await;
    let mut sweeper = host.sweeper(mounting(&[]));
    sweeper.file_owner = effective_uid() + 1;

    let report = sweeper.sweep().await.unwrap();

    assert_eq!(kept(&report, &legacy), KeptReason::NotOurs);
    assert!(legacy.exists());
    // Its lock proves this one abandoned, whatever wrote to it.
    assert!(!orphan.exists());
}
