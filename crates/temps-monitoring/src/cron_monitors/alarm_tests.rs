// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The alarm of a failing monitor: its severity, and what raises, changes and
//! closes it.

use super::tests::Queue;
use super::*;
use sea_orm::{ActiveModelTrait, MockDatabase, MockExecResult, Set};
use std::collections::BTreeMap;
use std::sync::Mutex;
use temps_core::notifications::{
    EmailMessage, NotificationData, NotificationError, NotificationService,
};
use temps_entities::alarms::Model as Alarm;

/// Records every notification sent.
#[derive(Default)]
struct Recorded(Mutex<Vec<NotificationData>>);
impl Recorded {
    /// Each notification's title and severity.
    fn all(&self) -> Vec<(String, Option<String>)> {
        let sent = self.0.lock().unwrap();
        sent.iter()
            .map(|sent| (sent.title.clone(), sent.severity.clone()))
            .collect()
    }
    /// Pages and recoveries sent.
    fn counts(&self) -> (usize, usize) {
        let sent = self.all();
        let recovered = |(title, _): &&(String, _)| title.starts_with("Resolved: ");
        let recoveries = sent.iter().filter(recovered).count();
        (sent.len() - recoveries, recoveries)
    }
}
#[async_trait::async_trait]
impl NotificationService for Recorded {
    async fn send_notification(&self, sent: NotificationData) -> Result<(), NotificationError> {
        self.0.lock().unwrap().push(sent);
        Ok(())
    }
    async fn send_email(&self, _: EmailMessage) -> Result<(), NotificationError> {
        Ok(())
    }
    async fn is_configured(&self) -> Result<bool, NotificationError> {
        Ok(true)
    }
}

type Row = BTreeMap<&'static str, sea_orm::Value>;
fn row(column: &'static str, value: impl Into<sea_orm::Value>) -> Vec<Row> {
    vec![Row::from([(column, value.into())])]
}
fn none() -> Vec<Row> {
    Vec::new()
}
/// Pending monitor 4 of project 9, configured as critical and linked to
/// alarm `linked`, which is `open` or resolved.
fn pending(status: &str, enabled: bool, linked: Option<i32>, open: bool) -> Vec<Row> {
    let now = Utc::now();
    vec![Row::from([
        ("id", 4.into()),
        ("project_id", 9.into()),
        ("environment_id", None::<i32>.into()),
        ("slug", "synthetic-sweep".into()),
        (
            "config",
            serde_json::json!({"recovery_threshold": 1}).into(),
        ),
        ("alarm_severity", "critical".into()),
        ("status", status.into()),
        ("consecutive_failures", 1.into()),
        ("consecutive_successes", 0.into()),
        ("next_expected_at", now.into()),
        ("next_check_at", now.into()),
        ("last_check_in_at", None::<DateTime<Utc>>.into()),
        ("enabled", enabled.into()),
        ("managed_config", false.into()),
        ("alarm_id", linked.into()),
        ("active_alarm_id", linked.filter(|_| open).into()),
        ("pending_alarm_severity", None::<String>.into()),
        ("scope_live", true.into()),
        ("alarm_resolved", (linked.is_some() && !open).into()),
    ])]
}
/// What recording a run returns: the status it leaves the monitor in, and
/// whether no severity waits for the sweep.
fn recorded(status: &str, nothing_waiting: bool) -> Vec<Row> {
    with(row("status", status), "nothing_waiting", nothing_waiting)
}
/// `rows` with `column` set to `value`.
fn with(mut rows: Vec<Row>, column: &'static str, value: impl Into<sea_orm::Value>) -> Vec<Row> {
    rows[0].insert(column, value.into());
    rows
}
fn alarm(id: i32, severity: &str, status: &str) -> Alarm {
    Alarm {
        id,
        project_id: Some(9),
        environment_id: None,
        deployment_id: None,
        container_id: None,
        service_id: None,
        alarm_type: "cron_job_failed".into(),
        severity: severity.into(),
        status: status.into(),
        title: "Cron monitor synthetic-sweep is failing".into(),
        message: None,
        metadata: None,
        fired_at: Utc::now(),
        acknowledged_at: None,
        acknowledged_by: None,
        resolved_at: None,
        silenced_until: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}
fn mock() -> MockDatabase {
    MockDatabase::new(DatabaseBackend::Postgres)
}

/// What one sweep did.
struct Swept {
    /// What it sent itself: nothing, since it holds locks.
    sent: Vec<(String, Option<String>)>,
    /// The alarms it raised or resolved, each in one statement with the
    /// notification it owes.
    alarms: Vec<String>,
    /// How many reads it made of the monitors and their runs.
    reads: usize,
    /// The alarm link and pending flag it left on the monitor.
    left: String,
}
/// Run one sweep, whose reads and writes come from `database`.
async fn sweep(database: MockDatabase) -> Swept {
    let updated = MockExecResult {
        last_insert_id: 0,
        rows_affected: 1,
    };
    let database = Arc::new(database.append_exec_results([updated]).into_connection());
    let sent = Arc::new(Recorded::default());
    let service = CronMonitorService::new(database.clone());
    let alarm_service = crate::AlarmService::new(database.clone(), sent.clone(), Arc::new(Queue));
    service.sync_alarms(&alarm_service).await.unwrap();
    drop((service, alarm_service));
    let statements: Vec<String> = Arc::try_unwrap(database)
        .expect("the services released their handles")
        .into_transaction_log()
        .iter()
        .flat_map(|transaction| transaction.statements())
        .map(|statement| format!("{} {:?}", statement.sql, statement.values))
        .collect();
    let starting = |with: &str| {
        let found = statements.iter().filter(|sql| sql.starts_with(with));
        found.cloned().collect::<Vec<_>>()
    };
    Swept {
        sent: sent.all(),
        alarms: starting("WITH changed AS ("),
        reads: starting("SELECT")
            .iter()
            .filter(|sql| !sql.contains("FROM \"alarms\""))
            .count(),
        left: starting("UPDATE cron_monitors").remove(0),
    }
}
/// Assert that the sweep raised one alarm at `severity` and owes its page.
fn assert_raised(swept: &Swept, severity: &str) {
    assert!(swept.sent.is_empty(), "{:?}", swept.sent);
    let [alarm] = swept.alarms.as_slice() else {
        panic!("one alarm: {:?}", swept.alarms);
    };
    assert!(
        alarm.starts_with("WITH changed AS (INSERT INTO \"alarms\""),
        "{alarm}"
    );
    assert!(alarm.contains(&format!("\"{severity}\"")), "{alarm}");
    assert!(alarm.contains("INSERT INTO alarm_notifications"), "{alarm}");
    assert!(alarm.contains("String(Some(\"fired\"))"), "{alarm}");
}

#[tokio::test]
async fn a_failing_monitor_fires_and_pages_at_its_severity() {
    // No lost link, no run and no cooldown.
    let database = mock()
        .append_query_results([pending("failing", true, None, false), none(), none()])
        .append_query_results([row("num_items", 0_i64)])
        .append_query_results([[alarm(7, "critical", "firing")]]);
    let swept = sweep(database).await;
    assert_raised(&swept, "critical");
    assert_eq!(swept.reads, 3, "the batch, a lost link and the latest run");
    assert!(
        swept.left.contains("Int(Some(7)), Bool(Some(false))"),
        "{}",
        swept.left
    );
}
/// A failure raises its alarm at the severity it was recorded at, not at one
/// configured since; one this server cannot read falls back to the
/// configured severity. The sweep clears what it recorded once nothing is
/// left to raise.
#[tokio::test]
async fn a_failure_is_raised_at_the_severity_it_was_recorded_at() {
    for (recorded, raised) in [
        ("info", "info"),
        ("warning", "warning"),
        ("unheard-of", "critical"),
    ] {
        let database = mock()
            .append_query_results([
                with(
                    pending("failing", true, None, false),
                    "pending_alarm_severity",
                    recorded,
                ),
                none(),
                none(),
            ])
            .append_query_results([row("num_items", 0_i64)])
            .append_query_results([[alarm(7, raised, "firing")]]);
        let swept = sweep(database).await;
        assert_raised(&swept, raised);
        assert!(
            swept.left.contains(
                "pending_alarm_severity=CASE WHEN $3 THEN pending_alarm_severity END WHERE"
            ),
            "{}",
            swept.left
        );
    }
}
/// A recorded failure keeps the severity it failed at for the sweep: set
/// when the run leaves the monitor failing, kept when one is already waiting,
/// and cleared by a recovery. (End to
/// end: `a_failure_is_raised_at_the_severity_it_failed_at` and
/// `a_resolution_settles_the_severity_waiting_with_it`.)
#[tokio::test]
async fn a_failure_records_the_severity_it_failed_at() {
    let db = mock()
        .append_query_results([recorded("failing", false)])
        .into_connection();
    let config: MonitorConfig = serde_json::from_value(serde_json::json!({
        "schedule": {"type": "interval", "value": 5, "unit": "minute"},
        "severity": "critical",
    }))
    .unwrap();
    let tx = db.begin().await.unwrap();
    let mut failures = RecordedFailures::new();
    CronMonitorService::record_result(&tx, 4, false, &config, 1, &mut failures)
        .await
        .unwrap();
    assert_eq!(failures, [(4, Some(MonitorSeverity::Critical))].into());
    tx.commit().await.unwrap();
    let log = db.into_transaction_log();
    let update = log
        .iter()
        .flat_map(|transaction| transaction.statements())
        .find(|statement| statement.sql.starts_with("UPDATE cron_monitors"))
        .expect("the result was recorded");
    assert!(
        update.sql.contains("pending_alarm_severity=CASE WHEN NOT $2 AND (status='failing' OR consecutive_failures+$5 >= $3) THEN COALESCE(pending_alarm_severity,$6) WHEN $2 AND consecutive_successes+1 >= $4 THEN NULL ELSE pending_alarm_severity END"),
        "{}",
        update.sql
    );
    let values = format!("{:?}", update.values);
    assert!(
        values.ends_with("String(Some(\"critical\"))]))"),
        "{values}"
    );
}
/// The severity a transaction's failures are raised at is that of the first
/// one that left the monitor failing since it last recovered: neither a
/// failure below the threshold nor one a recovery settled decides it, and a
/// success short of a recovery changes nothing. A disabled monitor records
/// no severity. (End to end:
/// `a_failure_after_a_recovery_in_the_batch_is_raised_at_its_own_severity`.)
#[tokio::test]
async fn the_first_failure_since_a_recovery_decides_the_severity() {
    let config = |severity: &str| -> MonitorConfig {
        serde_json::from_value(serde_json::json!({
            "schedule": {"type": "interval", "value": 5, "unit": "minute"},
            "severity": severity,
        }))
        .unwrap()
    };
    // Each run of monitor 4: whether it succeeded, the severity configured,
    // what the monitor is left as, and what the transaction then holds.
    let runs = [
        (false, "info", recorded("unknown", true), None),
        (
            false,
            "warning",
            recorded("failing", false),
            Some("warning"),
        ),
        (
            false,
            "critical",
            recorded("failing", false),
            Some("warning"),
        ),
        (
            true,
            "critical",
            recorded("failing", false),
            Some("warning"),
        ),
        (true, "critical", recorded("ok", true), None),
        (
            false,
            "critical",
            recorded("failing", false),
            Some("critical"),
        ),
        (false, "info", recorded("failing", false), Some("critical")),
    ];
    let db = mock()
        .append_query_results(runs.iter().map(|run| run.2.clone()))
        .append_query_results([none()])
        .into_connection();
    let tx = db.begin().await.unwrap();
    let mut failures = RecordedFailures::new();
    for (ok, severity, _, held) in &runs {
        CronMonitorService::record_result(&tx, 4, *ok, &config(severity), 1, &mut failures)
            .await
            .unwrap();
        let held: Option<MonitorSeverity> =
            held.map(|held| serde_json::from_value(held.into()).unwrap());
        assert_eq!(failures, [(4, held)].into(), "after {ok} at {severity}");
    }
    CronMonitorService::record_result(&tx, 5, false, &config("critical"), 1, &mut failures)
        .await
        .unwrap();
    assert_eq!(failures.get(&5), Some(&None), "a disabled monitor");
}
/// A monitor whose alarm is open neither pages again nor changes that alarm,
/// whatever severity it is configured with by now.
#[tokio::test]
async fn an_open_alarm_is_left_as_it_was_paged() {
    let monitors = mock().append_query_results([pending("failing", true, Some(7), true)]);
    let swept = sweep(monitors).await;
    assert!(swept.sent.is_empty(), "{:?}", swept.sent);
    assert!(swept.alarms.is_empty(), "{:?}", swept.alarms);
    assert!(
        swept.left.contains("Int(Some(7)), Bool(Some(false))"),
        "{}",
        swept.left
    );
}
/// A monitor whose project or environment was deleted after its last
/// check-in raises nothing.
#[tokio::test]
async fn a_monitor_of_a_deleted_scope_raises_no_alarm() {
    let monitors = mock().append_query_results([
        with(pending("failing", true, None, false), "scope_live", false),
        none(),
    ]);
    let swept = sweep(monitors).await;
    assert!(swept.sent.is_empty() && swept.alarms.is_empty());
    assert!(
        swept.left.contains("Int(None), Bool(Some(false))"),
        "{}",
        swept.left
    );
}
/// A failure an operator resolved raises nothing until the job fails again,
/// even when its monitor is pending for another reason.
#[tokio::test]
async fn a_failure_resolved_by_hand_is_not_raised_again() {
    // Its linked alarm is resolved, and it has no other.
    let monitors = mock().append_query_results([pending("failing", true, Some(7), false), none()]);
    let swept = sweep(monitors).await;
    assert!(swept.sent.is_empty() && swept.alarms.is_empty());
    assert!(
        swept.left.contains("Int(Some(7)), Bool(Some(false))"),
        "{}",
        swept.left
    );
}
/// A paused monitor's alarm is closed and unlinked in the same sweep.
#[tokio::test]
async fn a_paused_monitors_alarm_is_closed_and_unlinked() {
    let database = mock()
        .append_query_results([pending("failing", false, Some(7), true)])
        .append_query_results([
            [alarm(7, "critical", "firing")],
            [alarm(7, "critical", "resolved")],
        ]);
    let swept = sweep(database).await;
    assert!(swept.sent.is_empty(), "{:?}", swept.sent);
    let [resolution] = swept.alarms.as_slice() else {
        panic!("one resolution: {:?}", swept.alarms);
    };
    assert!(
        resolution.contains("String(Some(\"resolved\"))"),
        "{resolution}"
    );
    assert!(
        swept.left.contains("Int(None), Bool(Some(false))"),
        "{}",
        swept.left
    );
}

/// A monitor service and its alarms on a real database, with an environment.
/// The cooldown is off, so nothing but the behaviour under test keeps a
/// second alarm from firing.
struct Real {
    _db: temps_test_utils::TestDatabase,
    db: Arc<DatabaseConnection>,
    project: i32,
    environment: i32,
    service: CronMonitorService,
    alarms: crate::AlarmService,
    sent: Arc<Recorded>,
}
impl Real {
    /// `None` when no container runtime is available.
    async fn new(name: &str) -> Option<Self> {
        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(e) if temps_test_utils::is_container_runtime_unavailable(&e.to_string()) => {
                eprintln!("Cron DB integration unavailable: {e}");
                return None;
            }
            Err(e) => panic!("Cron DB setup failed: {e}"),
        };
        let db = database.connection_arc();
        let project = temps_entities::projects::ActiveModel {
            name: Set(name.into()),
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
        .insert(db.as_ref())
        .await
        .unwrap()
        .id;
        let environment = temps_entities::environments::ActiveModel {
            project_id: Set(project),
            name: Set("synthetic".into()),
            slug: Set("synthetic".into()),
            host: Set("synthetic.example.com".into()),
            subdomain: Set("synthetic.example.com".into()),
            upstreams: Set(Default::default()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap()
        .id;
        let sent = Arc::new(Recorded::default());
        Some(Self {
            service: CronMonitorService::new(db.clone()),
            alarms: crate::AlarmService::new(db.clone(), sent.clone(), Arc::new(Queue))
                .with_cooldown(Duration::zero()),
            _db: database,
            db,
            project,
            environment,
            sent,
        })
    }
    /// A check-in whose SDK configures a five-minute interval at `severity`.
    async fn check_in(&self, slug: &str, id: char, status: &str, severity: Option<&str>) {
        self.check_in_at(slug, id, status, severity, epoch()).await;
    }
    async fn check_in_at(
        &self,
        slug: &str,
        id: char,
        status: &str,
        severity: Option<&str>,
        at: DateTime<Utc>,
    ) {
        self.check_in_batch(slug, &[(id, status, severity)], at)
            .await;
    }
    /// Check-ins `(id, status, severity)` that arrive in one request, so
    /// they are recorded in one transaction.
    async fn check_in_batch(
        &self,
        slug: &str,
        batch: &[(char, &str, Option<&str>)],
        at: DateTime<Utc>,
    ) {
        let check_in = |(id, status, severity): &(char, &str, Option<&str>)| {
            let mut config = serde_json::json!({
                "schedule": {"type": "interval", "value": 5, "unit": "minute"}
            });
            if let Some(severity) = severity {
                config["severity"] = (*severity).into();
            }
            MonitorCheckIn {
                id: id.to_string().repeat(32),
                slug: slug.into(),
                status: (*status).into(),
                duration: None,
                config: Some(serde_json::from_value(config).unwrap()),
                release: None,
                environment: None,
                trace_id: None,
                span_id: None,
            }
        };
        self.service
            .ingest_at(
                self.project,
                Some(self.environment),
                None,
                batch.iter().map(check_in).collect(),
                at,
            )
            .await
            .unwrap();
    }
    /// Sweep, and deliver what it owes as the worker does.
    async fn sync(&self) {
        self.service.sync_alarms(&self.alarms).await.unwrap();
        self.alarms.deliver_due().await.unwrap();
    }
    async fn monitor(&self, slug: &str) -> CronMonitor {
        self.service
            .list(self.project, 100, 0)
            .await
            .unwrap()
            .into_iter()
            .find(|monitor| monitor.slug == slug)
            .unwrap()
    }
    /// Every alarm of the project, newest first.
    async fn alarms(&self) -> Vec<Alarm> {
        self.alarms
            .list_alarms(Some(self.project), crate::AlarmFilters::default(), 1, 100)
            .await
            .unwrap()
            .0
    }
    async fn alarm_of(&self, slug: &str) -> Alarm {
        self.alarms()
            .await
            .into_iter()
            .find(|alarm| alarm.metadata.as_ref().unwrap()["monitor_slug"] == slug)
            .unwrap_or_else(|| panic!("no alarm for {slug}"))
    }
    async fn run(&self, statement: &str, id: i32) {
        self.db
            .execute(sql(statement, vec![id.into()]))
            .await
            .unwrap();
    }
    async fn edit(&self, slug: &str, input: serde_json::Value) -> CronMonitorView {
        let id = self.monitor(slug).await.id;
        self.service
            .update_monitor(self.project, id, serde_json::from_value(input).unwrap())
            .await
            .unwrap()
    }
}
fn epoch() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-10-19T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

/// A higher severity an SDK check-in brings, whether the check-in fails or
/// only starts a run, raises the open alarm, which pages once more. A lower
/// one applies from the next failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_severity_an_sdk_raises_pages_the_open_alarm_again() {
    let Some(real) = Real::new("Synthetic SDK severity").await else {
        return;
    };
    let slug = "synthetic-sdk";
    real.check_in(slug, 'a', "error", None).await;
    real.sync().await;
    let paged = real.alarm_of(slug).await;
    assert_eq!(paged.severity, "warning");
    for (id, status, severity) in [
        ('b', "in_progress", "critical"),
        ('c', "error", "critical"),
        ('d', "error", "info"),
    ] {
        real.check_in(slug, id, status, Some(severity)).await;
        real.sync().await;
        let alarms = real.alarms().await;
        assert_eq!(alarms.len(), 1, "{severity}");
        assert_eq!(
            (alarms[0].id, alarms[0].severity.as_str()),
            (paged.id, "critical")
        );
        assert_eq!(real.sent.counts(), (2, 0), "{severity}");
    }

    real.check_in(slug, 'e', "ok", Some("info")).await;
    real.sync().await;
    real.check_in(slug, 'f', "error", Some("info")).await;
    real.sync().await;
    let sent: Vec<_> = real.sent.all().into_iter().map(|sent| sent.1).collect();
    let severities =
        ["warning", "critical", "critical", "info"].map(|severity| Some(severity.into()));
    assert_eq!(sent, severities, "page, raised, all-clear, next page");
}
/// Raising only the severity of a failing monitor from the console or the API
/// keeps the monitor failing and pages its open alarm again. Lowering it
/// leaves the alarm as it is. Changing its schedule still resets it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_severity_raised_by_an_edit_pages_the_open_alarm_again() {
    let Some(real) = Real::new("Synthetic managed severity").await else {
        return;
    };
    let slug = "synthetic-managed";
    real.check_in(slug, 'a', "error", None).await;
    real.sync().await;
    let paged = real.alarms().await;
    assert_eq!(paged.len(), 1);
    for (severity, alarm, pages) in [
        ("info", "warning", 1),
        ("critical", "critical", 2),
        ("warning", "critical", 2),
    ] {
        let updated = real
            .edit(slug, serde_json::json!({"config": {"severity": severity}}))
            .await;
        assert_eq!(updated.status, "failing", "it keeps its health");
        assert_eq!(updated.consecutive_failures, 1);
        real.sync().await;
        let alarms = real.alarms().await;
        assert_eq!(alarms.len(), 1, "{severity}");
        assert_eq!(alarms[0].id, paged[0].id);
        assert_eq!(alarms[0].severity, alarm, "{severity}");
        assert_eq!(real.sent.counts(), (pages, 0), "{severity}");
    }

    let schedule = serde_json::json!({"type": "interval", "value": 10, "unit": "minute"});
    let rescheduled = real
        .edit(slug, serde_json::json!({"config": {"schedule": schedule}}))
        .await;
    assert_eq!(rescheduled.status, "unknown");
}
/// An error about one monitor leaves that one for the next sweep, and the
/// others are still raised and linked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_monitors_error_does_not_undo_the_others() {
    let Some(real) = Real::new("Synthetic isolated error").await else {
        return;
    };
    for (slug, id) in [("synthetic-broken", 'a'), ("synthetic-fine", 'b')] {
        real.check_in(slug, id, "error", None).await;
    }
    let broken = real.monitor("synthetic-broken").await.id;
    let forbid = format!(
        "ALTER TABLE alarms ADD CONSTRAINT synthetic_refusal \
         CHECK (metadata->>'cron_monitor_id' <> '{broken}')"
    );
    real.db.execute_unprepared(&forbid).await.unwrap();
    let error = real.service.sync_alarms(&real.alarms).await.unwrap_err();
    assert!(error.to_string().contains(&broken.to_string()), "{error}");
    let fine = real.monitor("synthetic-fine").await;
    assert_eq!(
        fine.alarm_id,
        Some(real.alarm_of("synthetic-fine").await.id)
    );
    assert_eq!(real.monitor("synthetic-broken").await.alarm_id, None);

    let allow = "ALTER TABLE alarms DROP CONSTRAINT synthetic_refusal";
    real.db.execute_unprepared(allow).await.unwrap();
    real.sync().await;
    assert_eq!(real.sent.counts(), (2, 0), "each paged once");
}
/// A severity changed between a failure and the sweep that raises its alarm,
/// by an SDK check-in or an edit, applies from the next failure: the alarm
/// is raised at the severity the job failed at.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failure_is_raised_at_the_severity_it_failed_at() {
    let Some(real) = Real::new("Synthetic recorded severity").await else {
        return;
    };
    let sdk = "synthetic-recorded-sdk";
    real.check_in(sdk, 'a', "error", Some("critical")).await;
    real.check_in(sdk, 'b', "in_progress", Some("info")).await;
    real.sync().await;
    assert_eq!(real.alarm_of(sdk).await.severity, "critical");
    real.check_in(sdk, 'c', "ok", Some("info")).await;
    real.sync().await;
    real.check_in(sdk, 'd', "error", Some("info")).await;
    real.sync().await;
    let severities: Vec<_> = real.sent.all().into_iter().map(|sent| sent.1).collect();
    let expected = ["critical", "critical", "info"].map(|severity| Some(severity.into()));
    assert_eq!(severities, expected, "page, its all-clear, next page");

    let managed = "synthetic-recorded-managed";
    real.check_in(managed, 'e', "error", Some("critical")).await;
    let edited = real
        .edit(managed, serde_json::json!({"config": {"severity": "info"}}))
        .await;
    assert_eq!(edited.status, "failing");
    real.sync().await;
    assert_eq!(real.alarm_of(managed).await.severity, "critical");
    real.check_in(managed, 'f', "ok", Some("info")).await;
    real.sync().await;
    real.check_in(managed, 'g', "error", Some("info")).await;
    real.sync().await;
    let alarms = real.alarms().await;
    let managed_alarms: Vec<_> = alarms
        .iter()
        .filter(|alarm| alarm.metadata.as_ref().unwrap()["monitor_slug"] == managed)
        .map(|alarm| (alarm.severity.as_str(), alarm.status.as_str()))
        .collect();
    assert_eq!(
        managed_alarms,
        [("info", "firing"), ("critical", "resolved")]
    );
    let left: Option<String> = real
        .db
        .query_one(sql(
            "SELECT pending_alarm_severity FROM cron_monitors WHERE id=$1",
            vec![real.monitor(managed).await.id.into()],
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "pending_alarm_severity")
        .unwrap();
    assert_eq!(left, None, "the sweep clears what it raised");
}
/// Failures recorded before a sweep, with nothing resolved in between, raise
/// one alarm at the severity of the first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_failure_waiting_decides_the_severity() {
    let Some(real) = Real::new("Synthetic first severity").await else {
        return;
    };
    let slug = "synthetic-first";
    real.check_in(slug, 'a', "error", Some("critical")).await;
    real.check_in(slug, 'b', "error", Some("info")).await;
    real.sync().await;
    let alarms = real.alarms().await;
    assert_eq!(alarms.len(), 1);
    assert_eq!(alarms[0].severity, "critical");
}
/// Of several failures recorded before a sweep the first decides the severity,
/// unless the alarm they followed was resolved in between: that settled the
/// earlier ones, so the next failure is raised at its own. The same holds
/// for a monitor still failing below its threshold.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resolution_settles_the_severity_waiting_with_it() {
    let Some(real) = Real::new("Synthetic settled severity").await else {
        return;
    };
    let severity = |severity: &str| serde_json::json!({"config": {"severity": severity}});
    for (slug, ids, threshold) in [
        ("synthetic-settled", ['a', 'b', 'c', 'd'], "1"),
        ("synthetic-settled-below", ['e', 'f', 'g', 'h'], "9"),
    ] {
        real.check_in(slug, ids[0], "error", None).await;
        real.sync().await;
        let first = real.alarm_of(slug).await;
        assert_eq!(first.severity, "warning");
        // Edited, so the check-ins below no longer configure the monitor.
        real.edit(slug, severity("warning")).await;
        let monitor = real.monitor(slug).await.id;
        real.run(
            &format!("UPDATE cron_monitors SET consecutive_failures=0,config=jsonb_set(config,'{{failure_issue_threshold}}','{threshold}') WHERE id=$1"),
            monitor,
        )
        .await;

        // This failure waits at `warning`; the resolution settles it.
        real.check_in(slug, ids[1], "error", None).await;
        real.alarms
            .resolve_alarm(first.id, Some(real.project))
            .await
            .unwrap();
        real.edit(slug, severity("critical")).await;
        real.check_in(slug, ids[2], "error", None).await;
        // No resolution before this one, so the failure above still decides.
        real.edit(slug, severity("info")).await;
        real.check_in(slug, ids[3], "error", None).await;
        assert_eq!(real.monitor(slug).await.status, "failing", "{slug}");
        real.sync().await;
        let raised = real.alarm_of(slug).await;
        assert_ne!(raised.id, first.id, "{slug}");
        assert_eq!(raised.severity, "critical", "{slug}");
    }
}
/// One request can carry a failure, the recovery from it and a new failure.
/// When the alarm those follow was resolved, the new failure is raised at its
/// own severity: the recovery settled the one before it. Without a recovery
/// in between, the first failure of the request still decides.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failure_after_a_recovery_in_the_batch_is_raised_at_its_own_severity() {
    let Some(real) = Real::new("Synthetic batch severity").await else {
        return;
    };
    for (slug, between, expected) in [
        ("synthetic-batch-recovered", "ok", "critical"),
        ("synthetic-batch-failing", "error", "warning"),
    ] {
        real.check_in(slug, 'a', "error", Some("info")).await;
        real.sync().await;
        let first = real.alarm_of(slug).await;
        assert_eq!(first.severity, "info", "{slug}");
        real.alarms
            .resolve_alarm(first.id, Some(real.project))
            .await
            .unwrap();

        real.check_in_batch(
            slug,
            &[
                ('b', "error", Some("warning")),
                ('c', between, Some("warning")),
                ('d', "error", Some("critical")),
            ],
            epoch(),
        )
        .await;
        let monitor = real.monitor(slug).await;
        assert_eq!(monitor.status, "failing", "{slug}");
        assert_eq!(monitor.alarm_id, None, "{slug}: the resolved alarm");
        real.sync().await;
        let raised = real.alarm_of(slug).await;
        assert_ne!(raised.id, first.id, "{slug}");
        assert_eq!(raised.severity, expected, "{slug}");
    }
}
/// A monitor whose environment is deleted between its failure and the sweep
/// raises no alarm, until it fails again after a restoration.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deleted_environment_raises_no_alarm() {
    let Some(real) = Real::new("Synthetic deleted scope").await else {
        return;
    };
    let slug = "synthetic-scope";
    real.check_in(slug, 'a', "error", None).await;
    real.run(
        "UPDATE environments SET deleted_at=now() WHERE id=$1",
        real.environment,
    )
    .await;
    real.sync().await;
    assert!(real.alarms().await.is_empty());
    real.run(
        "UPDATE environments SET deleted_at=NULL WHERE id=$1",
        real.environment,
    )
    .await;
    real.sync().await;
    assert!(real.alarms().await.is_empty(), "nothing is left pending");
    real.check_in(slug, 'b', "error", None).await;
    real.sync().await;
    assert_eq!(real.alarms().await.len(), 1);
    assert_eq!(real.sent.counts(), (1, 0));
}
/// The sweep that closes a paused monitor's alarm also unlinks it, so the
/// next failure after a resume raises its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pausing_closes_and_unlinks_the_alarm_in_one_sweep() {
    let Some(real) = Real::new("Synthetic pause").await else {
        return;
    };
    let slug = "synthetic-pause";
    real.check_in(slug, 'a', "error", None).await;
    real.sync().await;
    real.edit(slug, serde_json::json!({"enabled": false})).await;
    real.sync().await;
    assert_eq!(real.monitor(slug).await.alarm_id, None);
    assert_eq!(real.alarms().await[0].status, "resolved");

    real.edit(slug, serde_json::json!({"enabled": true})).await;
    real.check_in(slug, 'b', "error", None).await;
    real.sync().await;
    assert_eq!(real.sent.counts(), (2, 1), "the new failure still pages");
    let alarms = real.alarms().await;
    assert_eq!(alarms.len(), 2);
    let open = alarms.iter().find(|alarm| alarm.status == "firing");
    assert_eq!(
        real.monitor(slug).await.alarm_id,
        Some(open.expect("an open alarm").id)
    );
}
/// A run that failed before an operator resolved the open alarm, but was
/// recorded after, raises a new alarm: the operator could not have seen it.
/// One recorded before the resolution is settled by it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failure_recorded_after_a_manual_resolution_is_raised() {
    let Some(real) = Real::new("Synthetic late failure").await else {
        return;
    };
    let slug = "synthetic-late";
    real.check_in(slug, 'a', "error", None).await;
    real.sync().await;
    // The second failure arrives, waits for its locks, and is recorded once
    // the alarm is resolved: its times are older than the resolution.
    let arrived = Utc::now();
    let resolve = |alarm: i32| real.alarms.resolve_alarm(alarm, Some(real.project));
    resolve(real.monitor(slug).await.alarm_id.unwrap())
        .await
        .unwrap();
    assert!(real.alarms().await[0].resolved_at.unwrap() > arrived);
    real.check_in_at(slug, 'b', "error", None, arrived).await;
    real.sync().await;
    assert_eq!(real.alarms().await.len(), 2, "the late failure raises one");
    assert_eq!(real.sent.counts(), (2, 1));

    // A failure recorded while the alarm is open, which is then resolved.
    real.check_in(slug, 'c', "error", None).await;
    resolve(real.monitor(slug).await.alarm_id.unwrap())
        .await
        .unwrap();
    real.sync().await;
    assert_eq!(real.alarms().await.len(), 2, "that failure was resolved");
}
/// Editing a monitor whose alarm an operator resolved raises no alarm for the
/// failure they resolved, even when the monitor is due for a sweep for
/// another reason. The next failure does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_does_not_reopen_an_alarm_resolved_by_hand() {
    let Some(real) = Real::new("Synthetic manual resolve").await else {
        return;
    };
    let severity = |severity: &str| serde_json::json!({"config": {"severity": severity}});
    let resolve = |slug: &'static str| {
        let real = &real;
        async move {
            let alarm = real.monitor(slug).await.alarm_id.unwrap();
            real.alarms
                .resolve_alarm(alarm, Some(real.project))
                .await
                .unwrap();
        }
    };
    let slug = "synthetic-resolved";
    real.check_in(slug, 'a', "error", Some("critical")).await;
    real.sync().await;
    resolve(slug).await;
    for edit in ["warning", "info", "critical"] {
        real.edit(slug, severity(edit)).await;
        real.sync().await;
        assert_eq!(real.alarms().await.len(), 1, "{edit}");
    }
    real.edit(slug, severity("info")).await;

    // A later run fails: a new alarm. Resolved, and then swept again.
    let later = Utc::now() + Duration::minutes(1);
    real.check_in_at(slug, 'b', "error", None, later).await;
    real.sync().await;
    assert_eq!(real.alarms().await.len(), 2, "a new failure raises one");
    resolve(slug).await;
    real.run(
        "UPDATE cron_monitors SET alarm_pending=true WHERE project_id=$1",
        real.project,
    )
    .await;
    real.run(
        "UPDATE alarms SET resolved_at=now()+INTERVAL '2 minutes' WHERE project_id=$1",
        real.project,
    )
    .await;
    real.sync().await;
    assert_eq!(real.alarms().await.len(), 2, "that failure was resolved");

    // The same for a severity an SDK check-in changes as a run starts.
    let slug = "synthetic-resolved-sdk";
    real.check_in(slug, 'c', "error", Some("critical")).await;
    real.sync().await;
    assert_eq!(real.alarms().await.len(), 3);
    resolve(slug).await;
    real.check_in(slug, 'd', "in_progress", Some("info")).await;
    real.sync().await;
    assert_eq!(real.alarms().await.len(), 3, "the SDK's edit raises none");
}

/// A monitor configured in Temps, with `severity` and an open alarm.
async fn with_open_alarm(real: &Real, slug: &str, severity: &str, id: char) -> (i32, Alarm) {
    real.check_in(slug, id, "error", Some(severity)).await;
    real.sync().await;
    // Edited, so check-ins no longer configure the monitor.
    real.edit(slug, serde_json::json!({"config": {"severity": severity}}))
        .await;
    (real.monitor(slug).await.id, real.alarm_of(slug).await)
}
/// Wait until a session waits for a lock that `session` holds.
async fn wait_for_a_session_behind(real: &Real, session: i32) {
    for _ in 0..400 {
        let waiting = real
            .db
            .query_one(sql(
                "SELECT 1 AS waiting FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)) LIMIT 1",
                vec![session.into()],
            ))
            .await
            .unwrap();
        if waiting.is_some() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("nothing waited for session {session}");
}
async fn session_of(tx: &DatabaseTransaction) -> i32 {
    tx.query_one(sql("SELECT pg_backend_pid() AS pid", vec![]))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "pid")
        .unwrap()
}
/// An alarm resolved while a batch of check-ins has recorded its monitor's
/// next failure, but not committed it, does not settle that failure: nobody
/// could see it. It raises a new alarm, at its own severity.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resolution_never_settles_a_failure_still_being_ingested() {
    let Some(real) = Real::new("Synthetic unseen failure").await else {
        return;
    };
    let (first, second) = ("synthetic-unseen", "synthetic-unseen-second");
    let (_, paged) = with_open_alarm(&real, first, "warning", 'a').await;
    let (blocked_on, untouched) = with_open_alarm(&real, second, "warning", 'b').await;
    // This one waits for the sweep at `warning`; the resolution settles it.
    real.check_in(first, 'c', "error", None).await;
    real.edit(
        first,
        serde_json::json!({"config": {"severity": "critical"}}),
    )
    .await;

    // The batch records the first monitor's failure, then waits here.
    let holder = real.db.begin().await.unwrap();
    holder
        .execute(sql(
            "SELECT 1 FROM cron_monitors WHERE id=$1 FOR UPDATE",
            vec![blocked_on.into()],
        ))
        .await
        .unwrap();
    let failed = |slug: &str, id: char| MonitorCheckIn {
        id: id.to_string().repeat(32),
        slug: slug.into(),
        status: "error".into(),
        duration: None,
        config: None,
        release: None,
        environment: None,
        trace_id: None,
        span_id: None,
    };
    let batch = real.service.ingest_at(
        real.project,
        Some(real.environment),
        None,
        vec![failed(first, 'd'), failed(second, 'e')],
        epoch(),
    );
    let resolution = async {
        wait_for_a_session_behind(&real, session_of(&holder).await).await;
        real.alarms
            .resolve_alarm(paged.id, Some(real.project))
            .await
            .unwrap();
        holder.commit().await.unwrap();
    };
    let (ingested, ()) = tokio::join!(batch, resolution);
    assert_eq!(ingested.unwrap(), 2);
    real.sync().await;

    let raised = real.alarm_of(first).await;
    assert_ne!(raised.id, paged.id, "the unseen failure raises its own");
    assert_eq!(
        (raised.status.as_str(), raised.severity.as_str()),
        ("firing", "critical")
    );
    assert_eq!(
        real.monitor(second).await.alarm_id,
        Some(untouched.id),
        "an alarm nobody resolved keeps its monitor"
    );
    assert_eq!(real.alarms().await.len(), 3);
}
/// Once a failure is about to be committed, a resolution waits for it: the
/// operator's alarm then covers a failure anyone can see, and settles it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resolution_waits_for_the_failure_it_settles() {
    let Some(real) = Real::new("Synthetic seen failure").await else {
        return;
    };
    let slug = "synthetic-seen";
    let (id, paged) = with_open_alarm(&real, slug, "warning", 'a').await;
    let config = real.monitor(slug).await.stored_config().unwrap().unwrap();

    let tx = real.db.begin().await.unwrap();
    let mut failures = RecordedFailures::new();
    CronMonitorService::record_result(&tx, id, false, &config, 1, &mut failures)
        .await
        .unwrap();
    CronMonitorService::unlink_resolved_alarms(&tx, &failures)
        .await
        .unwrap();
    let resolution = real.alarms.resolve_alarm(paged.id, Some(real.project));
    let commit = async {
        wait_for_a_session_behind(&real, session_of(&tx).await).await;
        assert_eq!(real.alarm_of(slug).await.status, "firing");
        tx.commit().await.unwrap();
    };
    let (resolved, ()) = tokio::join!(resolution, commit);
    resolved.unwrap();
    assert_eq!(real.monitor(slug).await.consecutive_failures, 2);
    real.sync().await;
    assert_eq!(real.alarms().await.len(), 1, "that failure was resolved");
    assert_eq!(real.sent.counts(), (1, 1));
}
/// A failure that arrives before the check-in configuring its monitor is
/// raised at the severity that check-in configures, not at a later one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failure_before_the_configuration_keeps_the_severity_it_brings() {
    let Some(real) = Real::new("Synthetic late start").await else {
        return;
    };
    let slug = "synthetic-late-start";
    let completion = MonitorCheckIn {
        id: "a".repeat(32),
        slug: slug.into(),
        status: "error".into(),
        duration: None,
        config: None,
        release: None,
        environment: None,
        trace_id: None,
        span_id: None,
    };
    real.service
        .ingest_at(
            real.project,
            Some(real.environment),
            None,
            vec![completion],
            epoch(),
        )
        .await
        .unwrap();
    real.check_in(slug, 'a', "in_progress", Some("critical"))
        .await;
    assert_eq!(real.monitor(slug).await.status, "failing");
    real.edit(slug, serde_json::json!({"config": {"severity": "info"}}))
        .await;
    real.sync().await;
    assert_eq!(real.alarm_of(slug).await.severity, "critical");
}
/// The previous release reads a monitor's configuration refusing fields it
/// does not know, and one it cannot read rejects the monitor's check-ins and
/// breaks its project's list. Whatever set the severity, it is not in there,
/// and the monitor still raises at it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_previous_release_reads_every_configuration() {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code, reason = "only what it accepts matters")]
    struct PreviousConfig {
        schedule: MonitorSchedule,
        timezone: String,
        checkin_margin: u32,
        max_runtime: u32,
        failure_issue_threshold: u32,
        recovery_threshold: u32,
    }
    let Some(real) = Real::new("Synthetic rollback").await else {
        return;
    };
    let schedule = serde_json::json!({"type": "interval", "value": 5, "unit": "minute"});
    let created = |slug: &str| {
        serde_json::from_value(serde_json::json!({
            "slug": slug,
            "environment_id": real.environment,
            "config": {"schedule": schedule, "severity": "critical"},
        }))
        .unwrap()
    };
    for slug in ["synthetic-created", "synthetic-edited"] {
        let view = real
            .service
            .create_monitor(real.project, created(slug))
            .await
            .unwrap();
        assert_eq!(view.config.unwrap().severity, MonitorSeverity::Critical);
    }
    real.edit(
        "synthetic-edited",
        serde_json::json!({"config": {"severity": "info"}}),
    )
    .await;
    real.check_in("synthetic-sdk", 'a', "in_progress", Some("critical"))
        .await;
    real.check_in("synthetic-sdk-changed", 'b', "in_progress", None)
        .await;
    real.check_in("synthetic-sdk-changed", 'c', "ok", Some("info"))
        .await;
    let monitors = real.service.list(real.project, 100, 0).await.unwrap();
    assert_eq!(monitors.len(), 4);
    for monitor in monitors {
        serde_json::from_value::<PreviousConfig>(monitor.config.clone())
            .unwrap_or_else(|error| panic!("{}: {error}", monitor.slug));
        let expected = match monitor.slug.as_str() {
            "synthetic-edited" | "synthetic-sdk-changed" => MonitorSeverity::Info,
            _ => MonitorSeverity::Critical,
        };
        assert_eq!(monitor.configured_severity(), expected, "{}", monitor.slug);
    }
}
