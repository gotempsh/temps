// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use temps_core::EncryptionService;
use temps_test_utils::TestDatabase;

const DELAY: Duration = Duration::from_secs(600);

async fn migrated() -> Option<TestDatabase> {
    match TestDatabase::with_migrations().await {
        Ok(database) => Some(database),
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&format!("{error:#}")) => {
            println!("Skipping: no database and no container runtime: {error:#}");
            None
        }
        Err(error) => panic!("could not migrate a test database: {error:#}"),
    }
}

/// A backup that is what the test says it is. The file is real.
struct Fake {
    directory: tempfile::TempDir,
    plan: Mutex<Result<BackupPlan, BackupError>>,
    fails: Mutex<Option<BackupError>>,
    made: AtomicUsize,
    /// Files of an interrupted attempt, with the room there is without them.
    left_over: Mutex<Option<BackupPlan>>,
    /// It is made once this has a permit.
    may_end: tokio::sync::Semaphore,
}

impl Fake {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            directory: tempfile::tempdir().unwrap(),
            plan: Mutex::new(Ok(plan(1, 2))),
            fails: Mutex::new(None),
            made: AtomicUsize::new(0),
            left_over: Mutex::default(),
            may_end: tokio::sync::Semaphore::new(1_000),
        })
    }

    fn files(&self) -> usize {
        std::fs::read_dir(self.directory.path()).unwrap().count()
    }
}

fn plan(needed: u64, free: u64) -> BackupPlan {
    BackupPlan {
        directory: "/data/backups".to_string(),
        needed: needed * 1_000_000,
        free: Some(free * 1_000_000),
    }
}

#[async_trait::async_trait]
impl DatabaseBackup for Fake {
    async fn plan(&self) -> Result<BackupPlan, BackupError> {
        self.plan.lock().unwrap().clone()
    }

    fn path(&self, name: &str) -> String {
        self.directory.path().join(name).display().to_string()
    }

    async fn make(&self, name: &str) -> Result<MadeBackup, BackupError> {
        self.may_end.acquire().await.unwrap().forget();
        self.made.fetch_add(1, Ordering::SeqCst);
        let path = self.path(name);
        std::fs::write(&path, "a dump").unwrap();
        if let Some(error) = self.fails.lock().unwrap().clone() {
            return Err(error);
        }
        Ok(MadeBackup {
            path,
            size: 6,
            tables: 3,
            rows: 20,
            sealed_values: 2,
        })
    }

    async fn remove_leftovers(&self) {
        if let Some(freed) = self.left_over.lock().unwrap().take() {
            *self.plan.lock().unwrap() = Ok(freed);
        }
    }

    async fn delete(&self, path: &str) -> std::io::Result<()> {
        match std::fs::remove_file(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            Ok(()) | Err(_) => Ok(()),
        }
    }
}

struct Installation {
    db: Arc<DatabaseConnection>,
    keys: Arc<DataKeys>,
    backup: Arc<Fake>,
    start: Arc<GuardedStart>,
    /// What was written to the audit log.
    recorded: Arc<Mutex<Vec<Started>>>,
    _database: TestDatabase,
}

async fn installation() -> Option<Installation> {
    let database = migrated().await?;
    let db = database.connection_arc();
    let encryption = Arc::new(EncryptionService::new(&"a".repeat(64)).unwrap());
    let provider = Arc::new(encryption.local_key_provider());
    // One from before data keys: a new one seals with them from the beginning.
    let ca = encryption.encrypt_string("ca").unwrap();
    database
        .execute_sql(&format!(
            "INSERT INTO settings (id, data, created_at, updated_at) VALUES (1, \
             '{{\"multi_node\":{{\"cluster_ca_key_encrypted\":\"{ca}\"}}}}', now(), now()) \
             ON CONFLICT (id) DO UPDATE SET data = excluded.data"
        ))
        .await
        .unwrap();
    let keys = Arc::new(DataKeys::new(db.clone(), encryption, provider));
    keys.ensure_derivation_key().await.unwrap();
    let backup = Fake::new();
    Some(Installation {
        start: Arc::new(GuardedStart::new(db.clone(), keys.clone(), backup.clone())),
        db,
        keys,
        backup,
        recorded: Arc::default(),
        _database: database,
    })
}

impl Installation {
    async fn ask(&self, backup_taken: bool) -> Result<Asked, StartError> {
        // Another test uses the same server, and the check of one may be running.
        let request = StartRequest {
            backup_taken,
            accept_other_connections: true,
            ..Default::default()
        };
        loop {
            let recorded = self.recorded.clone();
            let asked = self
                .start
                .ask(
                    request,
                    DELAY,
                    1,
                    move |started, _| {
                        Box::pin(async move {
                            recorded.lock().unwrap().push(started);
                            Ok(())
                        })
                    },
                    |()| {},
                )
                .await;
            match asked {
                Err(StartError::Check(
                    crate::stored_values_check::StoredValuesCheckError::Running,
                )) => tokio::time::sleep(Duration::from_millis(100)).await,
                asked => return asked,
            }
        }
    }

    /// The last backup, once it is not running any more.
    async fn ended(&self) -> backups::Model {
        for _ in 0..600 {
            let last = self.start.latest().await.unwrap().expect("a backup");
            if last.state != backups::RUNNING {
                return last;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the backup never ended");
    }

    async fn asked_and_ended(&self) -> backups::Model {
        let asked = self.ask(false).await;
        assert!(matches!(asked, Ok(Asked::BackingUp { .. })), "{asked:?}");
        self.ended().await
    }

    async fn nothing_started(&self) {
        assert_eq!(self.keys.sealing_from().await.unwrap(), None);
        assert_eq!(self.backup.files(), 0);
        assert!(self.recorded.lock().unwrap().is_empty());
    }

    async fn sql(&self, text: &str) {
        self.db
            .execute_unprepared(text)
            .await
            .unwrap_or_else(|error| panic!("{text}: {error}"));
    }
}

#[tokio::test]
async fn data_keys_start_only_once_there_is_a_backup_that_holds_everything() {
    let Some(test) = installation().await else {
        return;
    };
    // Held: it is being made.
    test.backup.may_end.forget_permits(1_000);
    let Asked::BackingUp { id, path } = test.ask(false).await.unwrap() else {
        panic!("Temps makes the backup by itself");
    };
    assert_eq!(path, test.backup.path(&id.to_string()));
    assert_eq!(test.keys.sealing_from().await.unwrap(), None);
    // One at a time.
    assert!(matches!(
        test.ask(false).await,
        Err(StartError::BackupRunning)
    ));
    test.backup.may_end.add_permits(1_000);
    let last = test.ended().await;
    assert_eq!((last.state.as_str(), last.problem), (backups::KEPT, None));
    assert_eq!(
        (last.size_bytes, last.tables, last.rows, last.sealed_values),
        (Some(6), Some(3), Some(20), Some(2))
    );
    assert!(Path::new(&last.path).exists());
    assert_eq!(last.requested_by, Some(1));
    let sealing_from = test.keys.sealing_from().await.unwrap();
    assert!(sealing_from.is_some());
    {
        let recorded = test.recorded.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(Some(recorded[0].sealing_from), sealing_from);
        assert_eq!(recorded[0].backup.as_ref().unwrap().path, last.path);
    }
    // Asking again changes nothing and makes no second one.
    let made = test.backup.made.load(Ordering::SeqCst);
    assert_eq!(test.ask(false).await.unwrap(), Asked::Already);
    assert_eq!(test.backup.made.load(Ordering::SeqCst), made);
}

#[tokio::test]
async fn nothing_starts_without_room_or_when_the_backup_is_not_whole() {
    let Some(test) = installation().await else {
        return;
    };
    *test.backup.plan.lock().unwrap() = Ok(plan(900, 300));
    let error = test.ask(false).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "data keys were not started, and nothing was changed: the backup needs about 900 MB on \
         the disk of /data/backups, and 300 MB are free. Make room there and start again"
    );
    // Nor is one of the administrator's own a way around it.
    assert!(matches!(
        test.ask(true).await,
        Err(StartError::OwnBackupNotNeeded)
    ));
    assert_eq!(test.start.latest().await.unwrap(), None);
    test.nothing_started().await;

    *test.backup.plan.lock().unwrap() = Ok(plan(1, 2));
    for error in [
        BackupError::Differs {
            reason: "public.secrets has 2 rows and the backup has 1".to_string(),
        },
        BackupError::Failed {
            reason: "pg_dump: error: disk quota exceeded".to_string(),
            external: false,
        },
    ] {
        *test.backup.fails.lock().unwrap() = Some(error.clone());
        let last = test.asked_and_ended().await;
        assert_eq!(last.state, backups::FAILED);
        assert!(
            last.problem.as_ref().unwrap().contains(&error.to_string()),
            "{last:?}"
        );
        assert!(!last.own_backup_allowed);
        assert_eq!(test.start.own_backup_needed().await.unwrap(), None);
        test.nothing_started().await;
        assert!(matches!(
            test.ask(true).await,
            Err(StartError::OwnBackupNotNeeded)
        ));
    }
    // With the reason gone, it starts.
    *test.backup.fails.lock().unwrap() = None;
    assert_eq!(test.asked_and_ended().await.state, backups::KEPT);
    assert!(test.keys.sealing_from().await.unwrap().is_some());
}

/// What was in order when it was asked for may not be when the backup is done.
/// What an interrupted attempt left can fill the disk. Were the room looked at
/// first, no attempt would ever get as far as removing it.
#[tokio::test]
async fn the_leftovers_of_an_interrupted_backup_do_not_take_the_room_of_the_next() {
    let Some(test) = installation().await else {
        return;
    };
    *test.backup.plan.lock().unwrap() = Ok(plan(900, 300));
    *test.backup.left_over.lock().unwrap() = Some(plan(900, 1300));
    assert_eq!(test.asked_and_ended().await.state, backups::KEPT);

    // Nor do they stay until somebody asks.
    *test.backup.left_over.lock().unwrap() = Some(plan(900, 1300));
    test.start.delete_when_done().await.unwrap();
    assert_eq!(*test.backup.left_over.lock().unwrap(), None);
}

#[tokio::test]
async fn a_value_that_breaks_during_the_backup_stops_the_start() {
    let Some(test) = installation().await else {
        return;
    };
    test.backup.may_end.forget_permits(1_000);
    assert!(matches!(test.ask(false).await, Ok(Asked::BackingUp { .. })));
    test.sql("INSERT INTO analytics_identity_salts (day, salt) VALUES ('2026-01-01', 'broken')")
        .await;
    test.backup.may_end.add_permits(1_000);
    let last = test.ended().await;
    assert_eq!(last.state, backups::FAILED);
    test.nothing_started().await;
    let problem = last.problem.unwrap();
    assert!(
        problem.contains("analytics_identity_salts.salt") || problem.contains("is running already"),
        "{problem}"
    );
}

#[tokio::test]
async fn a_backup_of_ones_own_is_accepted_only_where_temps_cannot_make_one() {
    let Some(test) = installation().await else {
        return;
    };
    *test.backup.plan.lock().unwrap() = Err(BackupError::NotPossible {
        reason: "this server keeps nothing on its disk".to_string(),
    });
    let reason = test.start.own_backup_needed().await.unwrap().unwrap();
    assert_eq!(
        reason,
        "Temps cannot back up this database by itself: this server keeps nothing on its disk"
    );
    // Not without saying so.
    assert!(matches!(
        test.ask(false).await,
        Err(StartError::Backup(BackupError::NotPossible { .. }))
    ));
    test.nothing_started().await;

    // A managed database that refuses the dump. It shows only when it is tried.
    *test.backup.plan.lock().unwrap() = Ok(plan(1, 2));
    *test.backup.fails.lock().unwrap() = Some(BackupError::Failed {
        reason: "permission denied for table settings".to_string(),
        external: true,
    });
    let last = test.asked_and_ended().await;
    assert!(last.own_backup_allowed);
    test.nothing_started().await;
    let reason = test.start.own_backup_needed().await.unwrap().unwrap();
    assert!(reason.contains("permission denied"), "{reason}");

    assert_eq!(test.ask(true).await.unwrap(), Asked::Started);
    assert!(test.keys.sealing_from().await.unwrap().is_some());
    let recorded = test.recorded.lock().unwrap();
    assert_eq!((recorded.len(), &recorded[0].backup), (1, &None));
}

#[tokio::test]
async fn a_backup_whose_process_ended_is_not_running_and_its_file_goes() {
    let Some(test) = installation().await else {
        return;
    };
    let id = Uuid::new_v4();
    let path = test.backup.path(&id.to_string());
    std::fs::write(&path, "half a dump").unwrap();
    assert!(test.start.record_running(id, &path, 1).await.unwrap());
    assert!(matches!(
        test.ask(false).await,
        Err(StartError::BackupRunning)
    ));
    // Said to be alive two minutes ago, or, by a clock that was set back since,
    // in two hours.
    for heard in ["now() - interval '3 minutes'", "now() + interval '2 hours'"] {
        test.sql(&format!(
            "UPDATE encryption_start_backups \
             SET state = 'running', problem = NULL, updated_at = {heard}"
        ))
        .await;
        std::fs::write(&path, "half a dump").unwrap();
        let last = test.start.latest().await.unwrap().unwrap();
        assert_eq!(last.state, backups::FAILED);
        assert!(last.problem.unwrap().contains("Temps was stopped"));
        test.nothing_started().await;
    }
    // Its process comes back: the start it had prepared does not happen.
    let made = MadeBackup {
        path,
        size: 1,
        tables: 1,
        rows: 1,
        sealed_values: 1,
    };
    let request = StartRequest {
        accept_other_connections: true,
        ..Default::default()
    };
    let refused = test
        .keys
        .start_checked(request, Some((id, made)), DELAY, |_, _| {
            Box::pin(async { Ok(()) })
        })
        .await;
    assert!(matches!(
        refused,
        Err(StartError::Backup(BackupError::Failed { .. }))
    ));
    test.nothing_started().await;
}

#[tokio::test]
async fn the_backup_stays_until_a_week_after_every_value_was_checked() {
    let Some(test) = installation().await else {
        return;
    };
    let kept = test.asked_and_ended().await;
    assert_eq!(kept.state, backups::KEPT);
    let look = || async {
        test.start.delete_when_done().await.unwrap();
        test.start.latest().await.unwrap().unwrap()
    };
    // The work goes on, or a value is left over; then it is finished.
    for finished in ["NULL", "now()", "now() - interval '6 days 23 hours'"] {
        test.sql(&format!(
            "UPDATE encryption_installation SET reencrypted_at = {finished}"
        ))
        .await;
        assert_eq!(look().await.state, backups::KEPT, "{finished}");
        assert!(Path::new(&kept.path).exists());
    }
    // Not the file of another server either: it is still there, over there.
    test.sql(
        "UPDATE encryption_installation SET reencrypted_at = now() - interval '7 days 1 hour'; \
         UPDATE encryption_start_backups SET host = 'another-server', path = '/not/here'",
    )
    .await;
    assert_eq!(look().await.state, backups::KEPT);
    test.sql(&format!(
        "UPDATE encryption_start_backups SET host = '{}', path = '{}'",
        host(),
        kept.path
    ))
    .await;
    let last = look().await;
    assert_eq!(last.state, backups::DELETED);
    assert!(last.deleted_at.is_some());
    assert_eq!(test.backup.files(), 0);
}
