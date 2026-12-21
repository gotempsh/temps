// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Keeps a monitor's failure alarm in line with its health, and tells people.
//!
//! The alarm changes (fired, raised, closed, linked, unlinked) in the same
//! transaction that locks the monitor and reads its state, so a monitor that
//! fails, recovers or is paused meanwhile is never acted on as it was. What
//! that change has to tell people is returned as an [`AlarmNotice`] and sent
//! after the commit, with no transaction open: only the process whose
//! transaction made the change holds the notice, so it is sent once.

use super::*;
use tokio::{sync::Semaphore, task::JoinSet};

/// Notices sent at the same time by the worker's sweeps.
const MAX_CONCURRENT_DELIVERIES: usize = 8;
/// Unsent notices at which the worker stops syncing alarms until some are
/// sent. The monitors stay pending in the database meanwhile.
const MAX_UNSENT_NOTICES: usize = 200;

/// What a committed alarm change still has to tell people. Send it with
/// [`CronMonitorService::deliver`].
#[derive(Debug)]
#[must_use = "nobody is told of the alarm change until the notice is delivered"]
pub enum AlarmNotice {
    /// The alarm was fired, or raised to `request`'s severity.
    Page {
        monitor_id: i32,
        alarm_id: i32,
        request: Box<crate::FireAlarmRequest>,
    },
    /// The alarm was closed.
    Recovery(Box<temps_entities::alarms::Model>),
}

/// A monitor's alarm as its transaction leaves it.
struct Synced {
    alarm_id: Option<i32>,
    /// Still to be synchronized by a later sweep.
    pending: bool,
    change: Option<Change>,
}
enum Change {
    Fired(i32, crate::FireAlarmRequest),
    Raised(i32, crate::FireAlarmRequest),
    Closed(temps_entities::alarms::Model),
}
impl Synced {
    fn unchanged(alarm_id: Option<i32>) -> Self {
        Self {
            alarm_id,
            pending: false,
            change: None,
        }
    }
}

impl CronMonitorService {
    /// Synchronize the alarms of pending monitors, at most 100 per call, and
    /// return the notices to deliver. Waits for no notification provider.
    ///
    /// Each monitor has its own transaction, so one that fails is logged and
    /// stays pending for the next call without undoing the others.
    pub async fn sync_alarms(
        &self,
        alarms: &crate::AlarmService,
    ) -> Result<Vec<AlarmNotice>, CronMonitorError> {
        let pending = self
            .db
            .query_all(sql(
                "SELECT id FROM cron_monitors WHERE alarm_pending ORDER BY id LIMIT 100",
                vec![],
            ))
            .await
            .map_err(|error| {
                CronMonitorError::from(error).with_context("list pending monitors", None, None)
            })?;
        let mut notices = Vec::new();
        for row in pending {
            let monitor_id: i32 = row.try_get("", "id")?;
            match self.sync_monitor_alarm(alarms, monitor_id).await {
                Ok(Some(change)) => {
                    notices.push(Self::publish(alarms, monitor_id, change).await);
                }
                Ok(None) => {}
                Err(error) => {
                    let error =
                        error.with_context("synchronize monitor alarm", None, Some(monitor_id));
                    tracing::error!(%error, monitor_id, "Cron monitor alarm not synchronized; the next sweep retries it");
                }
            }
        }
        Ok(notices)
    }
    /// Tell job consumers of a committed change, and return its notice.
    async fn publish(alarms: &crate::AlarmService, monitor_id: i32, change: Change) -> AlarmNotice {
        match change {
            Change::Fired(alarm_id, request) => {
                alarms.emit_alarm_fired(alarm_id, &request).await;
                AlarmNotice::Page {
                    monitor_id,
                    alarm_id,
                    request: Box::new(request),
                }
            }
            Change::Raised(alarm_id, request) => AlarmNotice::Page {
                monitor_id,
                alarm_id,
                request: Box::new(request),
            },
            Change::Closed(alarm) => Self::publish_closed(alarms, alarm).await,
        }
    }
    pub(super) async fn publish_closed(
        alarms: &crate::AlarmService,
        alarm: temps_entities::alarms::Model,
    ) -> AlarmNotice {
        alarms.emit_alarm_resolved(&alarm).await;
        AlarmNotice::Recovery(Box::new(alarm))
    }
    /// Bring one pending monitor's alarm in line with its state as locked:
    /// a failing one has an open alarm at its severity, any other has none.
    async fn sync_monitor_alarm(
        &self,
        alarms: &crate::AlarmService,
        id: i32,
    ) -> Result<Option<Change>, CronMonitorError> {
        let tx = self.db.begin().await?;
        // Skipped when another process holds it, or synchronized it since.
        let Some(monitor) = CronMonitor::find_by_statement(sql(
            "SELECT * FROM cron_monitors WHERE id=$1 AND alarm_pending FOR UPDATE SKIP LOCKED",
            vec![id.into()],
        ))
        .one(&tx)
        .await?
        else {
            return Ok(None);
        };
        let open = match monitor.alarm_id {
            Some(alarm) => tx
                .query_one(sql("SELECT id,severity FROM alarms WHERE id=$1 AND project_id=$2 AND alarm_type='cron_job_failed' AND status IN ('firing','acknowledged') AND metadata->>'cron_monitor_id'=$3",vec![alarm.into(),monitor.project_id.into(),id.to_string().into()]))
                .await?
                .map(|row| Ok::<_, DbErr>((row.try_get("", "id")?, row.try_get("", "severity")?)))
                .transpose()?,
            None => None,
        };
        let synced = if monitor.enabled && monitor.status == "failing" {
            Self::sync_failing(&tx, alarms, &monitor, open).await?
        } else {
            let closed = match open {
                Some((alarm, _)) => {
                    alarms
                        .close_alarm_in(&tx, alarm, Some(monitor.project_id))
                        .await?
                }
                None => None,
            };
            Synced {
                change: closed.map(Change::Closed),
                ..Synced::unchanged(None)
            }
        };
        tx.execute(sql(
            "UPDATE cron_monitors SET alarm_id=$2,alarm_pending=$3 WHERE id=$1",
            vec![id.into(), synced.alarm_id.into(), synced.pending.into()],
        ))
        .await?;
        tx.commit().await?;
        Ok(synced.change)
    }
    /// The alarm of a locked, failing monitor, whose linked alarm is `open`
    /// as (ID, severity) if it still is.
    async fn sync_failing(
        tx: &DatabaseTransaction,
        alarms: &crate::AlarmService,
        monitor: &CronMonitor,
        mut open: Option<(i32, String)>,
    ) -> Result<Synced, CronMonitorError> {
        // Its scope was deleted after its last check-in. A check-in after a
        // restoration makes the monitor pending again.
        if !Self::scope_is_live(tx, monitor.project_id, monitor.environment_id).await? {
            return Ok(Synced::unchanged(monitor.alarm_id));
        }
        let severity: crate::AlarmSeverity = MonitorSeverity::configured(&monitor.config).into();
        if open.is_none() {
            // Recover a link lost by an earlier version, which committed the
            // alarm and its monitor's pointer separately.
            open=tx.query_one(sql("SELECT id,severity FROM alarms WHERE project_id=$1 AND alarm_type='cron_job_failed' AND status IN ('firing','acknowledged') AND metadata->>'cron_monitor_id'=$2 ORDER BY id DESC LIMIT 1",vec![monitor.project_id.into(),monitor.id.to_string().into()])).await?
                .map(|row| Ok::<_, DbErr>((row.try_get("", "id")?, row.try_get("", "severity")?)))
                .transpose()?;
        }
        let Some((alarm_id, active)) = open else {
            // An operator who resolved the alarm knew of every run finished
            // by then: only a later failure raises a new one, not a severity
            // edit still pending when the alarm was resolved.
            if let Some(resolved) = monitor.alarm_id {
                let covered=tx.query_one(sql("SELECT a.id FROM alarms a WHERE a.id=$1 AND a.status='resolved' AND NOT EXISTS(SELECT 1 FROM cron_monitor_runs r WHERE r.monitor_id=$2 AND r.status IN ('error','missed','timeout') AND r.finished_at > a.resolved_at)",vec![resolved.into(),monitor.id.into()])).await?;
                if covered.is_some() {
                    return Ok(Synced::unchanged(monitor.alarm_id));
                }
            }
            let request = Self::failure_alarm_request(tx, monitor, severity).await?;
            let fired = alarms.fire_alarm_in(tx, &request).await?;
            return Ok(Synced {
                alarm_id: fired,
                // Suppressed by the cooldown: fired once it passes.
                pending: fired.is_none(),
                change: fired.map(|id| Change::Fired(id, request)),
            });
        };
        // An SDK check-in or a severity edit rewrites the monitor's config
        // without resetting it, so its open alarm outlives a severity change.
        // A raised severity is carried onto the open alarm and announced,
        // since routes that match only the new severity never heard of this
        // failure. A lowered one waits for the next alarm: the routes that
        // heard of this failure must still hear of its recovery.
        let raised = MonitorSeverity::of_alarm(&active)
            .is_none_or(|previous| MonitorSeverity::configured(&monitor.config) > previous);
        if !raised || active == severity.as_str() {
            return Ok(Synced::unchanged(Some(alarm_id)));
        }
        // An alarm that predates the announced list starts it with every
        // destination of its old severity. A silenced alarm takes the new
        // severity but is not announced at it: the operator muted this
        // failure, and routes that never heard of it must not hear of its
        // recovery either.
        let changed=tx.query_one(sql(&format!("UPDATE alarms SET severity=$3,metadata=jsonb_set(COALESCE(metadata,'{{}}'::jsonb),'{{{key}}}',COALESCE(metadata->'{key}',jsonb_build_array('{prefix}'||severity))),updated_at=now() WHERE id=$1 AND project_id=$2 AND alarm_type='cron_job_failed' AND status IN ('firing','acknowledged') AND severity=$4 RETURNING COALESCE(silenced_until>now(),false) AS silenced",key=crate::ANNOUNCED_DESTINATIONS,prefix=temps_core::notifications::SEVERITY_DESTINATION),vec![alarm_id.into(),monitor.project_id.into(),severity.as_str().into(),active.into()])).await?;
        let change = match changed {
            None => None,
            Some(row) if row.try_get::<bool>("", "silenced")? => {
                tracing::info!(
                    alarm_id,
                    project_id = monitor.project_id,
                    monitor_id = monitor.id,
                    severity = severity.as_str(),
                    "Cron failure alarm raised while silenced; not announced"
                );
                None
            }
            Some(_) => Some(Change::Raised(
                alarm_id,
                Self::failure_alarm_request(tx, monitor, severity).await?,
            )),
        };
        Ok(Synced {
            change,
            ..Synced::unchanged(Some(alarm_id))
        })
    }
    /// The alarm a failing monitor raises, or announces when escalated.
    async fn failure_alarm_request(
        tx: &DatabaseTransaction,
        monitor: &CronMonitor,
        severity: crate::AlarmSeverity,
    ) -> Result<crate::FireAlarmRequest, CronMonitorError> {
        let recent = Self::runs_in(tx, monitor.project_id, monitor.id, 1, 0).await?;
        let metadata = serde_json::json!({"cron_monitor_id":monitor.id,"monitor_slug":monitor.slug,"config":monitor.config,"latest_run":recent.first(),"consecutive_failures":monitor.consecutive_failures});
        Ok(crate::FireAlarmRequest {
            project_id:Some(monitor.project_id),environment_id:monitor.environment_id,
            deployment_id:None,container_id:None,service_id:None,
            alarm_type:crate::AlarmType::CronJobFailed,severity,
            // Notifications are throttled by title: the monitor ID keeps a
            // slug shared by another project or environment from throttling
            // this monitor's alarms.
            title:format!("Cron monitor {} (#{}) is failing", monitor.slug, monitor.id),
            message:format!("Latest run: {}. Consecutive failures: {}; consecutive successes: {}. Recovery requires {} successful runs.",recent.first().map(|run|run.status.as_str()).unwrap_or("unknown"),monitor.consecutive_failures,monitor.consecutive_successes,monitor.config["recovery_threshold"]),
            metadata:Some(metadata),
        })
    }
    /// Send a notice, with no transaction open. Failures are logged and not
    /// retried.
    pub async fn deliver(&self, alarms: &crate::AlarmService, notice: AlarmNotice) {
        match notice {
            AlarmNotice::Page {
                monitor_id,
                alarm_id,
                request,
            } => {
                let severity = request.severity.as_str();
                let sent = async {
                    if !self.page_is_current(monitor_id, alarm_id).await? {
                        tracing::info!(alarm_id, monitor_id, severity, "Cron failure alarm not announced: closed, silenced, or its monitor no longer fails");
                        return Ok(());
                    }
                    Ok::<_, CronMonitorError>(alarms.announce_alarm(alarm_id, &request).await?)
                }
                .await;
                if let Err(error) = sent {
                    let error = error.with_context(
                        "announce cron failure alarm",
                        request.project_id,
                        Some(monitor_id),
                    );
                    tracing::error!(%error, alarm_id, monitor_id, severity, "Cron failure alarm not announced");
                }
            }
            AlarmNotice::Recovery(alarm) => {
                let sent = tokio::time::timeout(
                    crate::ALARM_DELIVERY_TIMEOUT,
                    alarms.notify_alarm_closed(&alarm),
                );
                if sent.await.is_err() {
                    tracing::error!(alarm_id = alarm.id, timeout = ?crate::ALARM_DELIVERY_TIMEOUT, "Recovery notification of a cron failure alarm timed out");
                }
            }
        }
    }
    /// Whether a page still describes its monitor when it is about to be
    /// sent: it may have waited for others since its alarm changed.
    async fn page_is_current(
        &self,
        monitor_id: i32,
        alarm_id: i32,
    ) -> Result<bool, CronMonitorError> {
        Ok(self.db.query_one(sql(&format!("SELECT a.id FROM alarms a JOIN cron_monitors m ON m.id=$2 AND m.alarm_id=a.id WHERE a.id=$1 AND a.status IN ('firing','acknowledged') AND NOT COALESCE(a.silenced_until>now(),false) AND m.enabled AND m.status='failing' AND {}",live_scope("m.project_id","m.environment_id")),vec![alarm_id.into(),monitor_id.into()])).await?.is_some())
    }
    pub fn start(self: &Arc<Self>, alarms: Arc<crate::AlarmService>) {
        let service = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(15));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_DELIVERIES));
            let mut deliveries = JoinSet::new();
            loop {
                interval.tick().await;
                if let Err(error) = service.detect_due(Utc::now()).await {
                    tracing::error!(error = %error, "Cron monitor deadline detection failed");
                }
                service.sweep(&alarms, &permits, &mut deliveries).await;
            }
        });
    }
    /// Synchronize alarms and send their notices in the background, so slow
    /// providers delay neither deadline detection nor other alarms.
    async fn sweep(
        self: &Arc<Self>,
        alarms: &Arc<crate::AlarmService>,
        permits: &Arc<Semaphore>,
        deliveries: &mut JoinSet<()>,
    ) {
        while let Some(delivered) = deliveries.try_join_next() {
            if let Err(error) = delivered {
                tracing::error!(%error, "Cron monitor alarm notice was not delivered");
            }
        }
        if deliveries.len() >= MAX_UNSENT_NOTICES {
            tracing::warn!(
                unsent = deliveries.len(),
                "Cron monitor alarms not synchronized until earlier notices are sent"
            );
            return;
        }
        let notices = match self.sync_alarms(alarms).await {
            Ok(notices) => notices,
            Err(error) => {
                tracing::error!(error = %error, "Cron monitor alarm synchronization failed");
                return;
            }
        };
        for notice in notices {
            let (service, alarms, permits) = (self.clone(), alarms.clone(), permits.clone());
            deliveries.spawn(async move {
                // Never closed, so this only waits for its turn.
                let Ok(_permit) = permits.acquire().await else {
                    return;
                };
                service.deliver(&alarms, notice).await;
            });
        }
    }
}

#[cfg(test)]
impl CronMonitorService {
    /// A sweep and the delivery of its notices, waited for in order.
    pub(crate) async fn sync_and_deliver(&self, alarms: &crate::AlarmService) {
        for notice in self.sync_alarms(alarms).await.unwrap() {
            self.deliver(alarms, notice).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        severity_check_in, severity_epoch, severity_project, Notifications, Queue,
    };
    use super::*;
    use sea_orm::{ActiveModelTrait, MockDatabase, MockExecResult, Set, Transaction};
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use temps_core::notifications::{
        EmailMessage, NotificationData, NotificationError, NotificationService,
    };
    use temps_entities::alarms::Model as Alarm;

    /// How a page ends.
    #[derive(Clone, Copy)]
    enum Page {
        Accepted,
        Fails,
        Hangs,
    }
    /// Records pages and recoveries. Each send also runs
    /// `SELECT 'during send'` on `db`: a mock database logs it inside a
    /// transaction exactly when one is open.
    struct Sent {
        db: Arc<DatabaseConnection>,
        page: Page,
        pages: Mutex<Vec<NotificationData>>,
        recoveries: Mutex<Vec<Vec<String>>>,
    }
    impl Sent {
        fn new(db: Arc<DatabaseConnection>, page: Page) -> Arc<Self> {
            Arc::new(Self {
                db,
                page,
                pages: Default::default(),
                recoveries: Default::default(),
            })
        }
        /// Pages and recoveries sent.
        fn counts(&self) -> (usize, usize) {
            (
                self.pages.lock().unwrap().len(),
                self.recoveries.lock().unwrap().len(),
            )
        }
        async fn probe(&self) {
            let _ = self.db.execute(sql("SELECT 'during send'", vec![])).await;
        }
    }
    #[async_trait::async_trait]
    impl NotificationService for Sent {
        async fn send_notification(&self, _: NotificationData) -> Result<(), NotificationError> {
            panic!("a cron alarm is not sent untracked")
        }
        async fn send_notification_tracked(
            &self,
            notification: NotificationData,
        ) -> Result<Vec<String>, NotificationError> {
            self.probe().await;
            self.pages.lock().unwrap().push(notification);
            match self.page {
                Page::Accepted => Ok(vec!["provider:1".into()]),
                Page::Fails => Err(NotificationError::SendError("pool timed out".into())),
                Page::Hangs => std::future::pending().await,
            }
        }
        async fn send_notification_to(
            &self,
            _: NotificationData,
            destinations: &[String],
            _: &str,
        ) -> Result<(), NotificationError> {
            self.probe().await;
            self.recoveries.lock().unwrap().push(destinations.to_vec());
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
    fn monitor(id: i32, status: &str, alarm_id: Option<i32>) -> Vec<Row> {
        let now = Utc::now();
        vec![Row::from([
            ("id", id.into()),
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
            ("enabled", true.into()),
            ("managed_config", false.into()),
            ("alarm_id", alarm_id.into()),
        ])]
    }
    fn alarm(id: i32, status: &str, announced: &[&str]) -> Alarm {
        Alarm {
            id,
            project_id: Some(9),
            environment_id: None,
            deployment_id: None,
            container_id: None,
            service_id: None,
            alarm_type: "cron_job_failed".into(),
            severity: "critical".into(),
            status: status.into(),
            title: format!("Cron monitor synthetic-sweep (#{id}) is failing"),
            message: None,
            metadata: Some(serde_json::json!({ crate::ANNOUNCED_DESTINATIONS: announced })),
            fired_at: Utc::now(),
            acknowledged_at: None,
            acknowledged_by: None,
            resolved_at: None,
            silenced_until: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }
    /// What syncing failing `monitor_id`, which has no alarm, reads until it
    /// inserts `alarm_id`: itself, its live scope, no unlinked alarm, no run,
    /// no cooldown.
    fn firing(mock: MockDatabase, monitor_id: i32, alarm_id: i32) -> MockDatabase {
        mock.append_query_results([
            monitor(monitor_id, "failing", None),
            row("live", 1),
            none(),
            none(),
            row("num_items", 0_i64),
        ])
        .append_query_results([[alarm(alarm_id, "firing", &[])]])
    }
    struct Swept {
        sent: Arc<Sent>,
        log: Vec<Transaction>,
    }
    impl Swept {
        fn statements(transaction: &Transaction) -> Vec<&str> {
            transaction
                .statements()
                .iter()
                .map(|statement| statement.sql.as_str())
                .collect()
        }
        /// The transactions that locked a monitor.
        fn synced(&self) -> Vec<&Transaction> {
            self.log
                .iter()
                .filter(|transaction| {
                    Self::statements(transaction)
                        .iter()
                        .any(|sql| sql.contains("FOR UPDATE"))
                })
                .collect()
        }
        fn ran(&self, start: &str) -> bool {
            self.log
                .iter()
                .flat_map(Self::statements)
                .any(|sql| sql.starts_with(start))
        }
        /// The alarm link and pending flag a sync left, as logged.
        fn left(transaction: &Transaction) -> String {
            let update = transaction
                .statements()
                .iter()
                .find(|statement| statement.sql.starts_with("UPDATE cron_monitors"))
                .expect("the monitor was updated");
            format!("{:?}", update.values.as_ref().unwrap().0)
        }
    }
    /// Run `sweeps` sweeps on `mock`.
    async fn sweep(mock: MockDatabase, page: Page, sweeps: usize) -> Swept {
        let ok = MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        };
        let db = Arc::new(mock.append_exec_results(vec![ok; 20]).into_connection());
        let sent = Sent::new(db.clone(), page);
        let service = CronMonitorService::new(db.clone());
        let alarms = crate::AlarmService::new(db, sent.clone(), Arc::new(Queue));
        for _ in 0..sweeps {
            service.sync_and_deliver(&alarms).await;
        }
        drop((service, alarms));
        // The probe holds the last handle but this one.
        let db = sent.db.clone();
        let empty = Sent::new(
            Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection()),
            page,
        );
        *empty.pages.lock().unwrap() = std::mem::take(&mut sent.pages.lock().unwrap());
        *empty.recoveries.lock().unwrap() = std::mem::take(&mut sent.recoveries.lock().unwrap());
        drop(sent);
        Swept {
            sent: empty,
            log: Arc::try_unwrap(db)
                .expect("the services released their handles")
                .into_transaction_log(),
        }
    }
    fn mock() -> MockDatabase {
        MockDatabase::new(DatabaseBackend::Postgres)
    }

    /// An alarm fires, and closes, in the transaction that locked its
    /// monitor and with the monitor's link to it; it is told after, with no
    /// transaction open, once.
    #[tokio::test]
    async fn a_sweep_changes_the_alarm_with_its_monitor_and_tells_people_after() {
        let page_sent = |mock: MockDatabase| {
            // Still current, its project, and who accepted it.
            mock.append_query_results([row("id", 7), none(), row("id", 7)])
        };
        let mut mock = mock().append_query_results([row("id", 4)]);
        mock = page_sent(firing(mock, 4, 7));
        // Second sweep: nothing is pending. Third: the job recovered.
        mock = mock.append_query_results([
            none(),
            row("id", 4),
            monitor(4, "ok", Some(7)),
            vec![Row::from([
                ("id", 7.into()),
                ("severity", "critical".into()),
            ])],
        ]);
        mock = mock
            .append_query_results([
                [alarm(7, "firing", &["provider:1"])],
                [alarm(7, "resolved", &["provider:1"])],
            ])
            .append_query_results([none()]);
        let swept = sweep(mock, Page::Accepted, 3).await;
        assert_eq!(swept.sent.counts(), (1, 1), "{:?}", swept.log);

        let synced = swept.synced();
        assert_eq!(synced.len(), 2);
        for transaction in &synced {
            // A process that listed this monitor before another one synced it
            // finds it no longer pending, and so has nothing to send.
            assert!(Swept::statements(transaction)
                .iter()
                .any(|sql| sql.contains("alarm_pending FOR UPDATE SKIP LOCKED")));
        }
        let fired = Swept::statements(synced[0]);
        assert!(
            fired
                .iter()
                .any(|sql| sql.starts_with("INSERT INTO \"alarms\"")),
            "{fired:?}"
        );
        assert!(Swept::left(synced[0]).contains("Int(Some(7)), Bool(Some(false))"));
        let closed = Swept::statements(synced[1]);
        assert!(
            closed
                .iter()
                .any(|sql| sql.starts_with("UPDATE \"alarms\"")),
            "{closed:?}"
        );
        assert!(
            Swept::left(synced[1]).contains("Int(None), Bool(Some(false))"),
            "a closed alarm is unlinked with it"
        );
        let sends: Vec<usize> = swept
            .log
            .iter()
            .map(Swept::statements)
            .filter(|statements| statements.contains(&"SELECT 'during send'"))
            .map(|statements| statements.len())
            .collect();
        assert_eq!(sends, vec![1, 1], "each send ran outside any transaction");
    }
    /// A page that could not be sent is not sent again by later sweeps.
    #[tokio::test]
    async fn a_failed_page_is_not_repeated() {
        let mock = firing(mock().append_query_results([row("id", 4)]), 4, 7)
            .append_query_results([row("id", 7), none(), none(), none()]);
        let swept = sweep(mock, Page::Fails, 3).await;
        assert_eq!(swept.sent.counts(), (1, 0));
    }
    /// A monitor is judged as read under its lock: one that failed again
    /// after recovering keeps its alarm, and one another process holds or
    /// has synchronized is left alone.
    #[tokio::test]
    async fn a_monitor_that_failed_again_keeps_its_open_alarm() {
        let open = vec![Row::from([
            ("id", 7.into()),
            ("severity", "critical".into()),
        ])];
        let mock = mock().append_query_results([
            [row("id", 4), row("id", 5)].concat(),
            monitor(4, "failing", Some(7)),
            open,
            row("live", 1),
            none(),
        ]);
        let swept = sweep(mock, Page::Accepted, 1).await;
        assert_eq!(swept.sent.counts(), (0, 0));
        assert!(!swept.ran("UPDATE \"alarms\""), "{:?}", swept.log);
        let synced = swept.synced();
        assert!(Swept::left(synced[0]).contains("Int(Some(7)), Bool(Some(false))"));
        assert!(!Swept::statements(synced[1])
            .iter()
            .any(|sql| sql.starts_with("UPDATE")));
    }
    /// A monitor whose project or environment was deleted after its last
    /// check-in raises nothing.
    #[tokio::test]
    async fn a_monitor_of_a_deleted_scope_raises_no_alarm() {
        let mock = mock().append_query_results([
            row("id", 4),
            monitor(4, "failing", None),
            none(), // not live
        ]);
        let swept = sweep(mock, Page::Accepted, 1).await;
        assert_eq!(swept.sent.counts(), (0, 0));
        assert!(!swept.ran("INSERT INTO \"alarms\""), "{:?}", swept.log);
        assert!(Swept::left(swept.synced()[0]).contains("Bool(Some(false))"));
    }
    /// A failure an operator resolved raises nothing until the job fails
    /// again, even when its monitor is pending for another reason.
    #[tokio::test]
    async fn a_failure_resolved_by_hand_is_not_raised_again() {
        // Its linked alarm is closed, its scope live, and it has no other.
        let resolved = |mock: MockDatabase| {
            mock.append_query_results([
                row("id", 4),
                monitor(4, "failing", Some(7)),
                none(),
                row("live", 1),
                none(),
            ])
        };
        let covered = resolved(mock()).append_query_results([row("id", 7)]);
        let swept = sweep(covered, Page::Accepted, 1).await;
        assert_eq!(swept.sent.counts(), (0, 0));
        assert!(!swept.ran("INSERT INTO \"alarms\""), "{:?}", swept.log);
        assert!(Swept::left(swept.synced()[0]).contains("Int(Some(7)), Bool(Some(false))"));

        // A run failed since: no cooldown, so a new alarm fires.
        let failed_again = resolved(mock())
            .append_query_results([none(), none(), row("num_items", 0_i64)])
            .append_query_results([[alarm(8, "firing", &[])]])
            .append_query_results([row("id", 8), none(), row("id", 8)]);
        let swept = sweep(failed_again, Page::Accepted, 1).await;
        assert_eq!(swept.sent.counts(), (1, 0));
        assert!(Swept::left(swept.synced()[0]).contains("Int(Some(8)), Bool(Some(false))"));
    }
    /// A page waits for its turn after its alarm fired. One whose monitor
    /// recovered, was paused or lost its scope by then is dropped.
    #[tokio::test]
    async fn a_page_that_is_no_longer_current_is_dropped() {
        let mock = firing(mock().append_query_results([row("id", 4)]), 4, 7)
            .append_query_results([none()]);
        let swept = sweep(mock, Page::Accepted, 1).await;
        assert!(swept.ran("INSERT INTO \"alarms\""));
        assert_eq!(swept.sent.counts(), (0, 0));
    }
    /// One monitor's failure neither undoes nor stops the others' alarms.
    #[tokio::test]
    async fn one_monitor_that_cannot_be_synchronized_does_not_hold_back_the_others() {
        let mock = mock()
            .append_query_results([[row("id", 3), row("id", 4)].concat()])
            .append_query_errors([DbErr::Custom("synthetic lock failure".into())]);
        let mock = firing(mock, 4, 7).append_query_results([row("id", 7), none(), row("id", 7)]);
        let swept = sweep(mock, Page::Accepted, 1).await;
        assert_eq!(swept.sent.counts(), (1, 0));
    }
    /// A provider that never answers holds back neither the next sweep's
    /// deadline detection nor its pages.
    #[tokio::test(start_paused = true)]
    async fn a_hanging_provider_does_not_delay_the_next_sweep() {
        // Each sweep finds nothing due, then one newly failing monitor.
        let tick = |mock: MockDatabase, id: i32| {
            firing(mock.append_query_results([none(), row("id", id)]), id, id)
                .append_query_results([row("id", id), none()])
        };
        let ok = MockExecResult {
            last_insert_id: 0,
            rows_affected: 0,
        };
        let db = Arc::new(
            tick(tick(mock(), 4), 5)
                .append_exec_results(vec![ok; 20])
                .into_connection(),
        );
        let sent = Sent::new(db.clone(), Page::Hangs);
        let alarms = crate::AlarmService::new(db.clone(), sent.clone(), Arc::new(Queue));
        Arc::new(CronMonitorService::new(db)).start(Arc::new(alarms));
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        assert_eq!(sent.counts().0, 1);
        tokio::time::sleep(std::time::Duration::from_secs(15)).await;
        assert_eq!(sent.counts().0, 2, "while the first still hangs");
    }
    /// Notices left unsent are bounded: the worker stops taking more on, and
    /// the monitors stay pending in the database.
    #[tokio::test]
    async fn alarms_wait_in_the_database_while_too_many_notices_are_unsent() {
        let db = Arc::new(mock().append_query_results([none()]).into_connection());
        let service = Arc::new(CronMonitorService::new(db.clone()));
        let alarms = Arc::new(crate::AlarmService::new(
            db.clone(),
            Arc::new(Notifications),
            Arc::new(Queue),
        ));
        let permits = Arc::new(Semaphore::new(1));
        let mut deliveries = JoinSet::new();
        for _ in 0..MAX_UNSENT_NOTICES {
            deliveries.spawn(std::future::pending());
        }
        service.sweep(&alarms, &permits, &mut deliveries).await;
        deliveries.shutdown().await;
        drop((service, alarms));
        let log = Arc::try_unwrap(db).unwrap().into_transaction_log();
        assert!(log.is_empty(), "{log:?}");
    }

    /// A monitor service and its alarms on a real database, with an
    /// environment. The cooldown is off, so nothing but the behaviour under
    /// test keeps a second alarm from firing.
    struct Real {
        _db: temps_test_utils::TestDatabase,
        db: Arc<DatabaseConnection>,
        project: i32,
        environment: i32,
        service: Arc<CronMonitorService>,
        alarms: Arc<crate::AlarmService>,
        sent: Arc<Sent>,
    }
    impl Real {
        async fn new(name: &str) -> Option<Self> {
            let (database, project) = severity_project(name).await?;
            let db = database.connection_arc();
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
            let sent = Sent::new(db.clone(), Page::Accepted);
            Some(Self {
                service: Arc::new(CronMonitorService::new(db.clone())),
                alarms: Arc::new(
                    crate::AlarmService::new(db.clone(), sent.clone(), Arc::new(Queue))
                        .with_cooldown(Duration::zero()),
                ),
                _db: database,
                db,
                project,
                environment,
                sent,
            })
        }
        async fn check_in(&self, slug: &str, id: char, status: &str, at: DateTime<Utc>) {
            self.service
                .ingest_at(
                    self.project,
                    Some(self.environment),
                    None,
                    vec![severity_check_in(slug, id, status, Some("critical"))],
                    at,
                )
                .await
                .unwrap();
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
        async fn run(&self, statement: &str, id: i32) {
            self.db
                .execute(sql(statement, vec![id.into()]))
                .await
                .unwrap();
        }
        async fn edit(&self, slug: &str, input: serde_json::Value) {
            let id = self.monitor(slug).await.id;
            self.service
                .update_monitor(self.project, id, serde_json::from_value(input).unwrap())
                .await
                .unwrap();
        }
    }

    /// Overlapping sweeps, as during a handoff between two processes, fire
    /// one alarm and page once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn overlapping_sweeps_page_once() {
        let Some(real) = Real::new("Synthetic overlap").await else {
            return;
        };
        for id in ['a', 'b', 'c'] {
            real.check_in(&format!("synthetic-{id}"), id, "error", severity_epoch())
                .await;
        }
        let mut sweeps = JoinSet::new();
        for _ in 0..8 {
            let (service, alarms) = (real.service.clone(), real.alarms.clone());
            sweeps.spawn(async move { service.sync_and_deliver(&alarms).await });
        }
        while let Some(swept) = sweeps.join_next().await {
            swept.unwrap();
        }
        assert_eq!(real.alarms().await.len(), 3);
        assert_eq!(real.sent.counts(), (3, 0));
    }
    /// A recovery not yet synchronized does not close the alarm of a
    /// monitor that failed again, and a monitor whose check-in is still
    /// being stored waits for the next sweep.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_recovery_overtaken_by_a_new_failure_closes_nothing() {
        let Some(real) = Real::new("Synthetic relapse").await else {
            return;
        };
        let slug = "synthetic-relapse";
        real.check_in(slug, 'a', "error", severity_epoch()).await;
        real.service.sync_and_deliver(&real.alarms).await;
        let id = real.monitor(slug).await.id;

        real.check_in(slug, 'b', "ok", severity_epoch()).await;
        let relapse = real.db.begin().await.unwrap();
        relapse
            .execute(sql(
                "UPDATE cron_monitors SET status='failing' WHERE id=$1",
                vec![id.into()],
            ))
            .await
            .unwrap();
        real.service.sync_and_deliver(&real.alarms).await;
        relapse.commit().await.unwrap();
        real.service.sync_and_deliver(&real.alarms).await;

        let alarms = real.alarms().await;
        assert_eq!(alarms.len(), 1);
        assert_eq!(alarms[0].status, "firing");
        assert_eq!(real.monitor(slug).await.alarm_id, Some(alarms[0].id));
        assert_eq!(real.sent.counts(), (1, 0), "no all-clear while it fails");
    }
    /// A page is dropped when, by the time it is sent, its job recovered, its
    /// monitor was paused or deleted, its environment or project deleted, or
    /// its alarm resolved or silenced. Nobody then hears of a recovery.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_page_is_not_sent_once_its_monitor_no_longer_fails() {
        let Some(real) = Real::new("Synthetic stale page").await else {
            return;
        };
        // In this order: the last ones delete the scope of them all.
        for (id, change) in [
            ('a', "control"),
            ('b', "recovered"),
            ('c', "paused"),
            ('d', "resolved"),
            ('e', "silenced"),
            ('f', "deleted"),
            ('1', "environment"),
            ('2', "project"),
        ] {
            let slug = format!("synthetic-{change}");
            real.check_in(&slug, id, "error", severity_epoch()).await;
            let mut notices = real.service.sync_alarms(&real.alarms).await.unwrap();
            assert_eq!(notices.len(), 1, "{change}");
            let monitor = real.monitor(&slug).await;
            let alarm = monitor.alarm_id.unwrap();
            let before = real.sent.counts();
            match change {
                "control" => {}
                "recovered" => {
                    real.check_in(&slug, '9', "ok", severity_epoch()).await;
                }
                "paused" => {
                    real.edit(&slug, serde_json::json!({"enabled": false}))
                        .await
                }
                "resolved" => real
                    .alarms
                    .resolve_alarm(alarm, Some(real.project))
                    .await
                    .unwrap(),
                "silenced" => {
                    real.alarms
                        .silence_alarm(alarm, Some(real.project), Duration::hours(1))
                        .await
                        .unwrap();
                }
                "deleted" => {
                    let recovery = real
                        .service
                        .delete_monitor(real.project, monitor.id, &real.alarms)
                        .await
                        .unwrap();
                    notices.extend(recovery);
                }
                "environment" => {
                    real.run(
                        "UPDATE environments SET deleted_at=now() WHERE id=$1",
                        real.environment,
                    )
                    .await
                }
                _ => {
                    real.run(
                        "UPDATE environments SET deleted_at=NULL WHERE id=$1",
                        real.environment,
                    )
                    .await;
                    real.run(
                        "UPDATE projects SET is_deleted=true,deleted_at=now() WHERE id=$1",
                        real.project,
                    )
                    .await;
                }
            }
            for notice in notices {
                real.service.deliver(&real.alarms, notice).await;
            }
            // Closes what the change left open.
            real.service.sync_and_deliver(&real.alarms).await;
            let sent = usize::from(change == "control");
            assert_eq!(
                real.sent.counts(),
                (before.0 + sent, before.1),
                "{change}: pages and recoveries"
            );
            // Its scope is needed for the next one's check-in.
            if change == "environment" {
                real.run(
                    "UPDATE environments SET deleted_at=NULL WHERE id=$1",
                    real.environment,
                )
                .await;
            }
        }
    }
    /// A monitor whose environment is deleted between its failure and the
    /// sweep raises no alarm, until it fails again after a restoration.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_deleted_environment_raises_no_alarm() {
        let Some(real) = Real::new("Synthetic deleted scope").await else {
            return;
        };
        let slug = "synthetic-scope";
        real.check_in(slug, 'a', "error", severity_epoch()).await;
        real.run(
            "UPDATE environments SET deleted_at=now() WHERE id=$1",
            real.environment,
        )
        .await;
        real.service.sync_and_deliver(&real.alarms).await;
        assert!(real.alarms().await.is_empty());
        real.run(
            "UPDATE environments SET deleted_at=NULL WHERE id=$1",
            real.environment,
        )
        .await;
        real.service.sync_and_deliver(&real.alarms).await;
        assert!(real.alarms().await.is_empty(), "nothing is left pending");
        real.check_in(slug, 'b', "error", severity_epoch()).await;
        real.service.sync_and_deliver(&real.alarms).await;
        assert_eq!(real.alarms().await.len(), 1);
        assert_eq!(real.sent.counts(), (1, 0));
    }
    /// The sweep that closes a paused monitor's alarm also unlinks it, and
    /// leaves nothing pending to undo what follows.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pausing_closes_and_unlinks_the_alarm_in_one_sweep() {
        let Some(real) = Real::new("Synthetic pause").await else {
            return;
        };
        let slug = "synthetic-pause";
        real.check_in(slug, 'a', "error", severity_epoch()).await;
        real.service.sync_and_deliver(&real.alarms).await;
        real.edit(slug, serde_json::json!({"enabled": false})).await;
        // Resumed and failing again while the all-clear is on its way.
        let notices = real.service.sync_alarms(&real.alarms).await.unwrap();
        assert_eq!(real.monitor(slug).await.alarm_id, None);
        assert_eq!(real.alarms().await[0].status, "resolved");
        real.edit(slug, serde_json::json!({"enabled": true})).await;
        real.check_in(slug, 'b', "error", severity_epoch()).await;
        for notice in notices {
            real.service.deliver(&real.alarms, notice).await;
        }
        real.service.sync_and_deliver(&real.alarms).await;
        assert_eq!(real.sent.counts(), (2, 1), "the new failure still pages");
        let alarms = real.alarms().await;
        assert_eq!(alarms.len(), 2);
        let open = alarms
            .iter()
            .find(|alarm| alarm.status == "firing")
            .unwrap();
        assert_eq!(real.monitor(slug).await.alarm_id, Some(open.id));
    }
    /// Editing a monitor whose alarm an operator resolved raises no alarm
    /// for the failure they resolved, whether the edit comes after the
    /// resolution or was still pending at it. The next failure does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_edit_does_not_reopen_an_alarm_resolved_by_hand() {
        let Some(real) = Real::new("Synthetic manual resolve").await else {
            return;
        };
        let severity = |severity: &str| serde_json::json!({"config": {"severity": severity}});
        let resolve = || async {
            let alarm = real.alarms().await.remove(0);
            real.alarms
                .resolve_alarm(alarm.id, Some(real.project))
                .await
                .unwrap();
        };
        let slug = "synthetic-resolved";
        real.check_in(slug, 'a', "error", severity_epoch()).await;
        real.service.sync_and_deliver(&real.alarms).await;
        resolve().await;
        for edit in ["warning", "info", "critical"] {
            real.edit(slug, severity(edit)).await;
            let pending = real
                .db
                .query_one(sql(
                    "SELECT id FROM cron_monitors WHERE alarm_pending",
                    vec![],
                ))
                .await
                .unwrap();
            assert!(pending.is_none(), "{edit}: there is no alarm to change");
            real.service.sync_and_deliver(&real.alarms).await;
            assert_eq!(real.alarms().await.len(), 1, "{edit}");
        }
        real.edit(slug, severity("info")).await;

        // A later run fails: a new alarm. Edited, then resolved before the
        // sweep sees the edit.
        let later = Utc::now() + Duration::minutes(1);
        real.check_in(slug, 'b', "error", later).await;
        real.service.sync_and_deliver(&real.alarms).await;
        assert_eq!(real.alarms().await.len(), 2, "a new failure raises one");
        real.edit(slug, severity("critical")).await;
        resolve().await;
        real.run(
            "UPDATE alarms SET resolved_at=now()+INTERVAL '2 minutes' WHERE project_id=$1",
            real.project,
        )
        .await;
        real.service.sync_and_deliver(&real.alarms).await;
        assert_eq!(real.alarms().await.len(), 2, "the edit was still pending");

        // The same for a severity an SDK check-in changes as a run starts.
        let slug = "synthetic-resolved-sdk";
        real.check_in(slug, 'c', "error", severity_epoch()).await;
        real.service.sync_and_deliver(&real.alarms).await;
        assert_eq!(real.alarms().await.len(), 3);
        resolve().await;
        let start = severity_check_in(slug, 'd', "in_progress", Some("info"));
        real.service
            .ingest_at(
                real.project,
                Some(real.environment),
                None,
                vec![start],
                severity_epoch(),
            )
            .await
            .unwrap();
        real.service.sync_and_deliver(&real.alarms).await;
        assert_eq!(real.alarms().await.len(), 3, "the SDK's edit raises none");
    }
}
