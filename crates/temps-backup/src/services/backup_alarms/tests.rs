// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, DatabaseBackend, MockDatabase, Set};
use serde_json::json;
use temps_core::notifications::{
    EmailMessage, NotificationData, NotificationError, NotificationService,
};
use temps_test_utils::TestDatabase;

use super::*;
use crate::execution::{BackupFailureContext, BackupFailureNotifier};
use crate::services::backup::test_support::make_scope_test_service;
use crate::services::BackupNotificationAdapter;

struct NoNotifications;

#[async_trait::async_trait]
impl NotificationService for NoNotifications {
    async fn send_email(&self, _message: EmailMessage) -> Result<(), NotificationError> {
        Ok(())
    }

    async fn send_notification(
        &self,
        _notification: NotificationData,
    ) -> Result<(), NotificationError> {
        Ok(())
    }

    async fn is_configured(&self) -> Result<bool, NotificationError> {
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

fn alarm_service(db: Arc<DatabaseConnection>) -> Arc<AlarmService> {
    Arc::new(AlarmService::new(
        db,
        Arc::new(NoNotifications),
        Arc::new(NoQueue),
    ))
}

fn hours_ago(hours: i64) -> DateTime<Utc> {
    Utc::now() - chrono::Duration::hours(hours)
}

fn alarm_with(metadata: serde_json::Value) -> alarms::Model {
    let now = Utc::now();
    alarms::Model {
        id: 1,
        project_id: None,
        environment_id: None,
        deployment_id: None,
        container_id: None,
        service_id: None,
        alarm_type: "backup_failed".to_string(),
        severity: "critical".to_string(),
        status: "firing".to_string(),
        title: "Backup Failed: nightly".to_string(),
        message: None,
        metadata: Some(metadata),
        fired_at: now,
        acknowledged_at: None,
        acknowledged_by: None,
        resolved_at: None,
        silenced_until: None,
        created_at: now,
        updated_at: now,
    }
}

fn backup_row(id: i32, metadata: &str) -> backups::Model {
    backups::Model {
        id,
        name: "backup".to_string(),
        backup_id: format!("uuid-{id}"),
        schedule_id: Some(3),
        backup_type: "full".to_string(),
        state: "failed".to_string(),
        started_at: hours_ago(5),
        finished_at: None,
        size_bytes: None,
        file_count: None,
        s3_source_id: 4,
        s3_location: String::new(),
        error_message: None,
        metadata: metadata.to_string(),
        checksum: None,
        compression_type: "gzip".to_string(),
        created_by: 0,
        expires_at: None,
        tags: "[]".to_string(),
        schedule_run_id: None,
    }
}

const CONTROL_PLANE: &str = r#"{"engine":"control_plane","expected_service_ids":[1,2]}"#;

#[test]
fn a_recorded_scope_reads_back_as_written() {
    for target in [BackupTarget::ControlPlane, BackupTarget::Service(9)] {
        for schedule_id in [None, Some(3)] {
            let scope = BackupScope {
                target,
                schedule_id,
                s3_source_id: 4,
                started_at: hours_ago(1),
            };
            let mut metadata = json!({"backup_id": 5});
            scope.record_in(&mut metadata);
            assert_eq!(metadata["backup_id"], 5);
            assert_eq!(BackupScope::recorded_in(&metadata), Some(scope));
        }
    }
    assert_eq!(BackupScope::recorded_in(&json!({"backup_id": 5})), None);
}

#[test]
fn a_backup_row_tells_what_it_holds() {
    let target = |metadata: &str, child| {
        BackupScope::of(&backup_row(5, metadata), child).map(|scope| scope.target)
    };
    assert_eq!(
        target(CONTROL_PLANE, None),
        Some(BackupTarget::ControlPlane)
    );
    assert_eq!(
        target(r#"{"engine":"redis","service_id":8}"#, Some(9)),
        Some(BackupTarget::Service(9))
    );
    // Its child row never made it, the service it was for did.
    assert_eq!(
        target(r#"{"engine":"redis","service_id":8}"#, None),
        Some(BackupTarget::Service(8))
    );
    // Written before rows named their engine.
    for legacy in [
        r#"{"size_bytes":10}"#,
        r#"{"service_id":null}"#,
        r#"{"dump":{"engine":"redis","service_id":8}}"#,
    ] {
        assert_eq!(
            target(legacy, None),
            Some(BackupTarget::ControlPlane),
            "{legacy}"
        );
    }
    // None is guessed to be the control plane.
    for unreadable in [
        r#"{"engine":"redis"}"#,
        r#"{"engine":7}"#,
        r#"{"engine":"control_plane","service_id":"8"}"#,
        r#"{"service_id":8.5}"#,
        r#"{"service_id":4294967296}"#,
        r#"["engine","control_plane"]"#,
        r#""control_plane""#,
        r#"{"engine":"control_plane""#,
        "not json",
        "null",
        "",
    ] {
        assert_eq!(target(unreadable, None), None, "{unreadable}");
    }
}

/// Half a scope is a wider one: an unreadable schedule must not turn a
/// scheduled failure into an ad-hoc one, nor a service into the control plane.
#[test]
fn an_unreadable_recorded_scope_falls_back_to_the_backup() {
    let mut complete = json!({"backup_id": 5});
    BackupScope {
        target: BackupTarget::Service(9),
        schedule_id: Some(3),
        s3_source_id: 4,
        started_at: hours_ago(1),
    }
    .record_in(&mut complete);
    assert!(BackupScope::recorded_in(&complete).is_some());

    let backups = HashMap::from([(5, backup_row(5, CONTROL_PLANE))]);
    let of_the_row = BackupScope::of(&backups[&5], None).map(Failure::Of);
    let services = HashMap::new();
    let mut unreadable = Vec::new();
    for key in ["service_id", "schedule_id", "s3_source_id"] {
        let mut missing = complete.clone();
        missing.as_object_mut().expect("object").remove(key);
        unreadable.push((key, missing));
        for invalid in [
            json!("9"),
            json!(1.5),
            json!(4_294_967_296_i64),
            json!({}),
            json!(true),
        ] {
            let mut changed = complete.clone();
            changed[key] = invalid;
            unreadable.push((key, changed));
        }
    }
    let mut no_source = complete.clone();
    no_source["s3_source_id"] = JsonValue::Null;
    unreadable.push(("s3_source_id", no_source));

    for (key, mut metadata) in unreadable {
        assert_eq!(
            BackupScope::recorded_in(&metadata),
            None,
            "{key}: {metadata}"
        );
        assert_eq!(
            Some(failure_of(
                &alarm_with(metadata.clone()),
                &backups,
                &services
            )),
            of_the_row,
            "{key}: {metadata}"
        );
        // Without the row either, it says more than its backup being gone.
        metadata["backup_id"] = json!(99);
        assert_eq!(
            failure_of(&alarm_with(metadata.clone()), &backups, &services),
            Failure::Unknown,
            "{key}: {metadata}"
        );
    }
}

#[test]
fn a_row_belongs_to_the_schedule_it_was_run_for() {
    let schedule = |schedule_id, metadata: &str| {
        let mut row = backup_row(5, metadata);
        row.schedule_id = schedule_id;
        BackupScope::of(&row, Some(9))
            .expect("has a child")
            .schedule_id
    };
    assert_eq!(schedule(None, r#"{"on_behalf_of_schedule_id":3}"#), Some(3));
    assert_eq!(
        schedule(Some(4), r#"{"on_behalf_of_schedule_id":3}"#),
        Some(4)
    );
    for none in [
        r#"{"on_behalf_of_schedule_id":null}"#,
        r#"{"on_behalf_of_schedule_id":"3"}"#,
        r#"{"run":{"on_behalf_of_schedule_id":3}}"#,
        "not json",
    ] {
        assert_eq!(schedule(None, none), None, "{none}");
    }
}

#[test]
fn an_alarm_is_matched_by_its_scope_then_by_its_backup() {
    let backups = HashMap::from([
        (5, backup_row(5, CONTROL_PLANE)),
        (6, backup_row(6, "not json")),
    ]);
    let services = HashMap::new();
    let failure = |metadata| failure_of(&alarm_with(metadata), &backups, &services);

    let scope = BackupScope {
        target: BackupTarget::Service(9),
        schedule_id: None,
        s3_source_id: 4,
        started_at: hours_ago(1),
    };
    let mut recorded = json!({"backup_id": 99, "engine": "redis"});
    scope.record_in(&mut recorded);
    assert_eq!(
        failure(recorded),
        Failure::Of(scope),
        "its deleted row is not needed"
    );
    assert_eq!(
        failure(json!({"backup_id": 5, "engine": "control_plane"})),
        BackupScope::of(&backups[&5], None).map_or(Failure::Unknown, Failure::Of)
    );
    assert_eq!(
        failure(json!({"backup_id": 99, "engine": "control_plane"})),
        Failure::BackupDeleted
    );
    assert_eq!(failure(json!({"backup_id": 6})), Failure::Unknown);
    assert_eq!(failure(json!({"schedule_id": -1})), Failure::Unknown);
}

/// Schedules 1 and 2, services 10 and 11 and S3 sources 100 and 101 exist.
fn recovered(successes: &[(Option<i32>, i32, Option<i32>, i64)]) -> Recoveries {
    let mut recoveries = Recoveries {
        schedules: HashSet::from([1, 2]),
        services: HashSet::from([10, 11]),
        s3_sources: HashSet::from([100, 101]),
        ..Default::default()
    };
    use BackupTarget::{ControlPlane, Service};
    let origins = [
        Origin::Schedule(1),
        Origin::Schedule(2),
        Origin::S3Source(100),
        Origin::S3Source(101),
    ];
    for &(schedule_id, s3_source_id, service_id, started_hours_ago) in successes {
        let candidate = Candidate {
            lookup: 0,
            id: 1,
            schedule_id,
            s3_source_id,
            metadata: CONTROL_PLANE.to_string(),
            started_at: hours_ago(started_hours_ago),
            service_id,
        };
        for origin in origins {
            for target in [ControlPlane, Service(10), Service(11)] {
                recoveries.add((origin, target), &candidate);
            }
        }
    }
    recoveries
}

fn failed(
    target: BackupTarget,
    schedule_id: Option<i32>,
    s3_source_id: i32,
    started_hours_ago: i64,
) -> BackupScope {
    BackupScope {
        target,
        schedule_id,
        s3_source_id,
        started_at: hours_ago(started_hours_ago),
    }
}

#[test]
fn a_success_ends_only_failures_of_the_same_thing() {
    use BackupTarget::{ControlPlane, Service};

    let control_plane = recovered(&[(Some(1), 100, None, 1)]);
    assert!(control_plane.ended(&failed(ControlPlane, Some(1), 100, 5)));
    // The schedule was pointed at another bucket since.
    assert!(control_plane.ended(&failed(ControlPlane, Some(1), 101, 5)));
    // An ad-hoc run to the same source.
    assert!(control_plane.ended(&failed(ControlPlane, None, 100, 5)));
    assert!(!control_plane.ended(&failed(ControlPlane, None, 101, 5)));
    assert!(!control_plane.ended(&failed(ControlPlane, Some(2), 100, 5)));
    assert!(!control_plane.ended(&failed(Service(10), Some(1), 100, 5)));

    let service = recovered(&[(Some(1), 100, Some(10), 1)]);
    assert!(service.ended(&failed(Service(10), Some(1), 100, 5)));
    assert!(!service.ended(&failed(Service(11), Some(1), 100, 5)));
    assert!(!service.ended(&failed(ControlPlane, Some(1), 100, 5)));

    // A manual success says nothing about whether the schedule works.
    let manual = recovered(&[(None, 100, None, 1)]);
    assert!(manual.ended(&failed(ControlPlane, None, 100, 5)));
    assert!(!manual.ended(&failed(ControlPlane, Some(1), 100, 5)));
}

#[test]
fn only_a_run_started_after_the_failed_one_ends_it() {
    use BackupTarget::ControlPlane;

    // Several sources of successes: the newest decides.
    let recoveries = recovered(&[(Some(1), 100, None, 3), (Some(1), 101, None, 9)]);
    assert!(recoveries.ended(&failed(ControlPlane, Some(1), 100, 5)));
    assert!(!recoveries.ended(&failed(ControlPlane, Some(1), 100, 2)));
}

#[test]
fn a_failure_ends_with_what_could_have_recovered_it() {
    use BackupTarget::{ControlPlane, Service};

    let nothing_succeeded = recovered(&[]);
    assert!(nothing_succeeded.ended(&failed(ControlPlane, Some(9), 100, 5)));
    assert!(nothing_succeeded.ended(&failed(Service(99), Some(1), 100, 5)));
    assert!(nothing_succeeded.ended(&failed(ControlPlane, None, 999, 5)));
    assert!(!nothing_succeeded.ended(&failed(ControlPlane, Some(1), 100, 5)));
    assert!(!nothing_succeeded.ended(&failed(Service(10), Some(1), 100, 5)));
    assert!(!nothing_succeeded.ended(&failed(ControlPlane, None, 100, 5)));
}

#[tokio::test]
async fn a_database_error_closes_nothing_and_says_what_failed() {
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![alarm_with(json!({"backup_id": 5}))]])
            .append_query_errors([DbErr::Custom("connection reset".to_string())])
            .into_connection(),
    );
    let alarms = alarm_service(db.clone());

    let error = close_recovered_backup_alarms(db.as_ref(), &alarms)
        .await
        .expect_err("the failed backups cannot be read");

    let message = error.to_string();
    assert!(message.contains("read the failed backups"), "{message}");
    assert!(message.contains("connection reset"), "{message}");
    drop(alarms);
    let log = Arc::try_unwrap(db)
        .expect("service dropped its connection clone")
        .into_transaction_log();
    assert!(!format!("{log:?}").contains("UPDATE"), "{log:?}");
}

#[tokio::test]
async fn without_open_alarms_no_backup_is_read() {
    // A second query would find no queued result and fail.
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<alarms::Model>::new()])
            .into_connection(),
    );
    let alarms = alarm_service(db.clone());
    let closed = close_recovered_backup_alarms(db.as_ref(), &alarms)
        .await
        .expect("nothing to judge");
    assert!(closed.is_empty());
}

struct Fixture {
    _database: TestDatabase,
    db: Arc<DatabaseConnection>,
    alarms: Arc<AlarmService>,
    user_id: i32,
    source: i32,
    schedule: i32,
    service_a: i32,
    service_b: i32,
}

async fn fixture() -> Option<Fixture> {
    let database = match TestDatabase::with_migrations().await {
        Ok(database) => database,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Skipping backup alarm test: Docker runtime unavailable");
            return None;
        }
        Err(error) => panic!("Could not create isolated test database: {error}"),
    };
    let db = database.connection_arc();
    let now = Utc::now();
    let user_id = temps_entities::users::ActiveModel {
        name: Set("Operator".to_string()),
        email: Set("operator@example.invalid".to_string()),
        email_verified: Set(true),
        must_change_password: Set(false),
        mfa_enabled: Set(false),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert user")
    .id;
    let source = s3_sources::ActiveModel {
        name: Set("source".to_string()),
        bucket_name: Set("bucket".to_string()),
        region: Set("test-region-1".to_string()),
        bucket_path: Set(String::new()),
        access_key_id: Set("encrypted".to_string()),
        secret_key: Set("encrypted".to_string()),
        is_default: Set(false),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert S3 source")
    .id;
    let schedule = backup_schedules::ActiveModel {
        name: Set("nightly".to_string()),
        backup_type: Set("full".to_string()),
        retention_period: Set(7),
        s3_source_id: Set(source),
        schedule_expression: Set("0 0 0 * * *".to_string()),
        enabled: Set(true),
        tags: Set("[]".to_string()),
        target_all_services: Set(true),
        include_control_plane: Set(true),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert schedule")
    .id;
    let mut services = Vec::new();
    for name in ["orders-db", "sessions-db"] {
        services.push(
            external_services::ActiveModel {
                name: Set(name.to_string()),
                service_type: Set("postgres".to_string()),
                status: Set("running".to_string()),
                topology: Set("standalone".to_string()),
                consecutive_health_failures: Set(0),
                metrics_enabled: Set(false),
                default_backup_provisioned: Set(false),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("insert service")
            .id,
        );
    }
    Some(Fixture {
        alarms: alarm_service(db.clone()),
        db,
        user_id,
        source,
        schedule,
        service_a: services[0],
        service_b: services[1],
        _database: database,
    })
}

impl Fixture {
    async fn backup(
        &self,
        schedule_id: Option<i32>,
        service_id: Option<i32>,
        state: &str,
        started_hours_ago: i64,
    ) -> i32 {
        let metadata = match service_id {
            Some(id) => json!({"engine": "postgres_walg", "service_id": id}).to_string(),
            None => CONTROL_PLANE.to_string(),
        };
        self.child_backup(schedule_id, service_id, &metadata, state, started_hours_ago)
            .await
    }

    async fn child_backup(
        &self,
        schedule_id: Option<i32>,
        service_id: Option<i32>,
        metadata: &str,
        state: &str,
        started_hours_ago: i64,
    ) -> i32 {
        let id = self
            .row(schedule_id, metadata, state, started_hours_ago)
            .await;
        if let Some(service_id) = service_id {
            external_service_backups::ActiveModel {
                service_id: Set(service_id),
                backup_id: Set(id),
                backup_type: Set("full".to_string()),
                state: Set(state.to_string()),
                started_at: Set(hours_ago(started_hours_ago)),
                s3_location: Set(String::new()),
                metadata: Set(json!({})),
                compression_type: Set("none".to_string()),
                created_by: Set(self.user_id),
                ..Default::default()
            }
            .insert(self.db.as_ref())
            .await
            .expect("insert child backup");
        }
        id
    }

    async fn row(
        &self,
        schedule_id: Option<i32>,
        metadata: &str,
        state: &str,
        started_hours_ago: i64,
    ) -> i32 {
        backups::ActiveModel {
            name: Set("backup".to_string()),
            backup_id: Set(uuid::Uuid::new_v4().to_string()),
            schedule_id: Set(schedule_id),
            backup_type: Set("full".to_string()),
            state: Set(state.to_string()),
            started_at: Set(hours_ago(started_hours_ago)),
            finished_at: Set(Some(Utc::now())),
            s3_source_id: Set(self.source),
            s3_location: Set(String::new()),
            metadata: Set(metadata.to_string()),
            compression_type: Set("none".to_string()),
            created_by: Set(self.user_id),
            tags: Set("[]".to_string()),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .expect("insert backup")
        .id
    }

    /// A failed backup and the alarm older builds raised for it.
    async fn failure(
        &self,
        schedule_id: Option<i32>,
        service_id: Option<i32>,
        started_hours_ago: i64,
    ) -> (i32, i32) {
        let backup = self
            .backup(schedule_id, service_id, "failed", started_hours_ago)
            .await;
        let engine = service_id.map_or("control_plane", |_| "postgres_walg");
        let alarm = self
            .alarm(json!({"backup_id": backup, "engine": engine, "attempts": 1}))
            .await;
        (backup, alarm)
    }

    async fn alarm(&self, metadata: serde_json::Value) -> i32 {
        alarms::ActiveModel {
            project_id: Set(None),
            alarm_type: Set("backup_failed".to_string()),
            severity: Set("critical".to_string()),
            status: Set("firing".to_string()),
            title: Set("Backup Failed: nightly".to_string()),
            metadata: Set(Some(metadata)),
            fired_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .expect("insert alarm")
        .id
    }

    async fn sweep(&self) -> Vec<i32> {
        let mut closed = close_recovered_backup_alarms(self.db.as_ref(), &self.alarms)
            .await
            .expect("sweep");
        closed.sort_unstable();
        closed
    }
}

/// A nightly schedule's control-plane backup failed on two days; a later run
/// of it succeeded.
#[tokio::test]
async fn a_later_run_of_the_schedule_closes_its_earlier_failures() {
    let Some(f) = fixture().await else {
        return;
    };
    let nightly = Some(f.schedule);
    let (_, first) = f.failure(nightly, None, 72).await;
    let (_, second) = f.failure(nightly, None, 48).await;
    let (_, service_b) = f.failure(nightly, Some(f.service_b), 48).await;
    assert!(f.sweep().await.is_empty(), "nothing succeeded yet");

    // The older run of service B ends only now, after its newer failure.
    f.backup(nightly, Some(f.service_b), "completed", 60).await;
    f.backup(nightly, Some(f.service_a), "completed", 24).await;
    assert!(f.sweep().await.is_empty(), "nothing newer of either one");

    f.backup(nightly, None, "running", 24).await;
    assert!(f.sweep().await.is_empty(), "not completed");

    f.backup(nightly, None, "completed", 24).await;
    assert_eq!(f.sweep().await, vec![first, second]);
    assert!(f.sweep().await.is_empty(), "closed once");

    f.backup(nightly, Some(f.service_b), "completed", 24).await;
    assert_eq!(f.sweep().await, vec![service_b]);
}

#[tokio::test]
async fn a_failed_ad_hoc_run_is_closed_by_any_later_run_to_its_source() {
    let Some(f) = fixture().await else {
        return;
    };
    let (_, control_plane) = f.failure(None, None, 10).await;
    let (_, service) = f.failure(None, Some(f.service_a), 10).await;
    let (_, scheduled) = f.failure(Some(f.schedule), Some(f.service_a), 10).await;

    f.backup(None, Some(f.service_a), "completed", 5).await;
    assert_eq!(f.sweep().await, vec![service]);

    f.backup(Some(f.schedule), None, "completed", 5).await;
    assert_eq!(f.sweep().await, vec![control_plane]);

    f.backup(Some(f.schedule), Some(f.service_a), "completed", 5)
        .await;
    assert_eq!(f.sweep().await, vec![scheduled]);
}

#[tokio::test]
async fn an_alarm_whose_subject_was_deleted_is_not_stuck() {
    let Some(f) = fixture().await else {
        return;
    };
    let nightly = Some(f.schedule);
    let (backup, backup_gone) = f.failure(nightly, None, 10).await;
    let (_, service_gone) = f.failure(nightly, Some(f.service_a), 10).await;
    let (_, schedule_gone) = f.failure(nightly, Some(f.service_b), 10).await;
    let unknown = f.alarm(json!({"schedule_id": -1})).await;
    assert!(f.sweep().await.is_empty());

    // Recorded scopes outlive the row: this failure still needs a success.
    let recorded = {
        let row = backups::Entity::find_by_id(backup)
            .one(f.db.as_ref())
            .await
            .expect("query")
            .expect("row");
        let mut metadata = json!({"backup_id": backup, "engine": "control_plane"});
        BackupScope::of(&row, None)
            .expect("a control-plane backup")
            .record_in(&mut metadata);
        f.alarm(metadata).await
    };
    backups::Entity::delete_by_id(backup)
        .exec(f.db.as_ref())
        .await
        .expect("delete backup");
    assert_eq!(f.sweep().await, vec![backup_gone]);

    external_services::Entity::delete_by_id(f.service_a)
        .exec(f.db.as_ref())
        .await
        .expect("delete service");
    assert_eq!(f.sweep().await, vec![service_gone]);

    backup_schedules::Entity::delete_by_id(f.schedule)
        .exec(f.db.as_ref())
        .await
        .expect("delete schedule");
    assert_eq!(f.sweep().await, vec![schedule_gone, recorded]);

    let open = alarms::Entity::find_by_id(unknown)
        .one(f.db.as_ref())
        .await
        .expect("query")
        .expect("alarm");
    assert_eq!(open.status, "firing", "nothing tells what it was about");
}

/// What counts as a completed control-plane backup, among rows that have no
/// service of their own.
#[tokio::test]
async fn only_control_plane_rows_close_a_control_plane_failure() {
    let Some(f) = fixture().await else {
        return;
    };
    let (_, alarm) = f.failure(None, None, 10).await;

    for not_control_plane in [
        // A service whose child row is missing.
        r#"{"engine":"redis","service_id":8}"#,
        r#"{"service_id":8,"service_type":"redis"}"#,
        r#"{"engine": "postgres_walg"}"#,
    ] {
        f.row(None, not_control_plane, "completed", 5).await;
        assert!(f.sweep().await.is_empty(), "{not_control_plane}");
    }

    f.row(None, r#"{"size_bytes":10}"#, "completed", 5).await;
    assert_eq!(f.sweep().await, vec![alarm]);
}

/// What tells the target is the top level of the metadata, whatever else its
/// text mentions.
#[tokio::test]
async fn a_control_plane_row_that_mentions_a_service_counts() {
    let Some(f) = fixture().await else {
        return;
    };
    for (index, metadata) in [
        r#"{"service_id":null}"#,
        r#"{"engine":"control_plane","dump":{"service_id": 8}}"#,
    ]
    .into_iter()
    .enumerate()
    {
        let failed = 20 - 5 * i64::try_from(index).expect("fits");
        let (_, alarm) = f.failure(None, None, failed).await;
        f.row(None, metadata, "completed", failed - 1).await;
        assert_eq!(f.sweep().await, vec![alarm], "{metadata}");
    }
}

/// Deleting a service leaves its rows without a child: as many as there are,
/// they do not hide the control-plane success behind them.
#[tokio::test]
async fn rows_of_deleted_services_hide_no_control_plane_success() {
    let Some(f) = fixture().await else {
        return;
    };
    let (_, alarm) = f.failure(None, None, 10).await;
    let success = f.row(None, CONTROL_PLANE, "completed", 11).await;
    for _ in 0..2 * CANDIDATES_PER_LOOKUP {
        f.row(None, r#"{"engine":"redis","service_id":8}"#, "completed", 1)
            .await;
    }
    assert!(f.sweep().await.is_empty());
    // All at one instant, so that only their ids tell the pages apart.
    backups::Entity::update_many()
        .col_expr(
            backups::Column::StartedAt,
            sea_orm::sea_query::Expr::value(hours_ago(5)),
        )
        .filter(backups::Column::Id.gte(success))
        .exec(f.db.as_ref())
        .await
        .expect("move the rows");
    assert_eq!(f.sweep().await, vec![alarm]);
}

/// Several failures of one thing are looked up from the oldest on: however many
/// successes followed that one, the newest is the one that counts.
#[tokio::test]
async fn the_newest_success_counts_before_older_ones() {
    let Some(f) = fixture().await else {
        return;
    };
    let (_, old) = f.failure(None, None, 100).await;
    let (_, new) = f.failure(None, None, 10).await;
    for hours in 0..CANDIDATES_PER_LOOKUP {
        let hours = i64::try_from(hours).expect("fits");
        f.row(None, CONTROL_PLANE, "completed", 90 - hours).await;
    }
    f.row(
        None,
        r#"{"engine":"control_plane","dump":{"service_id":8}}"#,
        "completed",
        1,
    )
    .await;
    assert_eq!(f.sweep().await, vec![old, new]);
}

#[tokio::test]
async fn the_schedule_a_row_was_run_for_is_found_however_it_is_spaced() {
    let Some(f) = fixture().await else {
        return;
    };
    let schedule = f.schedule;
    for (index, metadata) in [
        format!(r#"{{"on_behalf_of_schedule_id":{schedule}}}"#),
        format!(r#"{{ "on_behalf_of_schedule_id" : {schedule} , "service_id": 1 }}"#),
    ]
    .into_iter()
    .enumerate()
    {
        let failed = 20 - 5 * i64::try_from(index).expect("fits");
        let (_, alarm) = f.failure(Some(schedule), Some(f.service_a), failed).await;
        for other in [
            format!(r#"{{"on_behalf_of_schedule_id":"{schedule}"}}"#),
            format!(r#"{{"run":{{"on_behalf_of_schedule_id":{schedule}}}}}"#),
        ] {
            f.child_backup(None, Some(f.service_a), &other, "completed", failed - 1)
                .await;
        }
        assert!(f.sweep().await.is_empty(), "{metadata}");
        f.child_backup(None, Some(f.service_a), &metadata, "completed", failed - 1)
            .await;
        assert_eq!(f.sweep().await, vec![alarm], "{metadata}");
    }
}

/// A completed row nobody can read is no success, and neither fails the sweep
/// nor hides the success behind it.
#[tokio::test]
async fn a_malformed_completed_row_is_no_success() {
    let Some(f) = fixture().await else {
        return;
    };
    let (_, alarm) = f.failure(None, None, 10).await;
    for malformed in [
        r#"{"engine":"control_plane""#,
        r#"["engine","control_plane"]"#,
        "",
        "not json",
        r#"{"engine":["control_plane"]}"#,
    ] {
        f.row(None, malformed, "completed", 5).await;
        assert!(f.sweep().await.is_empty(), "{malformed}");
    }
    f.row(None, CONTROL_PLANE, "completed", 6).await;
    assert_eq!(f.sweep().await, vec![alarm]);
}

/// What is read is bounded by the open alarms, not by the history behind them.
#[tokio::test]
async fn only_successes_of_open_alarms_are_read() {
    let Some(f) = fixture().await else {
        return;
    };
    let nightly = Some(f.schedule);
    for hours in 1..=30 {
        f.backup(nightly, None, "completed", hours).await;
        f.backup(None, Some(f.service_a), "completed", hours).await;
    }
    f.backup(nightly, Some(f.service_b), "completed", 1).await;

    let scheduled = (Origin::Schedule(f.schedule), BackupTarget::ControlPlane);
    let ad_hoc = (
        Origin::S3Source(f.source),
        BackupTarget::Service(f.service_b),
    );
    let lookup = |subject| Lookup {
        subject,
        after: hours_ago(100),
        before: None,
    };
    let rows = candidates(f.db.as_ref(), &[lookup(scheduled), lookup(ad_hoc)])
        .await
        .expect("query");
    let of = |lookup| rows.iter().filter(move |row| row.lookup == lookup);
    assert_eq!(of(0).count(), CANDIDATES_PER_LOOKUP);
    assert!(of(0).all(|row| row.schedule_id == nightly && row.service_id.is_none()));
    assert_eq!(of(1).count(), 1);
    assert!(of(1).all(|row| row.service_id == Some(f.service_b)));
    assert_eq!(rows.len(), CANDIDATES_PER_LOOKUP + 1);
}

/// More alarms than one statement looks up at once.
#[tokio::test]
async fn more_failures_than_one_statement_holds_are_all_judged() {
    let Some(f) = fixture().await else {
        return;
    };
    let failure = |schedule_id| BackupScope {
        target: BackupTarget::ControlPlane,
        schedule_id: Some(schedule_id),
        s3_source_id: f.source,
        started_at: hours_ago(5),
    };
    f.backup(Some(f.schedule), None, "completed", 1).await;
    let mut failures: Vec<BackupScope> = (0..1_100).map(|n| failure(1_000_000 + n)).collect();
    failures.push(failure(f.schedule));
    let recoveries = recoveries(f.db.as_ref(), &failures).await.expect("read");
    assert_eq!(recoveries.schedules, HashSet::from([f.schedule]));
    assert_eq!(recoveries.successes.len(), 1);
    assert!(recoveries.ended(&failure(f.schedule)));
}

/// The service backups of a whole-instance run have no `schedule_id`, and must
/// not get one: the schedule's retention would then delete them. They still
/// recover the schedule's failure of that service.
#[tokio::test]
async fn a_row_run_on_behalf_of_a_schedule_recovers_it_outside_its_retention() {
    let Some(f) = fixture().await else {
        return;
    };
    let alarm = |schedule_id| {
        let mut metadata = json!({"schedule_name": "External Service: orders-db"});
        BackupScope {
            target: BackupTarget::Service(f.service_a),
            schedule_id,
            s3_source_id: f.source,
            started_at: hours_ago(30 * 24),
        }
        .record_in(&mut metadata);
        f.alarm(metadata)
    };
    let scheduled = alarm(Some(f.schedule)).await;

    // Ad hoc, and on behalf of another schedule whose id starts the same.
    f.backup(None, Some(f.service_a), "completed", 20 * 24)
        .await;
    let on_behalf_of =
        |schedule: String| format!(r#"{{"on_behalf_of_schedule_id":{schedule},"service_id":1}}"#);
    f.child_backup(
        None,
        Some(f.service_a),
        &on_behalf_of(format!("{}0", f.schedule)),
        "completed",
        20 * 24,
    )
    .await;
    assert!(f.sweep().await.is_empty());

    // Older than the schedule's retention of 7 days.
    let recovered = f
        .child_backup(
            None,
            Some(f.service_a),
            &on_behalf_of(f.schedule.to_string()),
            "completed",
            20 * 24,
        )
        .await;
    assert_eq!(f.sweep().await, vec![scheduled]);

    let expired = f.backup(Some(f.schedule), None, "completed", 20 * 24).await;
    let preview = make_scope_test_service(f.db.clone())
        .preview_retention(Some(f.schedule))
        .await
        .expect("preview");
    let uuid = |id| {
        let db = f.db.clone();
        async move {
            backups::Entity::find_by_id(id)
                .one(db.as_ref())
                .await
                .expect("query")
                .expect("row")
                .backup_id
        }
    };
    assert_eq!(preview.candidate_backup_ids, vec![uuid(expired).await]);
    assert_ne!(uuid(recovered).await, uuid(expired).await);
}

/// The oldest go first; the rest follow on later passes, and alarms that stay
/// open do not use up the pass.
#[tokio::test]
async fn one_pass_closes_a_bounded_number_of_alarms_oldest_first() {
    let Some(f) = fixture().await else {
        return;
    };
    for _ in 0..MAX_CLOSED_PER_PASS {
        f.alarm(json!({"schedule_id": -1})).await;
    }
    let mut ended = Vec::new();
    for _ in 0..MAX_CLOSED_PER_PASS + 3 {
        ended.push(f.alarm(json!({"backup_id": 987_654})).await);
    }
    let (first, rest) = ended.split_at(MAX_CLOSED_PER_PASS);
    assert_eq!(f.sweep().await, first);
    assert_eq!(f.sweep().await, rest);
    assert!(f.sweep().await.is_empty());
}

#[tokio::test]
async fn an_acknowledged_alarm_closes_too() {
    let Some(f) = fixture().await else {
        return;
    };
    let (_, alarm) = f.failure(Some(f.schedule), None, 10).await;
    f.alarms
        .acknowledge_alarm(alarm, None, f.user_id)
        .await
        .expect("acknowledge");
    f.backup(Some(f.schedule), None, "completed", 5).await;
    assert_eq!(f.sweep().await, vec![alarm]);
}

/// A failure raised from now on carries what it is matched on.
#[tokio::test]
async fn a_new_alarm_records_the_scope_of_its_backup() {
    let Some(f) = fixture().await else {
        return;
    };
    let backup = f
        .backup(Some(f.schedule), Some(f.service_a), "failed", 10)
        .await;
    BackupNotificationAdapter::new(f.alarms.clone(), f.db.clone())
        .notify_failed(BackupFailureContext {
            backup_id: backup,
            engine: "postgres_walg".to_string(),
            attempts: 1,
            max_attempts: 1,
            error_message: "bucket unreachable".to_string(),
            failed_at: Utc::now(),
        })
        .await;

    let alarm = f
        .alarms
        .open_system_alarm(AlarmType::BackupFailed)
        .await
        .expect("query")
        .expect("an alarm was raised");
    let metadata = alarm.metadata.expect("metadata");
    let row = backups::Entity::find_by_id(backup)
        .one(f.db.as_ref())
        .await
        .expect("query")
        .expect("row");
    assert_eq!(metadata["backup_id"], backup);
    assert_eq!(metadata["engine"], "postgres_walg");
    assert_eq!(
        BackupScope::recorded_in(&metadata),
        Some(BackupScope {
            target: BackupTarget::Service(f.service_a),
            schedule_id: Some(f.schedule),
            s3_source_id: f.source,
            started_at: row.started_at,
        })
    );
}
