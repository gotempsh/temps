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
            serde_json::json!({"severity": "critical", "recovery_threshold": 1}).into(),
        ),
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
    sent: Vec<(String, Option<String>)>,
    /// The statements the alarm service ran, with their values.
    alarms: Vec<String>,
    /// How many reads the sweep made of the monitors' database.
    reads: usize,
    /// The alarm link and pending flag it left on the monitor.
    left: String,
}
/// Run one sweep, whose monitor reads come from `monitors` and whose alarm
/// reads and writes come from `alarms`.
async fn sweep(monitors: MockDatabase, alarms: MockDatabase) -> Swept {
    let updated = MockExecResult {
        last_insert_id: 0,
        rows_affected: 1,
    };
    let monitors = Arc::new(monitors.append_exec_results([updated]).into_connection());
    let alarms = Arc::new(alarms.into_connection());
    let sent = Arc::new(Recorded::default());
    let service = CronMonitorService::new(monitors.clone());
    let alarm_service = crate::AlarmService::new(alarms.clone(), sent.clone(), Arc::new(Queue));
    service.sync_alarms(&alarm_service).await.unwrap();
    drop((service, alarm_service));
    let statements = |db: Arc<DatabaseConnection>| -> Vec<String> {
        Arc::try_unwrap(db)
            .expect("the services released their handles")
            .into_transaction_log()
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(|statement| format!("{} {:?}", statement.sql, statement.values))
            .collect()
    };
    let monitors = statements(monitors);
    Swept {
        sent: sent.all(),
        alarms: statements(alarms),
        reads: monitors
            .iter()
            .filter(|sql| sql.starts_with("SELECT"))
            .count(),
        left: monitors
            .into_iter()
            .find(|statement| statement.starts_with("UPDATE cron_monitors"))
            .expect("the monitor was updated"),
    }
}
fn page(severity: &str) -> (String, Option<String>) {
    (
        "Cron monitor synthetic-sweep is failing".into(),
        Some(severity.into()),
    )
}

#[tokio::test]
async fn a_failing_monitor_fires_and_pages_at_its_severity() {
    // No lost link and no run; then no cooldown.
    let monitors =
        mock().append_query_results([pending("failing", true, None, false), none(), none()]);
    let alarms = mock()
        .append_query_results([row("num_items", 0_i64)])
        .append_query_results([[alarm(7, "critical", "firing")]])
        .append_query_results([none()]);
    let swept = sweep(monitors, alarms).await;
    assert_eq!(swept.sent, vec![page("critical")]);
    assert_eq!(swept.reads, 3, "the batch, a lost link and the latest run");
    let insert = &swept.alarms[1];
    assert!(insert.starts_with("INSERT INTO \"alarms\""), "{insert}");
    assert!(insert.contains("\"critical\""), "{insert}");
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
        let monitors = mock().append_query_results([
            with(
                pending("failing", true, None, false),
                "pending_alarm_severity",
                recorded,
            ),
            none(),
            none(),
        ]);
        let alarms = mock()
            .append_query_results([row("num_items", 0_i64)])
            .append_query_results([[alarm(7, raised, "firing")]])
            .append_query_results([none()]);
        let swept = sweep(monitors, alarms).await;
        assert_eq!(swept.sent, vec![page(raised)], "recorded as {recorded}");
        assert!(
            swept.alarms[1].contains(&format!("\"{raised}\"")),
            "{}",
            swept.alarms[1]
        );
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
/// when the run leaves the monitor failing, kept when one is already waiting
/// unless its alarm was resolved since, and cleared by a recovery. (End to
/// end: `a_failure_is_raised_at_the_severity_it_failed_at` and
/// `a_resolution_settles_the_severity_waiting_with_it`.)
#[tokio::test]
async fn a_failure_records_the_severity_it_failed_at() {
    let db = mock()
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .into_connection();
    let config: MonitorConfig = serde_json::from_value(serde_json::json!({
        "schedule": {"type": "interval", "value": 5, "unit": "minute"},
        "severity": "critical",
    }))
    .unwrap();
    let tx = db.begin().await.unwrap();
    CronMonitorService::record_result(&tx, 4, false, &config, 1)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let log = db.into_transaction_log();
    let update = log
        .iter()
        .flat_map(|transaction| transaction.statements())
        .find(|statement| statement.sql.starts_with("UPDATE cron_monitors"))
        .expect("the result was recorded");
    assert!(
        update.sql.contains("pending_alarm_severity=CASE WHEN NOT $2 AND (status='failing' OR consecutive_failures+$5 >= $3) THEN CASE WHEN EXISTS(SELECT 1 FROM alarms a WHERE a.id=cron_monitors.alarm_id AND a.status='resolved') THEN $6 ELSE COALESCE(pending_alarm_severity,$6) END WHEN $2 AND consecutive_successes+1 >= $4 THEN NULL ELSE pending_alarm_severity END"),
        "{}",
        update.sql
    );
    assert!(
        update.sql.contains("alarm_id=CASE WHEN NOT $2 AND EXISTS(SELECT 1 FROM alarms a WHERE a.id=cron_monitors.alarm_id AND a.status='resolved') THEN NULL ELSE alarm_id END"),
        "{}",
        update.sql
    );
    let values = format!("{:?}", update.values);
    assert!(
        values.ends_with("String(Some(\"critical\"))]))"),
        "{values}"
    );
}
/// A monitor whose alarm is open neither pages again nor changes that alarm,
/// whatever severity it is configured with by now.
#[tokio::test]
async fn an_open_alarm_is_left_as_it_was_paged() {
    let monitors = mock().append_query_results([pending("failing", true, Some(7), true)]);
    let swept = sweep(monitors, mock()).await;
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
    let swept = sweep(monitors, mock()).await;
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
    let swept = sweep(monitors, mock()).await;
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
    let monitors = mock().append_query_results([pending("failing", false, Some(7), true)]);
    let alarms = mock()
        .append_query_results([
            [alarm(7, "critical", "firing")],
            [alarm(7, "critical", "resolved")],
        ])
        .append_query_results([none()]);
    let swept = sweep(monitors, alarms).await;
    assert_eq!(swept.sent.len(), 1);
    assert!(swept.sent[0].0.starts_with("Resolved: "));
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
        let mut config = serde_json::json!({
            "schedule": {"type": "interval", "value": 5, "unit": "minute"}
        });
        if let Some(severity) = severity {
            config["severity"] = severity.into();
        }
        let check_in = MonitorCheckIn {
            id: id.to_string().repeat(32),
            slug: slug.into(),
            status: status.into(),
            duration: None,
            config: Some(serde_json::from_value(config).unwrap()),
            release: None,
            environment: None,
            trace_id: None,
            span_id: None,
        };
        self.service
            .ingest_at(
                self.project,
                Some(self.environment),
                None,
                vec![check_in],
                at,
            )
            .await
            .unwrap();
    }
    async fn sync(&self) {
        self.service.sync_alarms(&self.alarms).await.unwrap();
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

/// A severity an SDK check-in changes, whether the check-in fails or only
/// starts a run, applies from the next failure: the open alarm keeps the one
/// it was paged at, and nothing is sent for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_sdk_severity_change_applies_from_the_next_failure() {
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
        assert_eq!(real.alarms().await, vec![paged.clone()], "{severity}");
        assert_eq!(real.sent.counts(), (1, 0), "{severity}");
    }

    real.check_in(slug, 'e', "ok", Some("critical")).await;
    real.sync().await;
    real.check_in(slug, 'f', "error", Some("critical")).await;
    real.sync().await;
    let sent: Vec<_> = real.sent.all().into_iter().map(|sent| sent.1).collect();
    let severities = ["warning", "warning", "critical"].map(|severity| Some(severity.into()));
    assert_eq!(sent, severities, "page, its all-clear, next page");
}
/// Changing only the severity of a failing monitor from the console or the
/// API sends nothing, keeps the monitor failing and leaves its open alarm as
/// it is. Changing its schedule still resets it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_managed_severity_change_leaves_the_open_alarm_alone() {
    let Some(real) = Real::new("Synthetic managed severity").await else {
        return;
    };
    let slug = "synthetic-managed";
    real.check_in(slug, 'a', "error", None).await;
    real.sync().await;
    let paged = real.alarms().await;
    assert_eq!(paged.len(), 1);
    for severity in ["critical", "info"] {
        let updated = real
            .edit(slug, serde_json::json!({"config": {"severity": severity}}))
            .await;
        assert_eq!(updated.status, "failing", "it keeps its health");
        assert_eq!(updated.consecutive_failures, 1);
        real.sync().await;
        assert_eq!(real.alarms().await, paged, "{severity}");
        assert_eq!(real.sent.counts(), (1, 0), "{severity}");
    }

    let schedule = serde_json::json!({"type": "interval", "value": 10, "unit": "minute"});
    let rescheduled = real
        .edit(slug, serde_json::json!({"config": {"schedule": schedule}}))
        .await;
    assert_eq!(rescheduled.status, "unknown");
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
