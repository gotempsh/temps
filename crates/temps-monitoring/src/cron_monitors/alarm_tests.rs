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
/// `linked`, joined with that alarm's severity when it is `open`.
fn pending(status: &str, enabled: bool, linked: Option<i32>, open: Option<&str>) -> Vec<Row> {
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
        ("active_alarm_id", open.and(linked).into()),
        ("active_alarm_severity", open.map(str::to_string).into()),
    ])]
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
    Swept {
        sent: sent.all(),
        alarms: statements(alarms),
        left: statements(monitors)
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
    // No lost link, a live scope and no run; then no cooldown.
    let monitors = mock().append_query_results([
        pending("failing", true, None, None),
        none(),
        row("live", 1),
        none(),
    ]);
    let alarms = mock()
        .append_query_results([row("num_items", 0_i64)])
        .append_query_results([[alarm(7, "critical", "firing")]])
        .append_query_results([none()]);
    let swept = sweep(monitors, alarms).await;
    assert_eq!(swept.sent, vec![page("critical")]);
    let insert = &swept.alarms[1];
    assert!(insert.starts_with("INSERT INTO \"alarms\""), "{insert}");
    assert!(insert.contains("\"critical\""), "{insert}");
    assert!(
        swept.left.contains("Int(Some(7)), Bool(Some(false))"),
        "{}",
        swept.left
    );
}
/// An alarm open at a lower severity is raised and announced once at the
/// new one; an alarm already there, or above it, is left alone.
#[tokio::test]
async fn an_open_alarm_is_raised_to_its_monitors_severity_but_never_lowered() {
    let monitors = |open: &str| {
        mock().append_query_results([
            pending("failing", true, Some(7), Some(open)),
            row("live", 1),
            none(),
        ])
    };
    let raised = mock().append_query_results([row("silenced", false), none()]);
    let swept = sweep(monitors("warning"), raised).await;
    assert_eq!(swept.sent, vec![page("critical")]);
    let update = &swept.alarms[0];
    assert!(update.starts_with("UPDATE alarms SET severity"), "{update}");
    assert!(swept.left.contains("Int(Some(7)), Bool(Some(false))"));

    let swept = sweep(monitors("critical"), mock()).await;
    assert!(swept.sent.is_empty() && swept.alarms.is_empty());
    assert!(swept.left.contains("Int(Some(7)), Bool(Some(false))"));

    // A monitor whose severity was lowered to the default since.
    let mut lowered = pending("failing", true, Some(7), Some("critical"));
    lowered[0].insert(
        "config",
        serde_json::json!({"recovery_threshold": 1}).into(),
    );
    let monitors = mock().append_query_results([lowered, row("live", 1), none()]);
    let swept = sweep(monitors, mock()).await;
    assert!(swept.sent.is_empty() && swept.alarms.is_empty());
}
/// A monitor whose project or environment was deleted after its last
/// check-in raises nothing.
#[tokio::test]
async fn a_monitor_of_a_deleted_scope_raises_no_alarm() {
    let monitors = mock().append_query_results([
        pending("failing", true, None, None),
        none(),
        none(), // not live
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
    // Its linked alarm is closed, it has no other, and its scope is live.
    let resolved = |since_last_failure: Vec<Row>| {
        mock().append_query_results([
            pending("failing", true, Some(7), None),
            none(),
            row("live", 1),
            since_last_failure,
            none(),
        ])
    };
    let swept = sweep(resolved(row("id", 7)), mock()).await;
    assert!(swept.sent.is_empty() && swept.alarms.is_empty());
    assert!(
        swept.left.contains("Int(Some(7)), Bool(Some(false))"),
        "{}",
        swept.left
    );

    let alarms = mock()
        .append_query_results([row("num_items", 0_i64)])
        .append_query_results([[alarm(8, "critical", "firing")]])
        .append_query_results([none()]);
    let swept = sweep(resolved(none()), alarms).await;
    assert_eq!(swept.sent, vec![page("critical")], "a run failed since");
    assert!(swept.left.contains("Int(Some(8)), Bool(Some(false))"));
}
/// A paused monitor's alarm is closed and unlinked in the same sweep.
#[tokio::test]
async fn a_paused_monitors_alarm_is_closed_and_unlinked() {
    let monitors =
        mock().append_query_results([pending("failing", false, Some(7), Some("critical"))]);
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

/// Raising a failing monitor's severity in an SDK check-in, even one that only
/// starts a run and so records no result, raises its open alarm and pages
/// once at the new severity. Lowering it does neither, and no other
/// monitor's alarm changes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_sdk_severity_change_raises_the_open_alarm_and_no_other() {
    let Some(real) = Real::new("Synthetic escalation").await else {
        return;
    };
    let slug = "synthetic-sdk";
    real.check_in(slug, 'a', "error", None).await;
    real.check_in("synthetic-neighbour", 'b', "error", Some("info"))
        .await;
    real.sync().await;
    let (before, neighbour) = (
        real.alarm_of(slug).await,
        real.alarm_of("synthetic-neighbour").await,
    );
    assert_eq!(before.severity, "warning");
    assert_eq!(real.sent.counts(), (2, 0));

    real.check_in(slug, 'c', "in_progress", Some("critical"))
        .await;
    real.sync().await;
    let raised = real.alarm_of(slug).await;
    assert_eq!(raised.id, before.id, "the open alarm is kept, not re-fired");
    assert_eq!(raised.status, "firing");
    assert_eq!(raised.severity, "critical");
    assert_eq!(real.sent.counts(), (3, 0));
    assert_eq!(real.sent.all()[2].1.as_deref(), Some("critical"));

    real.check_in(slug, 'd', "error", Some("info")).await;
    real.sync().await;
    assert_eq!(real.alarm_of(slug).await.severity, "critical");
    assert_eq!(real.sent.counts(), (3, 0), "lowering it pages no one");

    let after = real.alarm_of("synthetic-neighbour").await;
    assert_eq!(after.id, neighbour.id);
    assert_eq!(after.severity, "info");
    assert_eq!(after.updated_at, neighbour.updated_at);
}
/// A silenced alarm that is raised takes the new severity but pages no one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raising_a_silenced_alarm_pages_no_one() {
    let Some(real) = Real::new("Synthetic silenced escalation").await else {
        return;
    };
    let slug = "synthetic-silenced";
    real.check_in(slug, 'a', "error", Some("warning")).await;
    real.sync().await;
    let open = real.alarm_of(slug).await;
    real.alarms
        .silence_alarm(open.id, Some(real.project), Duration::hours(1))
        .await
        .unwrap();
    real.check_in(slug, 'b', "error", Some("critical")).await;
    real.sync().await;
    assert_eq!(real.alarm_of(slug).await.severity, "critical");
    assert_eq!(real.sent.counts(), (1, 0));
}
/// Raising a failing monitor's severity from the console or the API keeps it
/// failing and raises its open alarm; it must not reset the monitor, which
/// would resolve the alarm while the job still fails. Changing its schedule
/// still resets it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_managed_severity_change_raises_the_alarm_without_resolving_it() {
    let Some(real) = Real::new("Synthetic managed severity").await else {
        return;
    };
    let slug = "synthetic-managed";
    real.check_in(slug, 'a', "error", None).await;
    real.sync().await;
    let updated = real
        .edit(
            slug,
            serde_json::json!({"config": {"severity": "critical"}}),
        )
        .await;
    assert_eq!(updated.status, "failing", "it keeps its health");
    real.sync().await;
    assert_eq!(real.sent.counts(), (2, 0), "the job still fails");
    assert_eq!(real.sent.all()[1].1.as_deref(), Some("critical"));
    let alarms = real.alarms().await;
    assert_eq!(alarms.len(), 1);
    assert_eq!(alarms[0].status, "firing");
    assert_eq!(alarms[0].severity, "critical");

    let schedule = serde_json::json!({"type": "interval", "value": 10, "unit": "minute"});
    let rescheduled = real
        .edit(slug, serde_json::json!({"config": {"schedule": schedule}}))
        .await;
    assert_eq!(rescheduled.status, "unknown");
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
/// Editing a monitor whose alarm an operator resolved raises no alarm for the
/// failure they resolved, whether the edit comes after the resolution or was
/// still pending at it. The next failure does.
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

    // A later run fails: a new alarm. Edited, then resolved before the
    // sweep sees the edit.
    let later = Utc::now() + Duration::minutes(1);
    real.check_in_at(slug, 'b', "error", None, later).await;
    real.sync().await;
    assert_eq!(real.alarms().await.len(), 2, "a new failure raises one");
    real.edit(slug, severity("critical")).await;
    resolve(slug).await;
    real.run(
        "UPDATE alarms SET resolved_at=now()+INTERVAL '2 minutes' WHERE project_id=$1",
        real.project,
    )
    .await;
    real.sync().await;
    assert_eq!(real.alarms().await.len(), 2, "the edit was still pending");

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
