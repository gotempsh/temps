// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use chrono::{DateTime, Utc};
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

/// What the database says; an error when it cannot be read.
struct Records(Option<Vec<DeploymentRecord>>);

#[async_trait]
impl DeploymentRecords for Records {
    async fn by_id(&self, ids: &[i32]) -> Result<Vec<DeploymentRecord>, SweepError> {
        let Some(records) = &self.0 else {
            return Err(sea_orm::DbErr::Custom("database is down".to_string()).into());
        };
        Ok(records
            .iter()
            .filter(|record| ids.contains(&record.deployment_id))
            .cloned()
            .collect())
    }

    async fn by_uploaded_source(
        &self,
        paths: &[PathBuf],
    ) -> Result<HashMap<PathBuf, i32>, SweepError> {
        let Some(records) = &self.0 else {
            return Err(sea_orm::DbErr::Custom("database is down".to_string()).into());
        };
        Ok(records
            .iter()
            .flat_map(|record| {
                record
                    .jobs
                    .iter()
                    .filter(|job| job.job_type == "PrepareSourceBundleJob")
                    .filter_map(|job| Some((job.source_dir.clone()?, record.deployment_id)))
            })
            .filter(|(path, _)| paths.contains(path))
            .collect())
    }
}

fn job(job_type: &str) -> JobEvidence {
    JobEvidence {
        job_type: job_type.to_string(),
        source_dir: None,
    }
}

/// An ended deployment that fetched its source to `directory/repository` and
/// then ran `job_types`. By default every change so far is accounted for.
fn deployed(id: i32, directory: &Path, job_types: &[&str]) -> DeploymentRecord {
    let mut download = job("DownloadRepoJob");
    download.source_dir = Some(directory.join("repository"));
    DeploymentRecord {
        deployment_id: id,
        created_at: DateTime::UNIX_EPOCH,
        finished_at: Some(Utc::now() + chrono::Duration::hours(1)),
        ended: true,
        jobs: std::iter::once(download)
            .chain(job_types.iter().map(|name| job(name)))
            .collect(),
    }
}

fn built(id: i32, directory: &Path) -> DeploymentRecord {
    deployed(id, directory, &["BuildImageJob", "DeployImageJob"])
}

fn user() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// A data directory and a stand-in for `/`, swept with no minimum ages unless
/// a test sets them.
struct Host {
    data: tempfile::TempDir,
    top: tempfile::TempDir,
    proc: tempfile::TempDir,
}

/// A `/proc` of a host with nothing mounted but its root, in which nothing
/// uses any directory.
fn quiet_proc() -> tempfile::TempDir {
    let proc = tempfile::tempdir().unwrap();
    for name in ["self", "1"] {
        let process = proc.path().join(name);
        std::fs::create_dir_all(process.join("fd")).unwrap();
        std::fs::write(
            process.join("mountinfo"),
            "25 1 8:1 / / rw - ext4 /dev/sda1 rw\n",
        )
        .unwrap();
    }
    proc
}

impl Host {
    fn new() -> Self {
        let host = Self {
            data: tempfile::tempdir().unwrap(),
            top: tempfile::tempdir().unwrap(),
            proc: quiet_proc(),
        };
        std::fs::create_dir_all(host.legacy()).unwrap();
        set_mode(&host.legacy(), 0o755);
        set_mode(&host.sources(), 0o1777);
        host
    }

    fn top(&self) -> PathBuf {
        self.top.path().canonicalize().unwrap()
    }

    fn scratch(&self) -> DeploymentScratchRoot {
        DeploymentScratchRoot::new(&self.data.path().canonicalize().unwrap())
    }

    fn legacy(&self) -> PathBuf {
        self.top().join("tmp/temps-deployments")
    }

    fn sources(&self) -> PathBuf {
        self.top().join("tmp")
    }

    /// Deployment 12 is known to have built from its usual directory, and
    /// deployment 1 from any.
    fn sweeper(&self, mounts: Option<MountInventory>) -> ScratchSweeper {
        let records = vec![
            built(12, &self.legacy().join(OLD_NAME)),
            deployed(1, Path::new("/elsewhere"), &["BuildImageJob"]),
        ];
        self.sweeper_with(mounts, Some(records))
    }

    fn sweeper_with(
        &self,
        mounts: Option<MountInventory>,
        records: Option<Vec<DeploymentRecord>>,
    ) -> ScratchSweeper {
        let mut sweeper = ScratchSweeper::new(
            &self.scratch(),
            Arc::new(Mounts(mounts)),
            Arc::new(Records(records)),
        );
        sweeper.proc_root = self.proc.path().to_path_buf();
        sweeper.guard = Guard::below(&self.top(), user(), true);
        sweeper.ages = Ages {
            locked: Duration::ZERO,
            unlocked: Duration::ZERO,
            grace: Duration::ZERO,
            recheck: Duration::ZERO,
            last_look: Duration::from_secs(3600),
            records: Duration::from_secs(60),
        };
        sweeper
    }

    /// Sweep the directory named [`OLD_NAME`] with only `record` known, twice:
    /// the first sweep only observes. `Ok` when it was removed.
    async fn judge(&self, record: DeploymentRecord) -> Result<(), KeptReason> {
        self.judge_with(record, |_| {}).await
    }

    async fn judge_with(
        &self,
        record: DeploymentRecord,
        change: impl FnOnce(&mut ScratchSweeper),
    ) -> Result<(), KeptReason> {
        let path = self.legacy().join(OLD_NAME);
        let mut sweeper = self.sweeper_with(mounting(&[]), Some(vec![record]));
        change(&mut sweeper);
        let report = sweep_twice(&mut sweeper).await;
        match report.kept.iter().find(|(kept, _)| *kept == path) {
            Some((_, reason)) => {
                assert!(path.exists());
                Err(reason.clone())
            }
            None => {
                assert!(!path.exists(), "{report:?}");
                assert_eq!(report.removed.len(), 1);
                Ok(())
            }
        }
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

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

async fn sweep_twice(sweeper: &mut ScratchSweeper) -> SweepReport {
    sweeper.sweep().await.unwrap();
    sweeper.sweep().await.unwrap()
}

fn assert_holds_data(result: Result<(), KeptReason>, expected: &str) {
    match result {
        Err(KeptReason::MayHoldData(why)) => assert!(why.contains(expected), "{why}"),
        other => panic!("{other:?}"),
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
const OLD_SOURCE: &str = "uploaded-source-my-app-3f2504e0-4f89-41d3-9a0c-0305e82c3301";

fn told(sweeper: &ScratchSweeper, path: &Path) -> Option<String> {
    let (reason, _) = sweeper.seen.get(path)?.told.clone()?;
    Some(reason)
}

fn kept(report: &SweepReport, path: &Path) -> KeptReason {
    report
        .kept
        .iter()
        .find(|(kept, _)| kept == path)
        .unwrap_or_else(|| panic!("{} not in {report:?}", path.display()))
        .1
        .clone()
}

/// Whatever the records say of it, and however old it is.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn what_a_killed_process_left_in_the_scratch_root_is_only_reported() {
    let host = Host::new();
    let orphan = host.orphan().await;
    let unlocked = host.orphan().await;
    std::fs::remove_file(unlocked.join(LOCK_FILE_NAME)).unwrap();
    let live = host.scratch().create(2).await.unwrap();

    let mut sweeper = host.sweeper(mounting(&[]));
    let report = sweep_twice(&mut sweeper).await;
    sweeper.report(&report).await.unwrap();

    assert!(report.removed.is_empty(), "{report:?}");
    assert_eq!(kept(&report, live.path()), KeptReason::InUse);
    let text = std::fs::read_to_string(host.scratch().path().join(notice::REPORT_FILE)).unwrap();
    assert!(!text.contains(live.path().to_str().unwrap()));
    let list: serde_json::Value = serde_json::from_str(&text).unwrap();
    for path in [orphan, unlocked] {
        assert_eq!(kept(&report, &path), KeptReason::LeftBehind);
        assert!(path.join("repository/blob").exists());
        let mut entries = list["directories"].as_array().unwrap().iter();
        let entry = entries.find(|entry| entry["path"] == path.to_str().unwrap());
        let bytes = entry.unwrap()["bytes"].as_u64().unwrap();
        assert!(bytes >= 256 * 1024, "{bytes}");
        assert!(told(&sweeper, &path).unwrap().contains("left behind"));
    }
}

/// Its job may not have taken the lock yet, which looking at it would do.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_recent_scratch_directory_is_not_looked_at() {
    let host = Host::new();
    let orphan = host.orphan().await;
    let mut sweeper = host.sweeper(mounting(&[]));
    sweeper.ages.locked = LOCKED_MIN_AGE;
    let report = sweeper.sweep().await.unwrap();
    assert_eq!(kept(&report, &orphan), KeptReason::Recent);
}

#[test]
fn a_lock_tells_whether_a_directory_is_in_use() {
    let dir = tempfile::tempdir().unwrap();
    assert!(!is_locked(dir.path()).unwrap());
    let lock = dir.path().join(LOCK_FILE_NAME);
    let held = std::fs::File::create(&lock).unwrap();
    assert!(!is_locked(dir.path()).unwrap());
    held.try_lock().unwrap();
    assert!(is_locked(dir.path()).unwrap());

    // A link is not followed.
    drop(held);
    let target = dir.path().join("target");
    std::fs::rename(&lock, &target).unwrap();
    std::os::unix::fs::symlink(&target, &lock).unwrap();
    assert!(is_locked(dir.path()).is_err());
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn removes_untouched_leftovers_of_older_versions() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let with_nonce = legacy_dir(&host.legacy(), OLD_NAME);
    let without_nonce = legacy_dir(&host.legacy(), "deployment-13-1700000000");
    let source = legacy_dir(&host.sources(), OLD_SOURCE);
    std::fs::write(with_nonce.join("source.tar.gz"), "x").unwrap();
    let mut uploaded = deployed(14, &source, &["BuildImageJob"]);
    uploaded.jobs[0].job_type = "PrepareSourceBundleJob".to_string();
    uploaded.jobs[0].source_dir = Some(source.clone());
    let mut sweeper = host.sweeper_with(
        mounting(&[]),
        Some(vec![
            built(12, &with_nonce),
            built(13, &without_nonce),
            uploaded,
        ]),
    );

    let report = sweep_twice(&mut sweeper).await;

    assert_eq!(report.removed.len(), 3, "{report:?}");
    for path in [with_nonce, without_nonce, source] {
        assert!(!path.exists(), "{}", path.display());
    }
    assert!(host.legacy().is_dir());
}

/// On Linux before 5.8 the sweep keeps every old directory, and says why.
/// Simulated, to run on any kernel.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn on_a_kernel_that_does_not_tell_mounts_apart_everything_is_kept() {
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    let mut sweeper = host.sweeper(mounting(&[]));
    sweeper.guard = sweeper.guard.clone().without_mount_ids();
    let report = sweep_twice(&mut sweeper).await;
    assert!(report.removed.is_empty(), "{report:?}");
    match kept(&report, &path) {
        KeptReason::NotOurs(why) => assert!(why.contains("does not tell apart"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert!(path.join("repository/blob").is_file());
}

/// An older Temps process sharing the directory may still be deploying from
/// one it created long ago.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn leaves_legacy_directories_something_still_writes_to() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let active = legacy_dir(&host.legacy(), OLD_NAME);
    let source = legacy_dir(&host.sources(), OLD_SOURCE);
    let mut sweeper = host.sweeper(mounting(&[]));
    sweeper.ages.unlocked = UNLOCKED_MIN_AGE;

    let report = sweep_twice(&mut sweeper).await;
    assert_eq!(kept(&report, &active), KeptReason::Recent);
    for path in [active, source] {
        assert!(path.exists());
    }
}

/// Compose stacks of older versions ran from the checkout, with their data in
/// relative bind mounts.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn never_removes_a_directory_a_container_mounts() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let mounted = legacy_dir(&host.legacy(), OLD_NAME);
    // The mounted path itself need not exist: Docker recreates it.
    let source = mounted.join("repository/data");
    let report = host.sweeper(mounting(&[source])).sweep().await.unwrap();
    assert!(report.removed.is_empty(), "{report:?}");
    assert_eq!(kept(&report, &mounted), KeptReason::Mounted);
    assert!(mounted.exists());
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_mount_spelled_through_a_link_still_counts() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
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

/// Whichever container has all of it may come to use the directory.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_container_that_mounts_a_parent_keeps_its_directories() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let links = tempfile::tempdir().unwrap();
    let alias = links.path().join("alias");
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    std::os::unix::fs::symlink(host.sources(), &alias).unwrap();
    for source in [path.clone(), host.legacy(), host.sources(), alias] {
        let report = sweep_twice(&mut host.sweeper(mounting(&[source]))).await;
        assert_eq!(kept(&report, &path), KeptReason::Mounted);
        assert!(path.join("repository/blob").exists());
    }
}

/// Mounting the whole host (as a node exporter does) or a sibling says nothing
/// about the directory.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn mounts_outside_the_directory_do_not_keep_it() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    let sibling = host.legacy().join(format!("{OLD_NAME}0"));

    let mut sweeper = host.sweeper(mounting(&[PathBuf::from("/"), sibling]));
    sweep_twice(&mut sweeper).await;
    assert!(!path.exists());
}

/// Nor when the records cannot be read. The rest is reported all the same.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn removes_nothing_when_docker_or_the_records_cannot_be_asked() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let orphan = host.orphan().await;
    let (path, mut sweeper) = ready_to_remove(&host).await;
    let (mounts, records) = (sweeper.mounts.clone(), sweeper.records.clone());
    for (docker, expected) in [(true, "container mounts"), (false, "deployment records")] {
        if docker {
            sweeper.mounts = Arc::new(Mounts(None));
        } else {
            sweeper.records = Arc::new(Records(None));
        }
        let report = sweep_twice(&mut sweeper).await;
        match kept(&report, &path) {
            KeptReason::Waiting(why) => assert!(why.contains(expected), "{why}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(kept(&report, &orphan), KeptReason::LeftBehind);
        assert!(path.join("repository/blob").exists());
        sweeper.report(&report).await.unwrap();
        let listing = host.scratch().path().join(notice::REPORT_FILE);
        let listed = std::fs::read_to_string(listing).unwrap();
        for listed_path in [&path, &orphan] {
            assert!(listed.contains(listed_path.to_str().unwrap()), "{listed}");
        }
        assert!(listed.contains(expected) && !listed.contains("null"));
        sweeper.mounts = mounts.clone();
        sweeper.records = records.clone();
    }
    // What was seen of it before still stands.
    sweeper.sweep().await.unwrap();
    assert!(!path.exists());
}

/// Not being able to list it is not the same as nothing being there.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_scratch_root_that_cannot_be_listed_is_reported() {
    let host = Host::new();
    let root = host.scratch().path().to_path_buf();
    let report = host.sweeper(mounting(&[])).sweep().await.unwrap();
    assert!(report.kept.is_empty(), "{report:?}");
    std::fs::write(&root, "not a directory").unwrap();
    let report = host.sweeper(mounting(&[])).sweep().await.unwrap();
    assert!(
        matches!(kept(&report, &root), KeptReason::Unproven(why) if why.contains("cannot list"))
    );
}

/// What an older version left could be mounted by a daemon this process
/// cannot ask.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn without_a_docker_daemon_nothing_is_removed() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let legacy = legacy_dir(&host.legacy(), OLD_NAME);
    let mut sweeper = host.sweeper(Some(MountInventory::NoDaemon));
    let report = sweep_twice(&mut sweeper).await;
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
    for path in [&link, &file] {
        assert!(matches!(kept(&report, path), KeptReason::NotOurs(_)));
    }
    assert!(outside.path().join("keep").exists());

    // Nor a root that is a link, which is reported as such.
    std::fs::remove_file(&link).unwrap();
    std::fs::remove_file(&file).unwrap();
    std::fs::remove_dir(host.legacy()).unwrap();
    let victim = legacy_dir(outside.path(), OLD_NAME);
    std::os::unix::fs::symlink(outside.path(), host.legacy()).unwrap();
    let mut sweeper = host.sweeper(mounting(&[]));
    for _ in 0..2 {
        let report = sweep_twice(&mut sweeper).await;
        assert!(report.removed.is_empty(), "{report:?}");
        assert!(matches!(
            kept(&report, &host.legacy()),
            KeptReason::Unproven(_)
        ));
        sweeper.report(&report).await.unwrap();
        assert!(told(&sweeper, &host.legacy()).is_some());
    }
    assert!(victim.exists());
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn keeps_what_is_in_a_root_other_users_can_rename_entries_of() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    set_mode(&host.legacy(), 0o777);
    let report = sweep_twice(&mut host.sweeper(mounting(&[]))).await;
    assert!(matches!(kept(&report, &path), KeptReason::NotOurs(_)));
    assert!(path.exists());

    // The sticky bit, as on `/tmp`, takes that away.
    set_mode(&host.legacy(), 0o1777);
    sweep_twice(&mut host.sweeper(mounting(&[]))).await;
    assert!(!path.exists());
}

const KEPT: &str = "TEMPS_TEST_SWEEP_KEEPS";
const KEEP_FLAG: &str = "TEMPS_DEPLOYMENT_KEEP_TEMP_FILES";

/// Run one test of this file in a process of its own, for its environment.
fn run_alone(test: &str, set: impl FnOnce(&mut std::process::Command)) -> String {
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "--nocapture"])
        .arg(format!("scratch::sweep::tests::{test}"));
    set(&mut command);
    let output = command.output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(output.status.success(), "{text}");
    text
}

/// Whatever it is set to.
#[test]
fn the_keep_flag_disables_the_sweep() {
    for value in [&b"1"[..], b"", b"\xff"] {
        let text = run_alone("sweeps_with_the_keep_flag", |command| {
            let value = <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(value);
            command.env(KEPT, "1").env(KEEP_FLAG, value);
        });
        assert!(text.contains("swept with the flag"), "{text}");
    }
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn sweeps_with_the_keep_flag() {
    #[allow(
        clippy::disallowed_methods,
        reason = "set by the test that starts this one as a process of its own"
    )]
    if std::env::var_os(KEPT).is_none() {
        return;
    }
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    let listing = host.scratch().path().join(notice::REPORT_FILE);
    std::fs::create_dir(host.scratch().path()).unwrap();
    std::fs::write(&listing, "kept").unwrap();
    let mut sweeper = host.sweeper(mounting(&[]));
    let report = sweep_twice(&mut sweeper).await;
    sweeper.report(&report).await.unwrap();
    assert!(report.removed.is_empty() && report.kept.is_empty());
    assert!(path.exists());
    assert_eq!(std::fs::read_to_string(listing).unwrap(), "kept");
    println!("swept with the flag");
}

/// Nothing is left out without a word.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn more_directories_than_are_looked_at_are_reported() {
    let host = Host::new();
    for name in ["deployment-13-1700000000", "deployment-14-1700000000"] {
        legacy_dir(&host.legacy(), name);
    }
    host.orphan().await;
    host.orphan().await;
    for name in ["notes", "deployment-x"] {
        std::fs::write(host.scratch().path().join(name), "x").unwrap();
    }
    for (limit, truncated) in [(2, true), (3, false)] {
        let mut sweeper = host.sweeper(mounting(&[]));
        sweeper.limit = limit;
        let report = sweeper.sweep().await.unwrap();
        for root in [host.legacy(), host.scratch().path().to_path_buf()] {
            let told = report.kept.iter().any(|(path, reason)| {
                *path == root
                    && matches!(reason, KeptReason::Unproven(why) if why.contains("not listed"))
            });
            assert_eq!(told, truncated, "{}", root.display());
        }
        assert!(report.kept.len() >= 4, "{report:?}");
    }
}

/// A query that waits for a lock, when the sweep starts and after the
/// directory was renamed.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn records_that_do_not_answer_keep_the_directory() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    struct Stalling {
        calls: std::sync::atomic::AtomicUsize,
        stable: usize,
        records: Records,
    }
    #[async_trait]
    impl DeploymentRecords for Stalling {
        async fn by_id(&self, ids: &[i32]) -> Result<Vec<DeploymentRecord>, SweepError> {
            if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= self.stable {
                std::future::pending::<()>().await;
            }
            self.records.by_id(ids).await
        }

        async fn by_uploaded_source(
            &self,
            paths: &[PathBuf],
        ) -> Result<HashMap<PathBuf, i32>, SweepError> {
            self.records.by_uploaded_source(paths).await
        }
    }
    for stable in [0, BEFORE, RENAMED] {
        let host = Host::new();
        let (path, mut sweeper) = ready_to_remove(&host).await;
        sweeper.ages.records = Duration::from_millis(200);
        sweeper.records = Arc::new(Stalling {
            calls: Default::default(),
            stable,
            records: Records(Some(vec![built(12, &path)])),
        });
        let report = sweeper.sweep().await.unwrap();
        match kept(&report, &path) {
            KeptReason::Waiting(why) => assert!(why.contains("took longer"), "{why}"),
            other => panic!("{other:?}"),
        }
        assert!(path.join("repository/blob").exists());
        assert!(!aside(&path).exists());
    }
}

#[test]
fn a_time_in_the_future_is_never_old() {
    let future = SystemTime::now() + Duration::from_secs(3600);
    assert!(!is_older_than(future, Duration::ZERO));
    assert!(is_older_than(SystemTime::UNIX_EPOCH, UNLOCKED_MIN_AGE));
}

/// Changing an owner takes root, so the expected owner is changed otherwise.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn keeps_what_belongs_to_another_user() {
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    let mut sweeper = host.sweeper(mounting(&[]));
    sweeper.guard = Guard::below(&host.top(), user() + 1, true);
    let report = sweep_twice(&mut sweeper).await;
    assert!(matches!(kept(&report, &path), KeptReason::NotOurs(_)));
    assert!(path.exists());

    if user() == 0 {
        let blob = path.join("repository/blob");
        std::os::unix::fs::lchown(&blob, Some(4242), None).unwrap();
        let outcome = host.judge(built(12, &path)).await;
        assert!(
            matches!(outcome, Err(KeptReason::NotOurs(_))),
            "{outcome:?}"
        );
    }
}

/// The case this must never get wrong: data in a relative volume of a stack,
/// wherever the deployment got to and whatever its files look like.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn never_removes_what_compose_may_have_run_in() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    for job_types in [
        &["DeployComposeJob"][..],
        &["BuildImageJob", "DeployComposeJob"],
        &["DeployFromAPlugin"],
    ] {
        let outcome = host.judge(deployed(12, &path, job_types)).await;
        assert!(
            matches!(&outcome, Err(KeptReason::Unproven(why)) if why.contains(job_types[job_types.len() - 1])),
            "{outcome:?}"
        );
    }
    // Planned only, after a download that failed.
    let mut failed = deployed(12, &path, &["DeployComposeJob"]);
    failed.jobs[0].source_dir = None;
    assert!(matches!(
        host.judge(failed).await,
        Err(KeptReason::Unproven(_))
    ));
    // The same tree goes if only a build used it.
    assert_eq!(host.judge(built(12, &path)).await, Ok(()));
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn keeps_what_changed_after_a_build_deployment_ended() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    let mut record = built(12, &path);
    record.finished_at = Some(Utc::now() - chrono::Duration::hours(1));
    assert_holds_data(host.judge(record).await, "was written after");
    assert_eq!(host.judge(built(12, &path)).await, Ok(()));
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn keeps_unexpected_contents_of_any_legacy_directory() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    let repository = path.join("repository");

    let rescued = path.join("rescued");
    std::fs::create_dir(&rescued).unwrap();
    assert_holds_data(host.judge(built(12, &path)).await, "rescued");
    std::fs::remove_dir(&rescued).unwrap();

    let database = repository.join("app.sqlite3");
    std::fs::write(&database, "x").unwrap();
    assert_holds_data(host.judge(built(12, &path)).await, "app.sqlite3");
    std::fs::remove_file(&database).unwrap();

    let link = repository.join("second-name");
    std::fs::hard_link(repository.join("blob"), &link).unwrap();
    assert_holds_data(host.judge(built(12, &path)).await, "hard link");
    std::fs::remove_file(&link).unwrap();

    assert_eq!(host.judge(built(12, &path)).await, Ok(()));
}

/// A deleted project, another installation sharing `/tmp`, a new database.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn keeps_a_legacy_directory_no_deployment_accounts_for() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    for record in [
        built(99, &path),
        built(12, Path::new("/tmp/temps-deployments/another")),
    ] {
        assert!(matches!(
            host.judge(record).await,
            Err(KeptReason::Unproven(_))
        ));
    }
    let mut running = built(12, &path);
    running.ended = false;
    assert!(matches!(
        host.judge(running).await,
        Err(KeptReason::Waiting(_))
    ));
    assert_eq!(host.judge(built(12, &path)).await, Ok(()));
}

/// By a clock that nobody can set, and from the start again after a restart.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn an_operator_has_time_to_look_at_a_directory_before_it_is_removed() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    let mut sweeper = host.sweeper(mounting(&[]));
    sweeper.ages.grace = LEGACY_GRACE;
    let report = sweep_twice(&mut sweeper).await;
    assert_eq!(kept(&report, &path), KeptReason::Grace);
    // Announced, with its size.
    sweeper.report(&report).await.unwrap();
    assert!(told(&sweeper, &path).is_some());
    let listed = std::fs::read_to_string(host.scratch().path().join(notice::REPORT_FILE)).unwrap();
    assert!(
        listed.contains(OLD_NAME) && !listed.contains("null"),
        "{listed}"
    );

    let Some(long_ago) = Instant::now().checked_sub(LEGACY_GRACE) else {
        println!("this host has not run for as long; skipping the rest");
        return;
    };
    let seen_since = |sweeper: &mut ScratchSweeper, since| {
        for seen in sweeper.seen.values_mut() {
            seen.since = since;
        }
    };
    seen_since(&mut sweeper, long_ago + Duration::from_secs(60));
    let report = sweeper.sweep().await.unwrap();
    assert_eq!(kept(&report, &path), KeptReason::Grace);
    seen_since(&mut sweeper, long_ago);
    sweeper.sweep().await.unwrap();
    assert!(!path.exists());
}

/// What was looked at is not what would be removed any more.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn an_operator_is_told_again_when_what_will_be_removed_changes() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    let mut sweeper = host.sweeper(mounting(&[]));
    sweeper.ages.grace = LEGACY_GRACE;
    let mut told = Vec::new();
    for change in [false, false, true, false] {
        tokio::time::sleep(Duration::from_millis(20)).await;
        if change {
            std::fs::write(path.join("repository/blob"), "other").unwrap();
        }
        let report = sweeper.sweep().await.unwrap();
        assert_eq!(kept(&report, &path), KeptReason::Grace);
        sweeper.report(&report).await.unwrap();
        told.push(sweeper.seen[&path].told.clone().unwrap());
        assert_eq!(told.last().unwrap().1, sweeper.seen[&path].proof);
    }
    assert!(told[0] == told[1] && told[1] != told[2] && told[2] == told[3]);

    // The same reason to keep it is told once, whatever is in it.
    let mut sweeper = host.sweeper(None);
    let reason = KeptReason::LeftBehind;
    for bytes in [1, 2] {
        let proof = told[bytes as usize].1;
        let bytes = Some(bytes);
        sweeper.remember(&path, true, Found { proof, bytes }, &reason);
        let mut report = SweepReport::default();
        report.kept.push((path.clone(), reason.clone()));
        sweeper.report(&report).await.unwrap();
        assert_eq!(sweeper.seen[&path].told, Some((reason.to_string(), None)));
    }
}

/// Not when the directory was first found to qualify: the rest of a sweep may
/// take long, or never get to the report.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn the_time_to_look_begins_when_an_operator_is_told() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    let mut sweeper = host.sweeper(mounting(&[]));
    sweeper.ages.grace = LEGACY_GRACE;
    let report = sweep_twice(&mut sweeper).await;
    assert_eq!(kept(&report, &path), KeptReason::Grace);
    // Told by the sweep itself, before any report.
    assert_eq!(told(&sweeper, &path), Some(KeptReason::Grace.to_string()));

    let Some(long_ago) = Instant::now().checked_sub(LEGACY_GRACE) else {
        println!("this host has not run for as long; skipping the rest");
        return;
    };
    // Found to qualify long ago, but nobody was told.
    let seen = sweeper.seen.get_mut(&path).unwrap();
    seen.since = long_ago;
    seen.told = None;
    let report = sweeper.sweep().await.unwrap();
    assert_eq!(kept(&report, &path), KeptReason::Grace);
    assert!(path.exists());
    assert!(told(&sweeper, &path).is_some());
    assert!(sweeper.seen[&path].since.elapsed() < LEGACY_GRACE);
}

/// The time to look begins when there is something to look at, not while it
/// is kept for another reason.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn the_time_to_look_begins_when_a_directory_qualifies() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    let mut sweeper = host.sweeper(mounting(&[]));
    sweeper.ages.unlocked = UNLOCKED_MIN_AGE;
    let report = sweeper.sweep().await.unwrap();
    assert_eq!(kept(&report, &path), KeptReason::Recent);
    sweeper.ages.unlocked = Duration::ZERO;
    let report = sweeper.sweep().await.unwrap();
    assert_eq!(kept(&report, &path), KeptReason::Grace);
    sweeper.sweep().await.unwrap();
    assert!(!path.exists());
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_legacy_directory_must_be_seen_unchanged_first() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let (path, mut sweeper) = ready_to_remove(&host).await;
    // Something changed in between, deep in the tree.
    tokio::time::sleep(Duration::from_millis(20)).await;
    std::fs::write(path.join("repository/blob"), "other").unwrap();
    let report = sweeper.sweep().await.unwrap();
    assert_eq!(kept(&report, &path), KeptReason::Grace);
    sweeper.sweep().await.unwrap();
    assert!(!path.exists());
}

/// Whatever this process can read, what it cannot see leaves no trace.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn removes_nothing_from_older_versions_unless_it_is_root() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let path = host.legacy().join(OLD_NAME);
    fill(&path);
    let outcome = host
        .judge_with(built(12, &path), |sweeper| {
            sweeper.guard = Guard::below(&host.top(), user(), false)
        })
        .await;
    assert!(
        matches!(outcome, Err(KeptReason::Unproven(_))),
        "{outcome:?}"
    );
    assert_eq!(host.judge(built(12, &path)).await, Ok(()));
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_directory_a_process_uses_or_that_is_bind_mounted_is_kept() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    let proc = quiet_proc();
    let process = proc.path().join("42");
    std::fs::create_dir_all(process.join("fd")).unwrap();
    let own = proc.path().join("self/mountinfo");
    std::os::unix::fs::symlink(path.join("repository/blob"), process.join("fd/3")).unwrap();
    let mut sweeper = host.sweeper(mounting(&[]));
    sweeper.proc_root = proc.path().to_path_buf();
    let report = sweep_twice(&mut sweeper).await;
    assert!(
        matches!(kept(&report, &path), KeptReason::Used(_)),
        "{report:?}"
    );

    std::fs::remove_dir_all(&process).unwrap();
    let bind = host.sources();
    std::fs::write(
        &own,
        format!(
            "25 1 8:1 / / rw - ext4 x rw\n26 25 8:1 /x {} rw - ext4 x rw\n",
            bind.display()
        ),
    )
    .unwrap();
    let report = sweep_twice(&mut sweeper).await;
    assert!(
        matches!(kept(&report, &path), KeptReason::Unproven(_)),
        "{report:?}"
    );
}

/// Once, not every hour; and again when the reason changes.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn an_operator_is_told_what_is_kept_how_large_it_is_and_why() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    std::fs::write(path.join("repository/app.db"), "x").unwrap();
    let mut sweeper = host.sweeper(mounting(&[]));
    sweeper.ages.recheck = RECHECK_KEPT;
    let listed = || std::fs::read(host.scratch().path().join(notice::REPORT_FILE));

    for _ in 0..2 {
        let report = sweeper.sweep().await.unwrap();
        sweeper.report(&report).await.unwrap();
        let reason = told(&sweeper, &path).unwrap();
        assert!(reason.contains("app.db"), "{reason}");
        let list: serde_json::Value = serde_json::from_slice(&listed().unwrap()).unwrap();
        let entry = &list["directories"][0];
        assert_eq!(entry["path"], path.to_str().unwrap());
        assert_eq!(entry["reason"], reason);
        assert!(entry["bytes"].as_u64().unwrap() >= 256 * 1024, "{entry}");
    }
    let mode = std::fs::metadata(host.scratch().path().join(notice::REPORT_FILE))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);

    // Read again only after a while.
    std::fs::remove_file(path.join("repository/app.db")).unwrap();
    let report = sweep_twice(&mut sweeper).await;
    assert!(matches!(kept(&report, &path), KeptReason::MayHoldData(_)));
    for seen in sweeper.seen.values_mut() {
        seen.kept_until = None;
    }
    sweep_twice(&mut sweeper).await;
    assert!(!path.exists());
    sweeper.report(&SweepReport::default()).await.unwrap();
    let list: serde_json::Value = serde_json::from_slice(&listed().unwrap()).unwrap();
    assert_eq!(list["directories"], serde_json::json!([]));
    // Where there never was anything to tell, nothing is written.
    let host = Host::new();
    let report = SweepReport::default();
    host.sweeper(mounting(&[])).report(&report).await.unwrap();
    assert!(!host.scratch().path().exists());
}

/// One path that JSON cannot hold does not take the rest with it.
#[test]
fn every_path_can_be_listed() {
    use std::os::unix::ffi::OsStrExt;
    let root = tempfile::tempdir().unwrap();
    let odd = Path::new(std::ffi::OsStr::from_bytes(b"/data/\xff/deployment"));
    let kept: Vec<_> = [odd, Path::new("/tmp/é")]
        .map(|path| KeptDirectory {
            path: path.to_path_buf(),
            bytes: None,
            reason: "x".to_string(),
        })
        .into();
    notice::write_report(root.path(), &kept).unwrap();
    let text = std::fs::read(root.path().join(notice::REPORT_FILE)).unwrap();
    let list: serde_json::Value = serde_json::from_slice(&text).unwrap();
    assert_eq!(list["directories"][0]["path"], "/data/\\xff/deployment");
    assert_eq!(list["directories"][1]["path"], "/tmp/é");
}

/// Only where there is none is there nothing to update.
#[test]
fn a_report_that_cannot_be_looked_at_is_an_error() {
    let root = tempfile::tempdir().unwrap();
    assert!(notice::write_report(root.path(), &[]).is_ok());
    let file = root.path().join("file");
    std::fs::write(&file, "x").unwrap();
    let written = notice::write_report(&file, &[]);
    assert!(
        matches!(written, Err(SweepError::State { .. })),
        "{written:?}"
    );
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_legacy_directory_in_use_is_listed_too() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    let mut sweeper = host.sweeper(mounting(std::slice::from_ref(&path)));
    let report = sweeper.sweep().await.unwrap();
    sweeper.report(&report).await.unwrap();
    let listed = std::fs::read_to_string(host.scratch().path().join(notice::REPORT_FILE)).unwrap();
    assert!(
        listed.contains(OLD_NAME) && listed.contains("container"),
        "{listed}"
    );
}

/// Docker, the records and `/proc` are asked when a sweep starts, before a
/// directory is renamed to remove it, and then once more.
const BEFORE: usize = 1;
const RENAMED: usize = 2;

/// What is seen there, as it is first and as it is later.
struct Changing {
    calls: std::sync::atomic::AtomicUsize,
    /// How often it is asked for before it changes.
    stable: usize,
    then: Vec<PathBuf>,
    /// Runs when the list is asked for after that.
    meanwhile: Box<dyn Fn() + Send + Sync>,
}

#[async_trait]
impl ContainerMounts for Changing {
    async fn inventory(&self) -> Result<MountInventory, SweepError> {
        let calls = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if calls < self.stable {
            return Ok(MountInventory::Known(Vec::new()));
        }
        (self.meanwhile)();
        Ok(MountInventory::Known(self.then.clone()))
    }
}

/// Records that change after they were read `stable` times.
struct ChangingRecords {
    calls: std::sync::atomic::AtomicUsize,
    stable: usize,
    first: Records,
    then: Records,
}

impl ChangingRecords {
    fn now(&self) -> &Records {
        match self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            call if call < self.stable => &self.first,
            _ => &self.then,
        }
    }
}

#[async_trait]
impl DeploymentRecords for ChangingRecords {
    async fn by_id(&self, ids: &[i32]) -> Result<Vec<DeploymentRecord>, SweepError> {
        self.now().by_id(ids).await
    }

    async fn by_uploaded_source(
        &self,
        paths: &[PathBuf],
    ) -> Result<HashMap<PathBuf, i32>, SweepError> {
        self.first.by_uploaded_source(paths).await
    }
}

/// Seen once and cleared, then about to be removed by the next sweep.
async fn ready_to_remove(host: &Host) -> (PathBuf, ScratchSweeper) {
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    let mut sweeper = host.sweeper(mounting(&[]));
    let report = sweeper.sweep().await.unwrap();
    assert_eq!(kept(&report, &path), KeptReason::Grace);
    (path, sweeper)
}

/// What it is called while it is removed.
fn aside(path: &Path) -> PathBuf {
    path.with_file_name(format!("temps-removing-{OLD_NAME}"))
}

/// It knows the directory by its name, not by what it is called meanwhile.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_container_that_comes_during_a_sweep_keeps_its_directory() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    for stable in [BEFORE, RENAMED] {
        let host = Host::new();
        let (path, mut sweeper) = ready_to_remove(&host).await;
        sweeper.mounts = Arc::new(Changing {
            calls: Default::default(),
            stable,
            then: vec![path.join("repository")],
            meanwhile: Box::new(|| {}),
        });
        let report = sweeper.sweep().await.unwrap();
        assert_eq!(kept(&report, &path), KeptReason::Mounted);
        assert!(path.join("repository/blob").exists());
        assert!(!aside(&path).exists());
    }
}

/// Another engine's container, which asking Docker again does not show.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_process_that_starts_during_a_sweep_keeps_its_directory() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    for (stable, bind_mounted) in [
        (BEFORE, false),
        (BEFORE, true),
        (RENAMED, false),
        (RENAMED, true),
    ] {
        let host = Host::new();
        let proc = quiet_proc();
        let own = proc.path().join("self/mountinfo");
        let (path, mut sweeper) = ready_to_remove(&host).await;
        let fd = proc.path().join("42/fd");
        let root = host.sources();
        let target = match stable {
            BEFORE => path.join("repository/blob"),
            _ => aside(&path).join("repository/blob"),
        };
        sweeper.proc_root = proc.path().to_path_buf();
        sweeper.mounts = Arc::new(Changing {
            calls: Default::default(),
            stable,
            then: Vec::new(),
            meanwhile: Box::new(move || {
                if bind_mounted {
                    let bind = format!("26 25 8:1 /x {} rw - ext4 x rw\n", root.display());
                    let mounts = std::fs::read_to_string(&own).unwrap() + &bind;
                    std::fs::write(&own, mounts).unwrap();
                } else {
                    std::fs::create_dir_all(&fd).unwrap();
                    std::os::unix::fs::symlink(&target, fd.join("3")).unwrap();
                }
            }),
        });
        let report = sweeper.sweep().await.unwrap();
        match kept(&report, &path) {
            KeptReason::Used(_) if !bind_mounted => {}
            KeptReason::Unproven(_) if bind_mounted => {}
            other => panic!("{other:?}"),
        }
        assert!(path.join("repository/blob").exists());
        assert!(!aside(&path).exists());
    }
}

/// Deleted, or changed in what it accounts for, while the directory was read.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn records_that_change_during_a_sweep_keep_the_directory() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let mut running = built(12, Path::new("/set below"));
    running.ended = false;
    let mut longer = built(12, Path::new("/set below"));
    longer.finished_at = Some(Utc::now() + chrono::Duration::hours(3));

    for stable in [BEFORE, RENAMED] {
        for then in [Vec::new(), vec![running.clone()], vec![longer.clone()]] {
            let host = Host::new();
            let (path, mut sweeper) = ready_to_remove(&host).await;
            let deleted = then.is_empty();
            let then = then
                .into_iter()
                .map(|mut record| {
                    record.jobs[0].source_dir = Some(path.join("repository"));
                    record
                })
                .collect();
            sweeper.records = Arc::new(ChangingRecords {
                calls: Default::default(),
                stable,
                first: Records(Some(vec![built(12, &path)])),
                then: Records(Some(then)),
            });
            let report = sweeper.sweep().await.unwrap();
            let reason = kept(&report, &path);
            assert_eq!(
                matches!(reason, KeptReason::Unproven(_)),
                deleted,
                "{reason}"
            );
            assert!(path.join("repository/blob").exists());
        }
    }
}

/// What was answered long ago may no longer be so.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_slow_last_look_keeps_the_directory() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let (path, mut sweeper) = ready_to_remove(&host).await;
    sweeper.ages.last_look = Duration::from_millis(100);
    sweeper.mounts = Arc::new(Changing {
        calls: Default::default(),
        stable: RENAMED,
        then: Vec::new(),
        meanwhile: Box::new(|| std::thread::sleep(Duration::from_millis(300))),
    });
    let report = sweeper.sweep().await.unwrap();
    assert!(matches!(kept(&report, &path), KeptReason::Waiting(_)));
    assert!(path.join("repository/blob").exists());

    // Having been renamed, it has to be seen unchanged again.
    sweeper.ages.last_look = Duration::from_secs(3600);
    let report = sweeper.sweep().await.unwrap();
    assert_eq!(kept(&report, &path), KeptReason::Grace);
    // Its deployment ended before that, so it does not account for it.
    let mut record = built(12, &path);
    record.finished_at = Some(Utc::now() - chrono::Duration::hours(1));
    sweeper.records = Arc::new(Records(Some(vec![record])));
    for _ in 0..3 {
        let report = sweeper.sweep().await.unwrap();
        let reason = kept(&report, &path);
        assert!(matches!(reason, KeptReason::MayHoldData(_)), "{reason}");
    }
    assert!(path.join("repository/blob").exists());
}

/// Whoever wrote there may be gone by the time anybody looks at `/proc`.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn what_is_written_during_the_last_look_is_kept() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    for (stable, write) in [(BEFORE, true), (RENAMED, true), (RENAMED, false)] {
        let host = Host::new();
        let (path, mut sweeper) = ready_to_remove(&host).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let now_at = match stable {
            BEFORE => path.clone(),
            _ => aside(&path),
        };
        let changing = Arc::new(Changing {
            calls: Default::default(),
            stable,
            then: Vec::new(),
            meanwhile: Box::new(move || {
                // Nothing of it is open here, which would show as a use.
                for entry in std::fs::read_dir("/proc/self/fd").unwrap().flatten() {
                    let open = std::fs::read_link(entry.path()).unwrap_or_default();
                    assert!(!open.starts_with(&now_at), "{}", open.display());
                }
                assert!(now_at.join("repository/blob").exists());
                if write {
                    std::fs::write(now_at.join("repository/new"), "data").unwrap();
                }
            }),
        });
        sweeper.mounts = changing.clone();
        let report = sweeper.sweep().await.unwrap();
        let calls = changing.calls.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(calls, stable + 1);
        if write {
            assert_eq!(kept(&report, &path), KeptReason::Recent);
            let written = std::fs::read_to_string(path.join("repository/new"));
            assert_eq!(written.unwrap(), "data");
            assert!(path.join("repository/blob").exists());
        } else {
            assert!(!path.exists(), "{report:?}");
        }
    }
}

/// It gets its name back and is kept: whoever looks at it finds it where it
/// was, and it is not taken for one that nobody touched.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn what_a_killed_process_was_removing_is_kept() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    for partly in [false, true] {
        let host = Host::new();
        let path = legacy_dir(&host.legacy(), OLD_NAME);
        let mut record = built(12, &path);
        tokio::time::sleep(Duration::from_millis(20)).await;
        record.finished_at = Some(Utc::now());
        tokio::time::sleep(Duration::from_millis(20)).await;
        std::fs::rename(&path, aside(&path)).unwrap();
        if partly {
            std::fs::write(aside(&path).join("repository/rest"), "x").unwrap();
            std::fs::remove_file(aside(&path).join("repository/blob")).unwrap();
        }
        assert_holds_data(host.judge(record).await, "was written after");
        assert!(path.join("repository").exists() && !aside(&path).exists());
    }

    // Where its name is taken it stays, and an operator is told.
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    std::fs::rename(&path, aside(&path)).unwrap();
    legacy_dir(&host.legacy(), OLD_NAME);
    let mut sweeper = host.sweeper(mounting(std::slice::from_ref(&path)));
    let report = sweep_twice(&mut sweeper).await;
    let reason = kept(&report, &aside(&path));
    assert!(matches!(reason, KeptReason::RemoveFailed(_)), "{reason}");
    sweeper.report(&report).await.unwrap();
    assert!(told(&sweeper, &aside(&path)).is_some());
}

/// Neither Docker nor the records answering is an answer.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn no_answer_after_the_tree_was_read_keeps_the_directory() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let (path, mut sweeper) = ready_to_remove(&host).await;
    sweeper.records = Arc::new(ChangingRecords {
        calls: Default::default(),
        stable: 1,
        first: Records(Some(vec![built(12, &path)])),
        then: Records(None),
    });
    let report = sweeper.sweep().await.unwrap();
    assert!(matches!(kept(&report, &path), KeptReason::Waiting(_)));
    assert!(path.join("repository/blob").exists());
}

/// With the `/proc` of the host that runs the tests.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn the_real_proc_shows_the_sweep_what_is_open() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let host = Host::new();
    let legacy = legacy_dir(&host.legacy(), OLD_NAME);
    let mut sweeper = host.sweeper(mounting(&[]));
    sweeper.proc_root = PathBuf::from("/proc");
    let _held = std::fs::File::open(legacy.join("repository/blob")).unwrap();
    let report = sweep_twice(&mut sweeper).await;
    assert!(matches!(kept(&report, &legacy), KeptReason::Used(_)));
}

const DECOYS: &str = "TEMPS_TEST_SWEEP_DECOYS";

/// The data directory, `TMPDIR` and what the records name hold directories of
/// the right names that all evidence speaks for removing. They have no part in
/// where the sweep removes. In a process of its own, for its `TMPDIR`.
#[test]
fn nothing_configurable_leads_the_sweep_anywhere() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    let decoys = tempfile::tempdir().unwrap();
    let decoys = decoys.path().canonicalize().unwrap();
    let mut paths = vec![decoys.join(OLD_NAME), decoys.join(OLD_SOURCE)];
    for root in ["tmp", "temps-deployments", "tmp/temps-deployments"] {
        paths.push(decoys.join(root).join(OLD_NAME));
        paths.push(decoys.join(root).join(OLD_SOURCE));
    }
    paths.push(decoys.join("data/deployment-scratch").join(OLD_NAME));
    paths.push(decoys.join("data/temps-deployments").join(OLD_NAME));
    paths.push(decoys.join("data").join(OLD_SOURCE));
    for path in &paths {
        fill(path);
    }
    let text = run_alone("sweeps_among_decoys", |command| {
        command
            .env(DECOYS, &decoys)
            .env("TMPDIR", &decoys)
            .current_dir(&decoys);
    });
    assert!(text.contains("swept among decoys"), "{text}");
    for path in paths {
        assert!(path.join("repository/blob").exists(), "{}", path.display());
    }
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn sweeps_among_decoys() {
    if !guard::kernel_tells_mounts_apart() {
        return;
    }
    #[allow(
        clippy::disallowed_methods,
        reason = "set by the test that starts this one as a process of its own"
    )]
    let Some(decoys) = std::env::var_os(DECOYS).map(PathBuf::from) else {
        return;
    };
    assert_eq!(std::env::temp_dir(), decoys);
    let host = Host::new();
    let real = [
        legacy_dir(&host.legacy(), OLD_NAME),
        legacy_dir(&host.sources(), OLD_SOURCE),
    ];
    let uploaded = |path: &Path| {
        let mut record = deployed(14, path, &["BuildImageJob"]);
        record.jobs[0].job_type = "PrepareSourceBundleJob".to_string();
        record.jobs[0].source_dir = Some(path.to_path_buf());
        record
    };
    let decoy = decoys.join("tmp/temps-deployments").join(OLD_NAME);
    for records in [
        // All evidence there is, for the decoys ...
        vec![built(12, &decoy), uploaded(&decoys.join(OLD_SOURCE))],
        // ... and for what may be removed.
        vec![built(12, &real[0]), uploaded(&real[1])],
    ] {
        let mut sweeper = ScratchSweeper::new(
            &DeploymentScratchRoot::new(&decoys.join("data")),
            Arc::new(Mounts(mounting(&[]))),
            Arc::new(Records(Some(records))),
        );
        // What it was made with knows nothing of any of this.
        let constants = ["/tmp/temps-deployments", "/tmp"];
        for (root, path) in LegacyRoot::ALL.into_iter().zip(constants) {
            assert_eq!(sweeper.guard.path(root), Path::new(path));
        }
        let usual = host.sweeper(mounting(&[]));
        sweeper.guard = usual.guard;
        sweeper.ages = usual.ages;
        sweeper.proc_root = usual.proc_root;
        sweep_twice(&mut sweeper).await;
    }
    for path in real {
        assert!(!path.exists(), "{}", path.display());
    }
    println!("swept among decoys");
}
