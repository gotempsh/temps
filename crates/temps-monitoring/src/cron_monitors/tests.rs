// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use sea_orm::{ActiveModelTrait, Set};

fn reason_for(config: serde_json::Value) -> String {
    let config: MonitorConfig = serde_json::from_value(config).expect("config parses");
    match config.validate(Utc::now()) {
        Err(CronMonitorError::Invalid { reason }) => reason,
        other => panic!("expected an invalid config, got {other:?}"),
    }
}

/// #2101: each schedule problem says what is wrong and what is accepted,
/// instead of one "schedule or timezone is unsupported" for all of them.
#[test]
fn every_schedule_failure_has_its_own_message() {
    let crontab =
        |value: &str| serde_json::json!({"schedule": {"type": "crontab", "value": value}});
    let interval = |value: u32, unit: &str| serde_json::json!({"schedule": {"type": "interval", "value": value, "unit": unit}});
    let cases = [
        (crontab("61 * * * *"), "crontab '61 * * * *' is invalid"),
        (crontab("0 0 3 * * *"), "has 6 field(s); use exactly five"),
        (
            serde_json::json!({"schedule": {"type": "crontab", "value": "0 3 * * *"}, "timezone": "Mars/Olympus"}),
            "timezone 'Mars/Olympus' is not an IANA time zone name",
        ),
        (
            interval(2, "fortnight"),
            "interval unit 'fortnight' is not supported; use minute, hour, day or week",
        ),
        (interval(0, "day"), "interval value must be at least 1"),
        (interval(53, "week"), "longer than the maximum of one year"),
    ];
    let mut seen = std::collections::HashSet::new();
    for (config, expected) in cases {
        let reason = reason_for(config.clone());
        assert!(reason.contains(expected), "{config}: {reason}");
        assert!(seen.insert(reason), "messages must differ");
    }
}

#[test]
fn each_limit_names_its_field_and_range_even_past_u32() {
    let schedule = serde_json::json!({"type": "interval", "value": 5, "unit": "minute"});
    let reason = reason_for(serde_json::json!({"schedule": schedule, "checkin_margin": 0}));
    assert_eq!(
        reason,
        "checkin_margin must be between 1 and 40320 minutes; got 0"
    );
    // Past u32 used to be a 422 deserialization error.
    let reason =
        reason_for(serde_json::json!({"schedule": schedule, "checkin_margin": 99_999_999_999_u64}));
    assert_eq!(
        reason,
        "checkin_margin must be between 1 and 40320 minutes; got a larger value"
    );
    let reason = reason_for(serde_json::json!({"schedule": schedule, "recovery_threshold": 101}));
    assert_eq!(
        reason,
        "recovery_threshold must be between 1 and 100; got 101"
    );
    let reason = reason_for(serde_json::json!({"schedule": schedule, "max_runtime": -1}));
    assert!(
        reason.starts_with("max_runtime must be between"),
        "{reason}"
    );
}

#[test]
fn a_config_patch_merges_into_the_stored_config() {
    let stored: MonitorConfig = serde_json::from_value(serde_json::json!({
        "schedule": {"type": "crontab", "value": "0 3 * * *"},
        "timezone": "Europe/Madrid",
        "checkin_margin": 5,
        "max_runtime": 30,
        "failure_issue_threshold": 3,
        "recovery_threshold": 2
    }))
    .expect("stored config parses");
    let patch: MonitorConfigPatch = serde_json::from_value(serde_json::json!({
        "schedule": {"type": "crontab", "value": "0 4 * * *"}
    }))
    .expect("patch parses");
    let merged = patch.apply(Some(stored)).expect("merge");
    assert!(
        matches!(merged.schedule, MonitorSchedule::Crontab { ref value } if value == "0 4 * * *")
    );
    assert_eq!(merged.timezone, "Europe/Madrid");
    assert_eq!(merged.checkin_margin, 5);
    assert_eq!(merged.failure_issue_threshold, 3);
    assert_eq!(merged.recovery_threshold, 2);

    // Nothing stored yet: the schedule is required, the rest default.
    assert!(matches!(
        MonitorConfigPatch::default().apply(None),
        Err(CronMonitorError::Invalid { .. })
    ));
    let fresh = MonitorConfigPatch {
        schedule: Some(MonitorSchedule::Interval {
            value: 1,
            unit: "hour".into(),
        }),
        ..Default::default()
    }
    .apply(None)
    .expect("a schedule is enough");
    assert_eq!(fresh.timezone, "UTC");
    assert_eq!(fresh.checkin_margin, 1);
}

#[test]
fn severity_defaults_to_warning_and_a_patch_changes_it() {
    let stored: MonitorConfig = serde_json::from_value(serde_json::json!({
        "schedule": {"type": "crontab", "value": "0 3 * * *"}
    }))
    .expect("a config without severity parses");
    assert_eq!(stored.severity, MonitorSeverity::Warning);
    assert!(serde_json::to_value(&stored)
        .expect("serializes")
        .get("severity")
        .is_none());
    assert_eq!(
        crate::AlarmSeverity::from(stored.severity),
        crate::AlarmSeverity::Warning
    );
    let patch: MonitorConfigPatch =
        serde_json::from_value(serde_json::json!({"severity": "info"})).expect("patch parses");
    let merged = patch.apply(Some(stored)).expect("merge");
    assert_eq!(merged.severity, MonitorSeverity::Info);
    assert_eq!(
        serde_json::to_value(&merged).expect("serializes")["severity"],
        "info"
    );
    assert!(serde_json::from_value::<MonitorConfig>(serde_json::json!({
        "schedule": {"type": "crontab", "value": "0 3 * * *"},
        "severity": "emergency"
    }))
    .is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_monitor_raises_its_alarm_at_the_configured_severity() {
    let db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(e) if temps_test_utils::is_container_runtime_unavailable(&e.to_string()) => {
            eprintln!("Cron DB integration unavailable: {e}");
            return;
        }
        Err(e) => panic!("Cron DB setup failed: {e}"),
    };
    let project = temps_entities::projects::ActiveModel {
        name: Set("Synthetic severity".into()),
        slug: Set(uuid::Uuid::new_v4().to_string()),
        repo_name: Set("synthetic".into()),
        repo_owner: Set("synthetic".into()),
        directory: Set("/synthetic".into()),
        main_branch: Set("main".into()),
        preset: Set(temps_entities::preset::Preset::NextJs),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.connection())
    .await
    .unwrap();
    let service = CronMonitorService::new(db.connection_arc());
    let alarms = crate::AlarmService::new(
        db.connection_arc(),
        Arc::new(Notifications),
        Arc::new(Queue),
    );
    let now = DateTime::parse_from_rfc3339("2026-10-19T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let failed = |slug: &str, id: char, config: serde_json::Value| MonitorCheckIn {
        id: id.to_string().repeat(32),
        slug: slug.into(),
        status: "error".into(),
        duration: None,
        config: Some(serde_json::from_value(config).unwrap()),
        release: None,
        environment: None,
        trace_id: None,
        span_id: None,
    };
    let schedule = serde_json::json!({"type": "interval", "value": 5, "unit": "minute"});
    service
        .ingest_at(
            project.id,
            None,
            None,
            vec![
                failed(
                    "synthetic-default",
                    'd',
                    serde_json::json!({"schedule": schedule}),
                ),
                failed(
                    "synthetic-info",
                    'e',
                    serde_json::json!({"schedule": schedule, "severity": "info"}),
                ),
            ],
            now,
        )
        .await
        .unwrap();
    service.sync_alarms(&alarms).await.unwrap();
    let (fired, total) = alarms
        .list_alarms(Some(project.id), crate::AlarmFilters::default(), 1, 20)
        .await
        .unwrap();
    assert_eq!(total, 2);
    let severity_of = |slug: &str| {
        fired
            .iter()
            .find(|alarm| alarm.metadata.as_ref().unwrap()["monitor_slug"] == slug)
            .unwrap_or_else(|| panic!("no alarm for {slug}"))
            .severity
            .clone()
    };
    assert_eq!(severity_of("synthetic-default"), "warning");
    assert_eq!(severity_of("synthetic-info"), "info");
}
pub(super) struct Notifications;
#[async_trait::async_trait]
impl temps_core::notifications::NotificationService for Notifications {
    async fn send_notification(
        &self,
        _: temps_core::notifications::NotificationData,
    ) -> Result<(), temps_core::notifications::NotificationError> {
        Ok(())
    }
    async fn send_email(
        &self,
        _: temps_core::notifications::EmailMessage,
    ) -> Result<(), temps_core::notifications::NotificationError> {
        Ok(())
    }
    async fn is_configured(&self) -> Result<bool, temps_core::notifications::NotificationError> {
        Ok(false)
    }
}
pub(super) struct Queue;
#[async_trait::async_trait]
impl temps_core::JobQueue for Queue {
    async fn send(&self, _: temps_core::Job) -> Result<(), temps_core::jobs::QueueError> {
        Ok(())
    }
    fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
        panic!("unused in cron monitor test")
    }
}
#[test]
fn storage_errors_preserve_operation_scope_source_and_retry_policy() {
    use std::error::Error;
    let error = CronMonitorError::from(DbErr::Conn(sea_orm::RuntimeErr::Internal(
        "synthetic unavailable".into(),
    )))
    .with_context("persist check-in", Some(17), Some(23));
    let message = error.to_string();
    for expected in ["persist check-in", "17", "23", "synthetic unavailable"] {
        assert!(message.contains(expected), "{message}");
    }
    assert!(error.is_retryable());
    assert!(error.source().is_some());
    let permanent = CronMonitorError::from(DbErr::Type("synthetic invalid type".into()))
        .with_context("read monitor", Some(17), Some(23));
    assert!(!permanent.is_retryable());
    let alarm = CronMonitorError::from(crate::AlarmError::Database {
        operation: "insert alarm".into(),
        reason: "synthetic alarm storage failure".into(),
    })
    .with_context("raise cron failure alarm", Some(17), Some(23));
    for expected in [
        "raise cron failure alarm",
        "17",
        "23",
        "insert alarm",
        "synthetic alarm storage failure",
    ] {
        assert!(alarm.to_string().contains(expected));
    }
    assert!(alarm.source().is_some());
}

#[test]
fn schedules_validate_timezone_units_and_minute_precision() {
    let now = DateTime::parse_from_rfc3339("2026-03-29T00:59:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let config:MonitorConfig=serde_json::from_value(serde_json::json!({"schedule":{"type":"crontab","value":"0 3 * * *"},"timezone":"Europe/Madrid"})).unwrap();
    assert_eq!(
        config.next_after(now).unwrap().to_rfc3339(),
        "2026-03-29T01:00:00+00:00"
    );
    let monday = DateTime::parse_from_rfc3339("2026-10-19T00:01:00Z")
        .unwrap()
        .with_timezone(&Utc);
    for (expression, expected) in [
        ("0 0 * * 0", "2026-10-25T00:00:00+00:00"),
        ("0 0 * * 7", "2026-10-25T00:00:00+00:00"),
        ("0 0 * * 1-5", "2026-10-20T00:00:00+00:00"),
        ("0 0 1 * 1", "2026-10-26T00:00:00+00:00"),
    ] {
        let config: MonitorConfig = serde_json::from_value(
            serde_json::json!({"schedule":{"type":"crontab","value":expression}}),
        )
        .unwrap();
        assert_eq!(
            config.next_after(monday).unwrap().to_rfc3339(),
            expected,
            "Unix crontab {expression}"
        );
    }
    for value in [
        serde_json::json!({"schedule":{"type":"interval","value":0,"unit":"minute"}}),
        serde_json::json!({"schedule":{"type":"interval","value":1,"unit":"second"}}),
        serde_json::json!({"schedule":{"type":"crontab","value":"* * * * * *"}}),
        serde_json::json!({"schedule":{"type":"crontab","value":"0 0 31 2 *"}}),
        serde_json::json!({"schedule":{"type":"crontab","value":"* * * * *"},"timezone":"invalid"}),
    ] {
        assert!(serde_json::from_value::<MonitorConfig>(value)
            .unwrap()
            .validate(now)
            .is_err());
    }
}
/// croner 5.0.2 refuses an empty list entry that earlier releases
/// ignored. A schedule in that form is refused when saved, with the
/// parser's reason, rather than stored and broken later.
#[test]
fn a_crontab_with_an_empty_list_entry_is_refused_on_save() {
    for value in ["5, * * * *", "0 ,3 * * *", "0 1,,3 * * *"] {
        let reason =
            reason_for(serde_json::json!({"schedule": {"type": "crontab", "value": value}}));
        assert!(
            reason.contains(&format!("crontab '{value}' is invalid"))
                && reason.contains("Empty field or list entry"),
            "{value}: {reason}"
        );
    }
}

/// A migrated database and a project in it, or `None` when no container
/// runtime is available.
async fn database_with_project() -> Option<(
    temps_test_utils::TestDatabase,
    temps_entities::projects::Model,
)> {
    let db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(e) if temps_test_utils::is_container_runtime_unavailable(&e.to_string()) => {
            eprintln!("Cron DB integration unavailable: {e}");
            return None;
        }
        Err(e) => panic!("Cron DB setup failed: {e}"),
    };
    let project = temps_entities::projects::ActiveModel {
        name: Set("Synthetic monitors".into()),
        slug: Set(uuid::Uuid::new_v4().to_string()),
        repo_name: Set("synthetic".into()),
        repo_owner: Set("synthetic".into()),
        directory: Set("/synthetic".into()),
        main_branch: Set("main".into()),
        preset: Set(temps_entities::preset::Preset::NextJs),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.connection())
    .await
    .unwrap();
    Some((db, project))
}

/// A check-in to `slug`, carrying `schedule` as its monitor's crontab
/// when given.
fn sdk_check_in(slug: &str, id: char, status: &str, schedule: Option<&str>) -> MonitorCheckIn {
    MonitorCheckIn {
        id: id.to_string().repeat(32),
        slug: slug.into(),
        status: status.into(),
        duration: None,
        config: schedule.map(|value| {
            serde_json::from_value(serde_json::json!({
                "schedule": {"type": "crontab", "value": value},
                "max_runtime": 5,
            }))
            .unwrap()
        }),
        release: None,
        environment: None,
        trace_id: None,
        span_id: None,
    }
}

/// Store `value` as monitor `id`'s crontab, as an earlier cron parser
/// accepted it, and return the stored configuration.
async fn store_legacy_schedule(
    db: &temps_test_utils::TestDatabase,
    id: i32,
    value: &str,
) -> serde_json::Value {
    let config = serde_json::json!({
        "schedule": {"type": "crontab", "value": value},
        "timezone": "UTC", "checkin_margin": 1, "max_runtime": 5,
        "failure_issue_threshold": 1, "recovery_threshold": 1
    });
    db.connection()
        .execute(sql(
            "UPDATE cron_monitors SET config=$2 WHERE id=$1",
            vec![id.into(), config.clone().into()],
        ))
        .await
        .unwrap();
    config
}

/// A started run still times out on a monitor whose stored schedule no
/// longer parses: timing out needs no schedule, so only the missed-start
/// check is skipped. The failure is recorded for alarm sync, and the
/// monitor is looked at again by its next started run's deadline rather
/// than an hour later.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unparsable_stored_schedule_still_times_out_started_runs() {
    let Some((db, project)) = database_with_project().await else {
        return;
    };
    let service = CronMonitorService::new(db.connection_arc());
    let start = DateTime::parse_from_rfc3339("2026-10-19T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let hung = sdk_check_in("legacy-job", '1', "in_progress", Some("5 * * * *"));
    service
        .ingest_at(project.id, None, None, vec![hung], start)
        .await
        .unwrap();
    let running = sdk_check_in("legacy-job", '2', "in_progress", Some("5 * * * *"));
    service
        .ingest_at(
            project.id,
            None,
            None,
            vec![running],
            start + Duration::minutes(3),
        )
        .await
        .unwrap();
    let id = service.list(project.id, 100, 0).await.unwrap()[0].id;
    store_legacy_schedule(&db, id, "5, * * * *").await;

    // The first run's deadline (00:05) and the expected start (00:05,
    // one minute's margin) have passed; the second run's (00:08) has not.
    let now = start + Duration::minutes(6);
    assert_eq!(service.detect_due(now).await.unwrap(), 1);

    let runs = service.runs(project.id, id, 100, 0).await.unwrap();
    let status_of = |check_in: char| {
        runs.iter()
            .find(|run| run.check_in_id == check_in.to_string().repeat(32))
            .map(|run| run.status.clone())
            .unwrap()
    };
    assert_eq!(status_of('1'), "timeout");
    assert_eq!(status_of('2'), "in_progress");
    assert!(runs.iter().all(|run| run.status != "missed"), "{runs:?}");
    let row = db
        .connection()
        .query_one(sql(
            "SELECT status, alarm_pending, next_check_at FROM cron_monitors WHERE id=$1",
            vec![id.into()],
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.try_get::<String>("", "status").unwrap(), "failing");
    assert!(row.try_get::<bool>("", "alarm_pending").unwrap());
    assert_eq!(
        row.try_get::<DateTime<Utc>>("", "next_check_at").unwrap(),
        start + Duration::minutes(8),
        "looked at again by the running run's deadline"
    );
}

/// A monitor whose stored configuration does not decode cannot time out
/// its started runs, so their overdue deadlines must not bring its next
/// look forward: it would come due on every tick, and enough such
/// monitors would take every batch slot from the healthy ones. It waits
/// the full retry interval, and a healthy monitor due in the same batch
/// is still checked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_undecodable_configuration_with_overdue_runs_is_not_due_every_tick() {
    let Some((db, project)) = database_with_project().await else {
        return;
    };
    let service = CronMonitorService::new(db.connection_arc());
    let start = DateTime::parse_from_rfc3339("2026-10-19T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let hung = sdk_check_in("undecodable-job", '1', "in_progress", Some("5 * * * *"));
    let healthy = sdk_check_in("healthy-job", '2', "ok", Some("5 * * * *"));
    service
        .ingest_at(project.id, None, None, vec![hung, healthy], start)
        .await
        .unwrap();
    let monitors = service.list(project.id, 100, 0).await.unwrap();
    let id_of = |slug: &str| monitors.iter().find(|m| m.slug == slug).unwrap().id;
    let (undecodable, healthy) = (id_of("undecodable-job"), id_of("healthy-job"));
    let stored = serde_json::json!({"schedule": {"type": "unknown"}});
    db.connection()
        .execute(sql(
            "UPDATE cron_monitors SET config=$2 WHERE id=$1",
            vec![undecodable.into(), stored.clone().into()],
        ))
        .await
        .unwrap();

    // The started run's deadline (00:05) and both expected starts (00:05,
    // one minute's margin) have passed.
    let now = start + Duration::minutes(6);
    assert_eq!(service.detect_due(now).await.unwrap(), 2);
    let runs = service.runs(project.id, healthy, 100, 0).await.unwrap();
    assert!(runs.iter().any(|run| run.status == "missed"), "{runs:?}");

    let row = db
        .connection()
        .query_one(sql(
            "SELECT config, next_check_at FROM cron_monitors WHERE id=$1",
            vec![undecodable.into()],
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        row.try_get::<serde_json::Value>("", "config").unwrap(),
        stored
    );
    assert_eq!(
        row.try_get::<DateTime<Utc>>("", "next_check_at").unwrap(),
        now + Duration::minutes(UNEVALUABLE_MONITOR_RETRY_MINUTES),
        "not brought forward to the overdue deadline"
    );
    assert_eq!(
        service
            .detect_due(now + Duration::seconds(15))
            .await
            .unwrap(),
        0,
        "neither monitor is due on the next tick"
    );
}

/// A monitor its SDK configures can be repaired by the SDK: once it is
/// overdue with a stored schedule that no longer parses, a check-in
/// without a schedule is still stored, and one carrying a new schedule
/// replaces the stored one. Before, both were refused with the old
/// schedule's parse error, and only an edit in Temps recovered it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_sdk_check_in_repairs_an_unparsable_stored_schedule() {
    let Some((db, project)) = database_with_project().await else {
        return;
    };
    let service = CronMonitorService::new(db.connection_arc());
    let start = DateTime::parse_from_rfc3339("2026-10-19T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    service
        .ingest_at(
            project.id,
            None,
            None,
            vec![sdk_check_in("legacy-job", '1', "ok", Some("5 * * * *"))],
            start,
        )
        .await
        .unwrap();
    let id = service.list(project.id, 100, 0).await.unwrap()[0].id;
    let legacy = store_legacy_schedule(&db, id, "5, * * * *").await;
    let overdue = start + Duration::hours(2);

    service
        .ingest_at(
            project.id,
            None,
            None,
            vec![sdk_check_in("legacy-job", '2', "ok", None)],
            overdue,
        )
        .await
        .expect("a check-in without a schedule is stored");
    async fn read(
        db: &temps_test_utils::TestDatabase,
        id: i32,
    ) -> (serde_json::Value, DateTime<Utc>) {
        let row = db
            .connection()
            .query_one(sql(
                "SELECT config, next_expected_at FROM cron_monitors WHERE id=$1",
                vec![id.into()],
            ))
            .await
            .unwrap()
            .unwrap();
        (
            row.try_get("", "config").unwrap(),
            row.try_get("", "next_expected_at").unwrap(),
        )
    }
    assert_eq!(read(&db, id).await.0, legacy, "left as stored");

    let repaired = overdue + Duration::minutes(1);
    service
        .ingest_at(
            project.id,
            None,
            None,
            vec![sdk_check_in("legacy-job", '3', "ok", Some("5 * * * *"))],
            repaired,
        )
        .await
        .expect("a check-in carrying a new schedule is stored");
    let (config, next_expected_at) = read(&db, id).await;
    assert_eq!(config["schedule"]["value"], "5 * * * *");
    assert_eq!(
        next_expected_at,
        DateTime::parse_from_rfc3339("2026-10-19T02:05:00Z")
            .unwrap()
            .with_timezone(&Utc)
    );
    let runs = service.runs(project.id, id, 100, 0).await.unwrap();
    assert_eq!(runs.iter().filter(|run| run.status == "ok").count(), 3);
}

/// A monitor its SDK configures can be repaired by the SDK even when its
/// stored configuration does not decode at all: a check-in carrying a
/// valid configuration replaces it. A check-in without one, and any
/// check-in to a monitor configured in Temps, still gets the typed error
/// naming the monitor, and the stored configuration is left as it was.
/// Before, every check-in was refused, so only an edit in Temps
/// recovered an SDK-configured monitor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_sdk_check_in_repairs_an_undecodable_stored_configuration() {
    let Some((db, project)) = database_with_project().await else {
        return;
    };
    let service = CronMonitorService::new(db.connection_arc());
    let start = DateTime::parse_from_rfc3339("2026-10-19T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    service
        .ingest_at(
            project.id,
            None,
            None,
            vec![
                sdk_check_in("sdk-job", '1', "ok", Some("5 * * * *")),
                sdk_check_in("managed-job", '2', "ok", Some("5 * * * *")),
            ],
            start,
        )
        .await
        .unwrap();
    let monitors = service.list(project.id, 100, 0).await.unwrap();
    let id_of = |slug: &str| monitors.iter().find(|m| m.slug == slug).unwrap().id;
    let (sdk, managed) = (id_of("sdk-job"), id_of("managed-job"));
    let undecodable = serde_json::json!({"schedule": {"type": "unknown"}});
    db.connection()
        .execute(sql(
            "UPDATE cron_monitors SET config=$2, managed_config=(id=$3) WHERE id IN ($1, $3)",
            vec![sdk.into(), undecodable.clone().into(), managed.into()],
        ))
        .await
        .unwrap();
    let stored = |id: i32| {
        let db = &db;
        async move {
            db.connection()
                .query_one(sql(
                    "SELECT config FROM cron_monitors WHERE id=$1",
                    vec![id.into()],
                ))
                .await
                .unwrap()
                .unwrap()
                .try_get::<serde_json::Value>("", "config")
                .unwrap()
        }
    };
    let later = start + Duration::hours(2);

    let error = service
        .ingest_at(
            project.id,
            None,
            None,
            vec![sdk_check_in("sdk-job", '3', "ok", None)],
            later,
        )
        .await
        .expect_err("nothing replaces the configuration");
    assert!(
        matches!(error, CronMonitorError::StoredConfiguration { monitor_id } if monitor_id == sdk),
        "{error:?}"
    );
    let error = service
        .ingest_at(
            project.id,
            None,
            None,
            vec![sdk_check_in("managed-job", '4', "ok", Some("5 * * * *"))],
            later,
        )
        .await
        .expect_err("the SDK does not configure a managed monitor");
    assert!(
        matches!(error, CronMonitorError::StoredConfiguration { monitor_id } if monitor_id == managed),
        "{error:?}"
    );
    assert_eq!(stored(sdk).await, undecodable, "left as stored");
    assert_eq!(stored(managed).await, undecodable, "left as stored");

    service
        .ingest_at(
            project.id,
            None,
            None,
            vec![sdk_check_in("sdk-job", '5', "ok", Some("5 * * * *"))],
            later,
        )
        .await
        .expect("a check-in carrying a configuration is stored");
    let repaired = stored(sdk).await;
    assert_eq!(repaired["schedule"]["value"], "5 * * * *");
    assert_eq!(repaired["max_runtime"], 5);
    let monitor = service
        .list(project.id, 100, 0)
        .await
        .unwrap()
        .into_iter()
        .find(|m| m.id == sdk)
        .unwrap();
    assert_eq!(
        monitor.next_expected_at,
        DateTime::parse_from_rfc3339("2026-10-19T02:05:00Z")
            .unwrap()
            .with_timezone(&Utc)
    );
    let runs = service.runs(project.id, sdk, 100, 0).await.unwrap();
    assert_eq!(runs.iter().filter(|run| run.status == "ok").count(), 2);
}

/// One monitor whose stored schedule no longer parses (a trailing comma
/// saved before croner 5.0.2) is skipped by missed-run detection, with
/// its stored configuration untouched, while every other monitor in the
/// batch still has its missed run recorded. Before, its error rolled
/// back the whole batch on every tick.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unparsable_stored_schedule_does_not_fail_the_batch() {
    let db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(e) if temps_test_utils::is_container_runtime_unavailable(&e.to_string()) => {
            eprintln!("Cron DB integration unavailable: {e}");
            return;
        }
        Err(e) => panic!("Cron DB setup failed: {e}"),
    };
    let project = temps_entities::projects::ActiveModel {
        name: Set("Synthetic monitors".into()),
        slug: Set(uuid::Uuid::new_v4().to_string()),
        repo_name: Set("synthetic".into()),
        repo_owner: Set("synthetic".into()),
        directory: Set("/synthetic".into()),
        main_branch: Set("main".into()),
        preset: Set(temps_entities::preset::Preset::NextJs),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.connection())
    .await
    .unwrap();
    let service = CronMonitorService::new(db.connection_arc());
    let now = DateTime::parse_from_rfc3339("2026-10-19T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let check_in = |slug: &str, id: char| MonitorCheckIn {
        id: id.to_string().repeat(32),
        slug: slug.into(),
        status: "ok".into(),
        duration: None,
        config: Some(
            serde_json::from_value(serde_json::json!({
                "schedule": {"type": "crontab", "value": "5 * * * *"}
            }))
            .unwrap(),
        ),
        release: None,
        environment: None,
        trace_id: None,
        span_id: None,
    };
    service
        .ingest_at(
            project.id,
            None,
            None,
            vec![
                check_in("before-job", '1'),
                check_in("stale-job", '2'),
                check_in("after-job", '3'),
            ],
            now,
        )
        .await
        .unwrap();
    let monitors = service.list(project.id, 100, 0).await.unwrap();
    let id_of = |slug: &str| {
        monitors
            .iter()
            .find(|monitor| monitor.slug == slug)
            .map(|monitor| monitor.id)
            .unwrap()
    };
    let stale = id_of("stale-job");
    // What an earlier croner accepted and stored.
    let stale_config = serde_json::json!({
        "schedule": {"type": "crontab", "value": "5, * * * *"},
        "timezone": "UTC", "checkin_margin": 1, "max_runtime": 1440,
        "failure_issue_threshold": 1, "recovery_threshold": 1
    });
    db.connection()
        .execute(sql(
            "UPDATE cron_monitors SET config=$2 WHERE id=$1",
            vec![stale.into(), stale_config.clone().into()],
        ))
        .await
        .unwrap();

    let later = now + Duration::hours(2);
    assert_eq!(service.detect_due(later).await.unwrap(), 3);

    for slug in ["before-job", "after-job"] {
        let runs = service.runs(project.id, id_of(slug), 100, 0).await.unwrap();
        assert!(
            runs.iter().any(|run| run.status == "missed"),
            "{slug}: {:?}",
            runs.iter().map(|run| &run.status).collect::<Vec<_>>()
        );
    }
    let runs = service.runs(project.id, stale, 100, 0).await.unwrap();
    assert!(runs.iter().all(|run| run.status != "missed"), "{runs:?}");
    let row = db
        .connection()
        .query_one(sql(
            "SELECT config, next_check_at FROM cron_monitors WHERE id=$1",
            vec![stale.into()],
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        row.try_get::<serde_json::Value>("", "config").unwrap(),
        stale_config,
        "the stored configuration is not rewritten"
    );
    assert_eq!(
        row.try_get::<DateTime<Utc>>("", "next_check_at").unwrap(),
        later + Duration::minutes(UNEVALUABLE_MONITOR_RETRY_MINUTES),
        "looked at again later, not every tick"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persisted_check_ins_deadlines_retries_thresholds_and_ownership() {
    let db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(e) if temps_test_utils::is_container_runtime_unavailable(&e.to_string()) => {
            eprintln!("Cron DB integration unavailable: {e}");
            return;
        }
        Err(e) => panic!("Cron DB setup failed: {e}"),
    };
    let project = temps_entities::projects::ActiveModel {
        name: Set("Synthetic monitor".into()),
        slug: Set(uuid::Uuid::new_v4().to_string()),
        repo_name: Set("synthetic".into()),
        repo_owner: Set("synthetic".into()),
        directory: Set("/synthetic".into()),
        main_branch: Set("main".into()),
        preset: Set(temps_entities::preset::Preset::NextJs),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.connection())
    .await
    .unwrap();
    let service = Arc::new(CronMonitorService::new(db.connection_arc()));
    let now = DateTime::parse_from_rfc3339("2026-10-19T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let config:MonitorConfig=serde_json::from_value(serde_json::json!({"schedule":{"type":"interval","value":5,"unit":"minute"},"max_runtime":1,"failure_issue_threshold":2,"recovery_threshold":2})).unwrap();
    let item = |id: &str, status: &str| MonitorCheckIn {
        id: id.into(),
        slug: "synthetic-job".into(),
        status: status.into(),
        duration: None,
        config: Some(config.clone()),
        release: Some("synthetic-release".into()),
        environment: Some("synthetic-env".into()),
        trace_id: Some("a".repeat(32)),
        span_id: Some("b".repeat(16)),
    };
    let first = item(&"1".repeat(32), "in_progress");
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let service = service.clone();
        let first = first.clone();
        tasks.spawn(async move {
            service
                .ingest_at(project.id, None, None, vec![first], now)
                .await
                .unwrap()
        });
    }
    while let Some(task) = tasks.join_next().await {
        assert_eq!(task.unwrap(), 1);
    }
    let monitors = service.list(project.id, 100, 0).await.unwrap();
    assert_eq!(monitors.len(), 1);
    let id = monitors[0].id;
    assert_eq!(service.runs(project.id, id, 100, 0).await.unwrap().len(), 1);
    assert_eq!(
        service
            .detect_due(now + Duration::seconds(59))
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        service
            .detect_due(now + Duration::minutes(1))
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        service.runs(project.id, id, 100, 0).await.unwrap()[0].status,
        "timeout"
    );
    assert_eq!(
        service.list(project.id, 100, 0).await.unwrap()[0].status,
        "unknown"
    );
    // Late completion and retried starts cannot undo a timeout.
    service
        .ingest_at(
            project.id,
            None,
            None,
            vec![item(&"1".repeat(32), "ok"), first.clone()],
            now + Duration::minutes(2),
        )
        .await
        .unwrap();
    assert_eq!(
        service.runs(project.id, id, 100, 0).await.unwrap()[0].status,
        "timeout"
    );
    let mut detectors = tokio::task::JoinSet::new();
    for _ in 0..4 {
        let service = service.clone();
        detectors.spawn(async move {
            service
                .detect_due(now + Duration::minutes(6))
                .await
                .unwrap()
        });
    }
    let mut claimed = 0;
    while let Some(result) = detectors.join_next().await {
        claimed += result.unwrap();
    }
    assert_eq!(claimed, 1);
    let monitor = service.list(project.id, 100, 0).await.unwrap().remove(0);
    assert_eq!(monitor.status, "failing");
    assert_eq!(monitor.consecutive_failures, 2);
    let alarms = crate::AlarmService::new(
        db.connection_arc(),
        Arc::new(Notifications),
        Arc::new(Queue),
    );
    service.sync_alarms(&alarms).await.unwrap();
    service.sync_alarms(&alarms).await.unwrap();
    let (native_alarms, total) = alarms
        .list_alarms(Some(project.id), crate::AlarmFilters::default(), 1, 20)
        .await
        .unwrap();
    assert_eq!(total, 1);
    assert_eq!(
        native_alarms[0].metadata.as_ref().unwrap()["latest_run"]["status"],
        "missed"
    );
    assert_eq!(
        native_alarms[0].metadata.as_ref().unwrap()["monitor_slug"],
        "synthetic-job"
    );
    let active = db
        .connection()
        .query_one(sql(
            "SELECT count(*) AS n FROM alarms WHERE project_id=$1 AND status='firing'",
            vec![project.id.into()],
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        active.try_get::<i64>("", "n").unwrap(),
        1,
        "alarm publication is idempotent"
    );
    // Manual resolution is historical, not a permanent mute. A new failed
    // run after cooldown must create a new alarm; repeated syncs reuse it.
    let old_alarm = native_alarms[0].id;
    alarms
        .resolve_alarm(old_alarm, Some(project.id))
        .await
        .unwrap();
    db.connection()
        .execute(sql(
            "UPDATE alarms SET fired_at=NOW()-INTERVAL '6 minutes',resolved_at=$2 WHERE id=$1",
            // The runs below are stamped with the test's own clock.
            vec![old_alarm.into(), (now + Duration::minutes(5)).into()],
        ))
        .await
        .unwrap();
    let failure = item(&"c".repeat(32), "error");
    service
        .ingest_at(
            project.id,
            None,
            None,
            vec![failure],
            now + Duration::minutes(6),
        )
        .await
        .unwrap();
    service.sync_alarms(&alarms).await.unwrap();
    let replacement = service.list(project.id, 100, 0).await.unwrap()[0]
        .alarm_id
        .unwrap();
    assert_ne!(replacement, old_alarm);
    service.sync_alarms(&alarms).await.unwrap();
    assert_eq!(
        service.list(project.id, 100, 0).await.unwrap()[0].alarm_id,
        Some(replacement)
    );
    let runs = service.runs(project.id, id, 100, 0).await.unwrap();
    assert_eq!(runs.len(), 3);
    assert_eq!(runs[0].status, "error");
    assert!(runs.iter().any(|run| run.status == "missed"));
    let mut other = item(&"a".repeat(32), "error");
    other.slug = "synthetic-other-job".into();
    other.config.as_mut().unwrap().failure_issue_threshold = 1;
    other.config.as_mut().unwrap().recovery_threshold = 1;
    service
        .ingest_at(
            project.id,
            None,
            None,
            vec![other.clone()],
            now + Duration::minutes(6),
        )
        .await
        .unwrap();
    service.sync_alarms(&alarms).await.unwrap();
    let active = db
        .connection()
        .query_one(sql(
            "SELECT count(*) AS n FROM alarms WHERE project_id=$1 AND status='firing'",
            vec![project.id.into()],
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        active.try_get::<i64>("", "n").unwrap(),
        2,
        "each monitor has a separate native alarm cooldown"
    );
    other.id = "b".repeat(32);
    other.status = "ok".into();
    service
        .ingest_at(
            project.id,
            None,
            None,
            vec![other],
            now + Duration::minutes(6),
        )
        .await
        .unwrap();
    service.sync_alarms(&alarms).await.unwrap();
    // Native history cannot be queried through another project.
    assert!(service
        .runs(project.id + 1, id, 100, 0)
        .await
        .unwrap()
        .is_empty());
    assert!(service
        .ingest_at(project.id, Some(i32::MAX), None, vec![first], now)
        .await
        .is_err());
    for (key, expected) in [("2", "failing"), ("3", "ok")] {
        let success = item(&key.repeat(32), "ok");
        service
            .ingest_at(
                project.id,
                None,
                None,
                vec![success.clone(), success],
                now + Duration::minutes(7),
            )
            .await
            .unwrap();
        assert_eq!(
            service.list(project.id, 100, 0).await.unwrap()[0].status,
            expected
        );
    }
    service.sync_alarms(&alarms).await.unwrap();
    let active = db
        .connection()
        .query_one(sql(
            "SELECT count(*) AS n FROM alarms WHERE project_id=$1 AND status='firing'",
            vec![project.id.into()],
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        active.try_get::<i64>("", "n").unwrap(),
        0,
        "recovery resolves the native alarm"
    );
    let mut unknown = item(&"4".repeat(32), "ok");
    unknown.slug = "synthetic-not-configured".into();
    unknown.config = None;
    let receipt = service
        .ingest_report_at(project.id, None, None, vec![unknown.clone()], now)
        .await
        .unwrap();
    assert_eq!(receipt.pending_configuration, 1);
    let unconfigured = service
        .list(project.id, 100, 0)
        .await
        .unwrap()
        .into_iter()
        .find(|m| m.slug == unknown.slug)
        .unwrap();
    assert_eq!(unconfigured.status, "unconfigured");
    assert!(unconfigured.config.is_null());
    unknown.status = "in_progress".into();
    unknown.config = Some(config.clone());
    let receipt = service
        .ingest_report_at(
            project.id,
            None,
            None,
            vec![unknown],
            now + Duration::seconds(1),
        )
        .await
        .unwrap();
    assert_eq!(receipt.pending_configuration, 0);
    let runs = service
        .runs(project.id, unconfigured.id, 100, 0)
        .await
        .unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, "ok");
    let before = service.runs(project.id, id, 100, 0).await.unwrap().len();
    // Admission fails on the second monitor; the earlier run/counter change
    // in this batch must roll back along with it.
    db.connection().execute(sql("INSERT INTO cron_monitors(project_id,slug,config,status,next_expected_at,next_check_at,last_check_in_at) SELECT $1,'synthetic-cap-'||n,'null'::jsonb,'unconfigured','9999-12-31','9999-12-31',$2 FROM generate_series(1,97) n",vec![project.id.into(),now.into()])).await.unwrap();
    let mut over_limit = item(&"5".repeat(32), "ok");
    over_limit.slug = "synthetic-over-limit".into();
    assert!(matches!(
        service
            .ingest_at(
                project.id,
                None,
                None,
                vec![item(&"5".repeat(32), "ok"), over_limit],
                now
            )
            .await,
        Err(CronMonitorError::Limit)
    ));
    assert_eq!(
        service.runs(project.id, id, 100, 0).await.unwrap().len(),
        before,
        "batch rollback must remove earlier check-ins"
    );
    db.connection()
        .execute(sql(
            "DELETE FROM cron_monitors WHERE project_id=$1 AND slug LIKE 'synthetic-cap-%'",
            vec![project.id.into()],
        ))
        .await
        .unwrap();
    // Deadline enforcement also runs during ingestion between worker ticks.
    service
        .ingest_at(
            project.id,
            None,
            None,
            vec![item(&"7".repeat(32), "in_progress")],
            now + Duration::minutes(8),
        )
        .await
        .unwrap();
    db.connection().execute(sql("INSERT INTO cron_monitor_runs(monitor_id,check_in_id,status,started_at,deadline_at) SELECT $1,lpad(to_hex(n),32,'0'),'in_progress',$2,$3 FROM generate_series(1,100) n",vec![id.into(),(now+Duration::minutes(8)).into(),(now+Duration::seconds(510)).into()])).await.unwrap();
    service
        .ingest_at(
            project.id,
            None,
            None,
            vec![item(&"7".repeat(32), "ok")],
            now + Duration::minutes(9),
        )
        .await
        .unwrap();
    assert_eq!(
        service
            .runs(project.id, id, 100, 100)
            .await
            .unwrap()
            .iter()
            .find(|run| run.check_in_id == "7".repeat(32))
            .unwrap()
            .status,
        "timeout"
    );

    let mut backlog = item(&"a".repeat(32), "ok");
    backlog.slug = "synthetic-backlog".into();
    backlog.config = None;
    service
        .ingest_at(project.id, None, None, vec![backlog.clone()], now)
        .await
        .unwrap();
    let backlog_id = service
        .list(project.id, 100, 0)
        .await
        .unwrap()
        .into_iter()
        .find(|m| m.slug == backlog.slug)
        .unwrap()
        .id;
    db.connection().execute(sql("INSERT INTO cron_monitor_runs(monitor_id,check_in_id,status,started_at) SELECT $1,lpad(to_hex(n),32,'0'),'in_progress',$2 FROM generate_series(1,101) n",vec![backlog_id.into(),now.into()])).await.unwrap();
    backlog.id = "b".repeat(32);
    backlog.status = "in_progress".into();
    service
        .ingest_at(project.id, None, None, vec![backlog.clone()], now)
        .await
        .unwrap();
    backlog.status = "ok".into();
    backlog.config = Some(config.clone());
    service
        .ingest_at(
            project.id,
            None,
            None,
            vec![backlog],
            now + Duration::minutes(2),
        )
        .await
        .unwrap();
    assert_eq!(
        service.runs(project.id, backlog_id, 1, 0).await.unwrap()[0].status,
        "timeout",
        "a completion beyond the initialization page still enforces its runtime"
    );
    // A terminal arriving before its start also stays terminal.
    service
        .ingest_at(
            project.id,
            None,
            None,
            vec![
                item(&"6".repeat(32), "error"),
                item(&"6".repeat(32), "in_progress"),
            ],
            now,
        )
        .await
        .unwrap();
    assert_eq!(
        service.runs(project.id, id, 100, 0).await.unwrap()[0].status,
        "error"
    );
}
