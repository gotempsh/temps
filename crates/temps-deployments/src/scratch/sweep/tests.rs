// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::super::LOCK_FILE_NAME;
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
        Ok(self
            .0
            .iter()
            .flatten()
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
        succeeded: true,
        started_at: Some(DateTime::UNIX_EPOCH),
        finished_at: Some(Utc::now() + chrono::Duration::hours(1)),
        source_dir: None,
        compose_path: None,
        directory: None,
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
        current: false,
        jobs: std::iter::once(download)
            .chain(job_types.iter().map(|name| job(name)))
            .collect(),
    }
}

fn built(id: i32, directory: &Path) -> DeploymentRecord {
    deployed(id, directory, &["BuildImageJob", "DeployImageJob"])
}

/// A Compose deployment whose source was complete `ago`.
fn composed(id: i32, directory: &Path, ago: chrono::Duration) -> DeploymentRecord {
    let mut record = deployed(id, directory, &["DeployComposeJob"]);
    record.jobs[0].finished_at = Some(Utc::now() - ago);
    record
}

/// A data directory, a stand-in for `/tmp/temps-deployments` and one for the
/// OS temp directory, swept with no minimum ages unless a test sets them.
struct Host {
    data: tempfile::TempDir,
    tmp: tempfile::TempDir,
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
            tmp: tempfile::tempdir().unwrap(),
            proc: quiet_proc(),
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
        sweeper.roots[1].path = self.legacy();
        sweeper.roots[2].path = self.sources();
        sweeper.ages = Ages {
            locked: Duration::ZERO,
            unlocked: Duration::ZERO,
            grace: Duration::ZERO,
            observation: Duration::ZERO,
            recheck: Duration::ZERO,
            since_read: Duration::from_secs(3600),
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
    sweeper.seen.get(path)?.told.clone()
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
    sweeper.ages.locked = LOCKED_MIN_AGE;

    let report = sweeper.sweep().await.unwrap();
    assert_eq!(kept(&report, &orphan), KeptReason::Recent);
    assert!(orphan.exists());
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn removes_untouched_leftovers_of_older_versions() {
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

/// An older Temps process sharing the directory may still be deploying from
/// one it created long ago.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn leaves_legacy_directories_something_still_writes_to() {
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

    let mut sweeper = host.sweeper(mounting(&[PathBuf::from("/"), host.legacy(), sibling]));
    sweep_twice(&mut sweeper).await;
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
    for path in [&link, &file] {
        assert!(matches!(kept(&report, path), KeptReason::NotOurs(_)));
    }
    assert!(outside.path().join("keep").exists());

    // Nor a root that is a link.
    std::fs::remove_file(&link).unwrap();
    std::fs::remove_file(&file).unwrap();
    std::fs::remove_dir(host.legacy()).unwrap();
    let victim = legacy_dir(outside.path(), OLD_NAME);
    std::os::unix::fs::symlink(outside.path(), host.legacy()).unwrap();
    let report = sweep_twice(&mut host.sweeper(mounting(&[]))).await;
    assert!(report.removed.is_empty(), "{report:?}");
    assert!(victim.exists());
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn skips_a_root_other_users_can_rename_entries_of() {
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    std::fs::set_permissions(host.legacy(), std::fs::Permissions::from_mode(0o777)).unwrap();
    let report = sweep_twice(&mut host.sweeper(mounting(&[]))).await;
    assert!(report.removed.is_empty(), "{report:?}");
    assert!(path.exists());

    // The sticky bit, as on `/tmp`, takes that away.
    std::fs::set_permissions(host.legacy(), std::fs::Permissions::from_mode(0o1777)).unwrap();
    sweep_twice(&mut host.sweeper(mounting(&[]))).await;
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
    let mut sweeper = host.sweeper(mounting(&[]));
    let report = sweeper.sweep().await;
    if let Ok(report) = &report {
        std::fs::write(host.scratch().path().join(notice::REPORT_FILE), "kept").unwrap();
        sweeper.report(report).await.unwrap();
    }
    // SAFETY: see above.
    unsafe {
        std::env::remove_var("TEMPS_DEPLOYMENT_KEEP_TEMP_FILES");
    }
    let report = report.unwrap();
    assert!(report.removed.is_empty() && report.kept.is_empty());
    assert!(orphan.exists());
    assert!(host.scratch().path().join(notice::REPORT_FILE).exists());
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
    sweeper.report(&report).await.unwrap();
    assert!(told(&sweeper, &orphan)
        .unwrap()
        .contains("could not be removed"));
    assert!(orphan.join(LOCK_FILE_NAME).exists());

    std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o700)).unwrap();
    let report = sweeper.sweep().await.unwrap();
    sweeper.report(&report).await.unwrap();
    assert!(!orphan.exists());
    assert!(sweeper.seen.is_empty());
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

    assert!(matches!(kept(&report, &legacy), KeptReason::NotOurs(_)));
    assert!(legacy.exists());
    // Its lock proves this one abandoned, whatever wrote to it.
    assert!(!orphan.exists());
}

/// The case this must never get wrong: a database in a relative volume of a
/// stack that was taken down, all of it owned by the user Temps runs as.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn never_removes_the_data_of_a_compose_stack_that_is_down() {
    let hour = chrono::Duration::hours(1);
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    let data = path.join("repository/data");
    std::fs::create_dir(&data).unwrap();
    std::fs::write(data.join("PG_VERSION"), "17").unwrap();
    // Whatever the times say (a clock that was set back).
    let record = || composed(12, &path, -hour);
    assert_holds_data(host.judge(record()).await, "PG_VERSION");

    // A store that no name gives away, by the time it was written.
    std::fs::rename(data.join("PG_VERSION"), data.join("00042")).unwrap();
    assert_holds_data(
        host.judge(composed(12, &path, hour)).await,
        "was written after",
    );
    // The same tree would go if all of it had come with the source.
    assert_eq!(host.judge(record()).await, Ok(()));
}

/// A stack with named volumes only leaves its checkout as Temps wrote it.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn removes_a_compose_checkout_with_nothing_but_temps_files_in_it() {
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    let source_complete = Utc::now();
    std::thread::sleep(Duration::from_millis(50));
    for name in [
        "docker-compose.yml",
        ".env.temps",
        "docker-compose.temps-env.yml",
        "docker-compose.temps-network.yml",
    ] {
        std::fs::write(path.join("repository").join(name), "x").unwrap();
    }
    // What Docker creates for a mount that stayed empty.
    std::fs::create_dir(path.join("repository/data")).unwrap();
    let mut record = composed(12, &path, chrono::Duration::zero());
    record.jobs[0].finished_at = Some(source_complete);

    // Applications keep settings in `.env`.
    let settings = path.join("repository/.env");
    std::fs::write(&settings, "x").unwrap();
    assert_holds_data(host.judge(record.clone()).await, ".env");
    std::fs::remove_file(&settings).unwrap();

    assert_eq!(host.judge(record).await, Ok(()));
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn keeps_what_changed_after_a_build_deployment_ended() {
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
    let mut serving = composed(12, &path, -chrono::Duration::hours(1));
    serving.current = true;
    assert!(matches!(
        host.judge(serving).await,
        Err(KeptReason::Waiting(_))
    ));
    let mut running = built(12, &path);
    running.ended = false;
    assert!(matches!(
        host.judge(running).await,
        Err(KeptReason::Waiting(_))
    ));
    assert_eq!(host.judge(built(12, &path)).await, Ok(()));
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn removes_nothing_when_the_records_cannot_be_read() {
    let host = Host::new();
    let orphan = host.orphan().await;
    let legacy = legacy_dir(&host.legacy(), OLD_NAME);
    let error = host
        .sweeper_with(mounting(&[]), None)
        .sweep()
        .await
        .unwrap_err();
    assert!(error.to_string().contains("deployment records"), "{error}");
    assert!(orphan.exists() && legacy.exists());
}

/// Counted from the first start of this version, across restarts.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn an_operator_has_time_to_look_after_an_upgrade() {
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    let orphan = host.orphan().await;
    let with_grace = |sweeper: &mut ScratchSweeper| sweeper.ages.grace = LEGACY_GRACE;
    let record = || built(12, &path);

    let mut sweeper = host.sweeper(mounting(&[]));
    with_grace(&mut sweeper);
    let report = sweep_twice(&mut sweeper).await;
    assert_eq!(kept(&report, &path), KeptReason::Grace);
    // This layout's own leftovers wait for nothing.
    assert!(!orphan.exists());
    // Announced, with its size.
    sweeper.report(&report).await.unwrap();
    assert!(told(&sweeper, &path).is_some());
    let listed = std::fs::read_to_string(host.scratch().path().join(notice::REPORT_FILE)).unwrap();
    assert!(
        listed.contains(OLD_NAME) && !listed.contains("null"),
        "{listed}"
    );

    let since = host.scratch().path().join(notice::SINCE_FILE);
    let ago = |seconds: u64| {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap();
        std::fs::write(&since, (now.as_secs() - seconds).to_string()).unwrap();
    };
    ago(LEGACY_GRACE.as_secs() - 60);
    assert_eq!(
        host.judge_with(record(), with_grace).await,
        Err(KeptReason::Grace)
    );
    // Nonsense, or a clock that was ahead: the time starts again.
    for text in ["", "soon", "99999999999"] {
        std::fs::write(&since, text).unwrap();
        assert_eq!(
            host.judge_with(record(), with_grace).await,
            Err(KeptReason::Grace)
        );
        assert_ne!(std::fs::read_to_string(&since).unwrap(), text);
    }
    ago(LEGACY_GRACE.as_secs() + 60);
    assert_eq!(host.judge_with(record(), with_grace).await, Ok(()));
}

/// Where the time cannot be recorded, it has not passed.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn removes_nothing_when_the_time_of_the_upgrade_cannot_be_recorded() {
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    std::fs::create_dir(host.scratch().path()).unwrap();
    std::os::unix::fs::symlink(
        "/etc/hostname",
        host.scratch().path().join(notice::SINCE_FILE),
    )
    .unwrap();
    let error = host.sweeper(mounting(&[])).sweep().await.unwrap_err();
    assert!(matches!(error, SweepError::State { .. }), "{error}");
    assert!(path.exists());
}

/// A wall clock that jumps ahead makes everything old at once.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_legacy_directory_must_be_seen_unchanged_first() {
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    let mut sweeper = host.sweeper(mounting(&[]));

    let report = sweeper.sweep().await.unwrap();
    assert_eq!(kept(&report, &path), KeptReason::Recent);
    // Something changed in between, deep in the tree.
    std::fs::write(path.join("repository/blob"), "other").unwrap();
    let report = sweeper.sweep().await.unwrap();
    assert_eq!(kept(&report, &path), KeptReason::Recent);

    sweeper.ages.observation = MIN_OBSERVATION;
    let report = sweeper.sweep().await.unwrap();
    assert_eq!(kept(&report, &path), KeptReason::Recent);

    sweeper.ages.observation = Duration::ZERO;
    sweeper.sweep().await.unwrap();
    assert!(!path.exists());
}

/// A killed Compose deployment leaves a directory that its containers wrote
/// to; its lock says only that Temps is done with it.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_released_lock_does_not_make_compose_data_disposable() {
    let hour = chrono::Duration::hours(1);
    let host = Host::new();
    let orphan = host.orphan().await;
    let sweep = async |records: Vec<DeploymentRecord>| {
        let mut sweeper = host.sweeper_with(mounting(&[]), Some(records));
        sweeper.sweep().await.unwrap()
    };

    let report = sweep(vec![composed(1, &orphan, hour)]).await;
    assert!(matches!(kept(&report, &orphan), KeptReason::MayHoldData(_)));
    // The project is gone, and with it the record of what wrote there.
    let database = orphan.join("repository/dump.rdb");
    std::fs::write(&database, "x").unwrap();
    let report = sweep(Vec::new()).await;
    assert!(matches!(kept(&report, &orphan), KeptReason::MayHoldData(_)));
    // A build's checkout has no such data, only fixtures.
    let report = sweep(vec![deployed(1, &orphan, &["BuildImageJob"])]).await;
    assert_eq!(report.removed.len(), 1);

    let orphan = host.orphan().await;
    let report = sweep(vec![composed(1, &orphan, -hour)]).await;
    assert_eq!(report.removed.len(), 1, "{report:?}");
    let orphan = host.orphan().await;
    let report = sweep(Vec::new()).await;
    assert_eq!(report.removed.len(), 1, "{report:?}");
    assert!(!orphan.exists());
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_directory_a_process_uses_or_that_is_bind_mounted_is_kept() {
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    let orphan = host.orphan().await;
    let proc = quiet_proc();
    let process = proc.path().join("42");
    std::fs::create_dir_all(process.join("fd")).unwrap();
    let own = proc.path().join("self/mountinfo");
    for (link, target) in [("3", &path), ("4", &orphan)] {
        std::os::unix::fs::symlink(
            target.join("repository/blob"),
            process.join("fd").join(link),
        )
        .unwrap();
    }
    let mut sweeper = host.sweeper(mounting(&[]));
    sweeper.proc_root = proc.path().to_path_buf();
    let report = sweep_twice(&mut sweeper).await;
    for path in [&path, &orphan] {
        assert!(
            matches!(kept(&report, path), KeptReason::Used(_)),
            "{report:?}"
        );
    }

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
    assert!(listed().is_err());
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_legacy_directory_in_use_is_listed_too() {
    let host = Host::new();
    let path = legacy_dir(&host.legacy(), OLD_NAME);
    let orphan = host.orphan().await;
    let mut sweeper = host.sweeper(mounting(&[path.clone(), orphan.clone()]));
    let report = sweeper.sweep().await.unwrap();
    sweeper.report(&report).await.unwrap();
    let listed = std::fs::read_to_string(host.scratch().path().join(notice::REPORT_FILE)).unwrap();
    assert!(
        listed.contains(OLD_NAME) && listed.contains("container"),
        "{listed}"
    );
    assert!(!listed.contains(orphan.to_str().unwrap()));
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn leaves_directories_of_another_user_alone() {
    let host = Host::new();
    let legacy = legacy_dir(&host.legacy(), OLD_NAME);
    let orphan = host.orphan().await;
    let mut sweeper = host.sweeper(mounting(&[]));
    sweeper.directory_owner += 1;
    let report = sweep_twice(&mut sweeper).await;
    for path in [legacy, orphan] {
        assert!(matches!(kept(&report, &path), KeptReason::NotOurs(_)));
        assert!(path.exists());
    }
}

/// Docker, the records and `/proc` as they are when a sweep starts, and as
/// they are once it is about to remove something.
struct Changing {
    calls: std::sync::atomic::AtomicUsize,
    first: Vec<PathBuf>,
    then: Vec<PathBuf>,
    /// Runs when the list is asked for again.
    meanwhile: Box<dyn Fn() + Send + Sync>,
}

#[async_trait]
impl ContainerMounts for Changing {
    async fn inventory(&self) -> Result<MountInventory, SweepError> {
        let sources = match self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            0 => &self.first,
            _ => {
                (self.meanwhile)();
                &self.then
            }
        };
        Ok(MountInventory::Known(sources.clone()))
    }
}

/// Records that change after they were read `stable` times.
struct ChangingRecords {
    calls: std::sync::atomic::AtomicUsize,
    stable: usize,
    first: Records,
    then: Records,
    /// Runs when they are read after that.
    meanwhile: Box<dyn Fn() + Send + Sync>,
}

impl ChangingRecords {
    fn now(&self) -> &Records {
        match self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            call if call < self.stable => &self.first,
            _ => {
                (self.meanwhile)();
                &self.then
            }
        }
    }

    /// Records that stay the same while `write` changes `path`.
    fn while_writing(record: DeploymentRecord, path: &Path, write: fn(&Path)) -> Arc<Self> {
        let path = path.to_path_buf();
        Arc::new(Self {
            calls: Default::default(),
            stable: 1,
            first: Records(Some(vec![record.clone()])),
            then: Records(Some(vec![record])),
            meanwhile: Box::new(move || write(&path)),
        })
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
    assert_eq!(kept(&report, &path), KeptReason::Recent);
    (path, sweeper)
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_container_that_starts_during_a_sweep_keeps_its_directory() {
    let host = Host::new();
    let (path, mut sweeper) = ready_to_remove(&host).await;
    sweeper.mounts = Arc::new(Changing {
        calls: Default::default(),
        first: Vec::new(),
        then: vec![path.join("repository")],
        meanwhile: Box::new(|| {}),
    });
    let report = sweeper.sweep().await.unwrap();
    assert_eq!(kept(&report, &path), KeptReason::Mounted);
    assert!(path.join("repository/blob").exists());
}

/// Another engine's container, which asking Docker again does not show.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_process_that_starts_during_a_sweep_keeps_its_directory() {
    for bind_mounted in [false, true] {
        let host = Host::new();
        let proc = quiet_proc();
        let own = proc.path().join("self/mountinfo");
        let (path, mut sweeper) = ready_to_remove(&host).await;
        let fd = proc.path().join("42/fd");
        let (target, root) = (path.join("repository/blob"), host.sources());
        sweeper.proc_root = proc.path().to_path_buf();
        sweeper.mounts = Arc::new(Changing {
            calls: Default::default(),
            first: Vec::new(),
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
    }
}

/// Deleted, or changed in what it accounts for, while the directory was read.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn records_that_change_during_a_sweep_keep_the_directory() {
    let mut running = built(12, Path::new("/set below"));
    running.ended = false;
    let mut longer = built(12, Path::new("/set below"));
    longer.finished_at = Some(Utc::now() + chrono::Duration::hours(3));

    for then in [Vec::new(), vec![running], vec![longer]] {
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
            stable: 1,
            first: Records(Some(vec![built(12, &path)])),
            then: Records(Some(then)),
            meanwhile: Box::new(|| {}),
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

/// A script that wrote into it and ended before anyone looked for users again.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn what_is_written_during_a_sweep_keeps_the_directory() {
    type Write = fn(&Path);
    let writes: [(&str, Write); 3] = [
        ("a new file", |path| {
            std::fs::write(path.join("repository/new"), "data").unwrap()
        }),
        ("other bytes of the same length", |path| {
            std::fs::write(path.join("repository/blob"), vec![2u8; 256 * 1024]).unwrap()
        }),
        ("an empty file of a database", |path| {
            std::fs::write(path.join("repository/PG_VERSION"), "").unwrap()
        }),
    ];
    for (what, write) in writes {
        let host = Host::new();
        let (legacy, mut sweeper) = ready_to_remove(&host).await;
        // So that a later change has a later time, however coarse the clock.
        tokio::time::sleep(Duration::from_millis(20)).await;
        sweeper.records = ChangingRecords::while_writing(built(12, &legacy), &legacy, write);
        let report = sweeper.sweep().await.unwrap();
        assert_eq!(kept(&report, &legacy), KeptReason::Recent, "{what}");
        assert!(legacy.join("repository/blob").exists(), "{what}");
        // It must be seen unchanged anew.
        let report = sweeper.sweep().await.unwrap();
        assert!(report.removed.is_empty(), "{what}: {report:?}");
        assert!(legacy.join("repository/blob").exists(), "{what}");

        // A released lock is no reason to skip it.
        let host = Host::new();
        let orphan = host.orphan().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let mut sweeper = host.sweeper(mounting(&[]));
        let record = composed(1, &orphan, -chrono::Duration::hours(1));
        sweeper.records = ChangingRecords::while_writing(record, &orphan, write);
        let report = sweeper.sweep().await.unwrap();
        assert_eq!(kept(&report, &orphan), KeptReason::Recent, "{what}");
        assert!(orphan.join("repository/blob").exists(), "{what}");
    }
}

/// The proof a directory without a record needs, when its record goes away
/// after a first look that did not ask for it.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_project_deleted_during_a_sweep_makes_its_contents_count() {
    let host = Host::new();
    let orphan = host.orphan().await;
    std::fs::write(orphan.join("repository/app.db"), "x").unwrap();
    let mut sweeper = host.sweeper(mounting(&[]));
    sweeper.records = Arc::new(ChangingRecords {
        calls: Default::default(),
        stable: 1,
        first: Records(Some(vec![built(1, &orphan)])),
        then: Records(Some(Vec::new())),
        meanwhile: Box::new(|| {}),
    });
    let report = sweeper.sweep().await.unwrap();
    let reason = kept(&report, &orphan).to_string();
    assert!(reason.contains("app.db"), "{reason}");
    assert!(orphan.exists());
}

#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_scratch_directory_without_a_lock_is_kept() {
    let host = Host::new();
    let orphan = host.orphan().await;
    std::fs::remove_file(orphan.join(LOCK_FILE_NAME)).unwrap();
    let mut sweeper = host.sweeper_with(mounting(&[]), Some(vec![built(1, &orphan)]));
    let report = sweep_twice(&mut sweeper).await;
    let reason = kept(&report, &orphan).to_string();
    assert!(reason.contains("lock"), "{reason}");
    assert!(orphan.exists());
}

/// Not before the clock is set, which would end the grace as soon as it is.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn the_grace_does_not_start_on_a_clock_that_is_not_set() {
    let host = Host::new();
    let root = host.scratch().path().to_path_buf();
    let unset = [
        SystemTime::UNIX_EPOCH,
        SystemTime::UNIX_EPOCH + Duration::from_secs(5),
        SystemTime::UNIX_EPOCH - Duration::from_secs(5),
    ];
    for clock in unset {
        assert!(notice::cleanup_since(&root, clock).is_err());
        assert!(!root.join(notice::SINCE_FILE).exists());
    }
    let now = SystemTime::now();
    assert_eq!(notice::cleanup_since(&root, now).unwrap(), now);
    assert!(root.join(notice::SINCE_FILE).exists());
}

/// With the `/proc` of the host that runs the tests: what root can see is
/// removed, and any other user, who cannot see all of it, keeps everything
/// from older versions.
#[cfg(target_os = "linux")]
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn with_the_real_proc_only_what_can_be_told_is_removed() {
    let host = Host::new();
    let legacy = legacy_dir(&host.legacy(), OLD_NAME);
    let orphan = host.orphan().await;
    let mut sweeper = host.sweeper(mounting(&[]));
    sweeper.proc_root = PathBuf::from("/proc");
    let held = std::fs::File::open(legacy.join("repository/blob")).unwrap();
    let report = sweeper.sweep().await.unwrap();
    assert!(!orphan.exists(), "{report:?}");
    assert!(matches!(kept(&report, &legacy), KeptReason::Used(_)));
    drop(held);

    let known = HostUse::scan(Path::new("/proc"), std::slice::from_ref(&legacy));
    let can_be_told = known.unknown_for(&legacy).is_none();
    let report = sweep_twice(&mut sweeper).await;
    if can_be_told {
        assert!(!legacy.exists(), "{report:?}");
    } else {
        assert!(matches!(kept(&report, &legacy), KeptReason::Unproven(_)));
    }
    assert!(!can_be_told || effective_uid() == 0);
}

/// What Docker says depends on whether the tree was read for the last time.
struct AfterReading {
    read: Arc<std::sync::atomic::AtomicBool>,
    then: Vec<PathBuf>,
    delay: Duration,
}

#[async_trait]
impl ContainerMounts for AfterReading {
    async fn inventory(&self) -> Result<MountInventory, SweepError> {
        if !self.read.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(MountInventory::Known(Vec::new()));
        }
        tokio::time::sleep(self.delay).await;
        Ok(MountInventory::Known(self.then.clone()))
    }
}

/// With a fake Docker that knows of `then` only after the tree was read.
fn ask_docker_after_reading(sweeper: &mut ScratchSweeper, then: Vec<PathBuf>, delay: Duration) {
    let read = Arc::new(std::sync::atomic::AtomicBool::new(false));
    sweeper.mounts = Arc::new(AfterReading {
        read: read.clone(),
        then,
        delay,
    });
    sweeper.after_reading = Some(Arc::new(move || {
        read.store(true, std::sync::atomic::Ordering::SeqCst);
    }));
}

/// Created, or started and stopped again, while a large tree was read: it runs
/// nothing that `/proc` would show.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_stopped_container_made_while_the_tree_is_read_keeps_its_directory() {
    let host = Host::new();
    let (legacy, mut sweeper) = ready_to_remove(&host).await;
    ask_docker_after_reading(
        &mut sweeper,
        vec![legacy.join("repository")],
        Duration::ZERO,
    );
    let report = sweeper.sweep().await.unwrap();
    assert_eq!(kept(&report, &legacy), KeptReason::Mounted);
    assert!(legacy.join("repository/blob").exists());

    // Nor is a released lock a reason to skip asking.
    let host = Host::new();
    let orphan = host.orphan().await;
    let mut sweeper = host.sweeper(mounting(&[]));
    ask_docker_after_reading(&mut sweeper, vec![orphan.clone()], Duration::ZERO);
    let report = sweeper.sweep().await.unwrap();
    assert_eq!(kept(&report, &orphan), KeptReason::Mounted);
    assert!(orphan.join("repository/blob").exists());
}

/// What is read last is no longer known to be so when Docker answers late.
#[tokio::test]
#[serial_test::serial(deployment_temp_dir_env_var)]
async fn a_slow_answer_after_the_tree_was_read_keeps_the_directory() {
    let host = Host::new();
    let (legacy, mut sweeper) = ready_to_remove(&host).await;
    sweeper.ages.since_read = Duration::from_millis(100);
    ask_docker_after_reading(&mut sweeper, Vec::new(), Duration::from_millis(300));
    let report = sweeper.sweep().await.unwrap();
    assert_eq!(kept(&report, &legacy), KeptReason::Recent);
    assert!(legacy.join("repository/blob").exists());

    // It is removed by a later sweep that is answered in time.
    sweeper.ages.since_read = Duration::from_secs(3600);
    let report = sweeper.sweep().await.unwrap();
    assert_eq!(report.removed.len(), 1, "{report:?}");
    assert!(!legacy.exists());
}
