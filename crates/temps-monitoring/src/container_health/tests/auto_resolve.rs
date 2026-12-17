// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The clear path of container alarms: restart, OOM and crash alarms resolve
//! once the container has stayed up, CPU/memory alarms once usage is back
//! under threshold, and every container alarm once its container is gone.
//! Before this, nothing moved them out of `firing`.

use super::*;
use chrono::{Duration, Utc};
use sea_orm::ActiveModelTrait;
use temps_core::notifications::NotificationSource;
use temps_entities::alarms;

/// Records every notification, to count recovery messages per container.
#[derive(Default)]
struct RecordingNotifications {
    sent: std::sync::Mutex<Vec<NotificationData>>,
}

impl RecordingNotifications {
    fn sent(&self) -> Vec<NotificationData> {
        self.sent
            .lock()
            .map(|sent| sent.clone())
            .unwrap_or_default()
    }
}

#[async_trait]
impl NotificationService for RecordingNotifications {
    async fn send_notification(
        &self,
        notification: NotificationData,
    ) -> Result<(), NotificationError> {
        if let Ok(mut sent) = self.sent.lock() {
            sent.push(notification);
        }
        Ok(())
    }
    async fn send_email(&self, _message: EmailMessage) -> Result<(), NotificationError> {
        Ok(())
    }
    async fn is_configured(&self) -> Result<bool, NotificationError> {
        Ok(true)
    }
}

impl ExitFixture {
    async fn open_alarm(
        &self,
        container: &deployment_containers::Model,
        alarm_type: AlarmType,
    ) -> alarms::Model {
        let fired_at = Utc::now() - Duration::hours(2);
        alarms::ActiveModel {
            project_id: Set(Some(
                temps_entities::environments::Entity::find_by_id(self.environment_id)
                    .one(self.db.as_ref())
                    .await
                    .unwrap()
                    .unwrap()
                    .project_id,
            )),
            environment_id: Set(Some(self.environment_id)),
            deployment_id: Set(Some(container.deployment_id)),
            container_id: Set(Some(container.id)),
            alarm_type: Set(alarm_type.as_str().to_string()),
            severity: Set("critical".to_string()),
            status: Set("firing".to_string()),
            title: Set(format!("{} alarm", alarm_type.as_str())),
            metadata: Set(Some(
                serde_json::json!({ "container_name": container.container_name }),
            )),
            fired_at: Set(fired_at),
            created_at: Set(fired_at),
            updated_at: Set(fired_at),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .unwrap()
    }

    async fn alarm_row(&self, id: i32) -> alarms::Model {
        alarms::Entity::find_by_id(id)
            .one(self.db.as_ref())
            .await
            .unwrap()
            .unwrap()
    }

    async fn serving_container(&self) -> deployment_containers::Model {
        let current = self.deployment("app-8", "completed").await;
        self.serve(&current).await;
        self.container(&current, "running").await
    }

    fn monitor(
        &self,
        deployer: Arc<MockDeployer>,
        config: ContainerHealthConfig,
    ) -> ContainerHealthMonitor {
        monitor_with_local_runtime(
            self.db.clone(),
            deployer,
            make_alarm_service(self.db.clone()),
            config,
        )
    }

    /// A monitor whose alarm service records the notifications it sends.
    fn recording_monitor(
        &self,
        deployer: Arc<MockDeployer>,
        config: ContainerHealthConfig,
    ) -> (ContainerHealthMonitor, Arc<RecordingNotifications>) {
        let notifications = Arc::new(RecordingNotifications::default());
        let alarm_service = Arc::new(AlarmService::new(
            self.db.clone(),
            notifications.clone(),
            Arc::new(NoopJobQueue),
        ));
        let monitor = monitor_with_local_runtime(self.db.clone(), deployer, alarm_service, config);
        (monitor, notifications)
    }
}

async fn running_since(started_at: Option<chrono::DateTime<Utc>>) -> Arc<MockDeployer> {
    let deployer = Arc::new(MockDeployer::new(0, ContainerStatus::Running));
    deployer.info.lock().await.started_at = started_at;
    deployer
}

#[tokio::test]
async fn a_container_running_past_the_stable_window_resolves_its_lifecycle_alarms() {
    let Some(fixture) = exit_fixture().await else {
        return;
    };
    let container = fixture.serving_container().await;
    let restart = fixture
        .open_alarm(&container, AlarmType::ContainerRestart)
        .await;
    let oom = fixture
        .open_alarm(&container, AlarmType::ContainerOomKilled)
        .await;
    let cpu = fixture.open_alarm(&container, AlarmType::HighCpu).await;

    let deployer = running_since(Some(Utc::now() - Duration::minutes(20))).await;
    let monitor = fixture.monitor(deployer, ContainerHealthConfig::default());
    monitor.check_all_containers().await.unwrap();

    for id in [restart.id, oom.id] {
        let alarm = fixture.alarm_row(id).await;
        assert_eq!(alarm.status, "resolved", "{alarm:?}");
        assert!(alarm.resolved_at.is_some());
        let metadata = alarm.metadata.unwrap();
        assert_eq!(metadata["resolution"], "condition_cleared");
        assert!(
            metadata["resolution_detail"]
                .as_str()
                .unwrap()
                .contains("without restarting or exiting"),
            "{metadata}"
        );
    }
    // CPU alarms clear on their own signal, not on uptime.
    assert_eq!(fixture.alarm_row(cpu.id).await.status, "firing");
}

#[tokio::test]
async fn a_recently_restarted_container_keeps_its_alarms() {
    let Some(fixture) = exit_fixture().await else {
        return;
    };
    let container = fixture.serving_container().await;
    let restart = fixture
        .open_alarm(&container, AlarmType::ContainerRestart)
        .await;

    let deployer = running_since(Some(Utc::now() - Duration::minutes(1))).await;
    let monitor = fixture.monitor(deployer, ContainerHealthConfig::default());
    monitor.check_all_containers().await.unwrap();
    monitor.check_all_containers().await.unwrap();

    assert_eq!(fixture.alarm_row(restart.id).await.status, "firing");
}

#[tokio::test]
async fn a_restart_between_polls_restarts_the_stable_window() {
    let Some(fixture) = exit_fixture().await else {
        return;
    };
    let container = fixture.serving_container().await;
    // A runtime that does not report `started_at`: the monitor's own
    // observation is the stretch start, and a restart resets it.
    let deployer = running_since(None).await;
    let config = ContainerHealthConfig {
        stable_window_secs: 1,
        ..Default::default()
    };
    let monitor = fixture.monitor(deployer.clone(), config);
    monitor.check_all_containers().await.unwrap();
    let crash = fixture
        .open_alarm(&container, AlarmType::ContainerCrash)
        .await;

    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    deployer.set_restart_count(1).await;
    monitor.check_all_containers().await.unwrap();
    assert_eq!(
        fixture.alarm_row(crash.id).await.status,
        "firing",
        "the restart this poll observed must not count as stable"
    );

    monitor.check_all_containers().await.unwrap();
    assert_eq!(fixture.alarm_row(crash.id).await.status, "firing");
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    monitor.check_all_containers().await.unwrap();
    assert_eq!(fixture.alarm_row(crash.id).await.status, "resolved");
}

#[tokio::test]
async fn an_exited_container_does_not_resolve_its_crash_alarm() {
    let Some(fixture) = exit_fixture().await else {
        return;
    };
    let container = fixture.serving_container().await;

    fixture
        .poll(
            ContainerStatus::Exited,
            Some(Utc::now() - Duration::hours(1)),
        )
        .await;

    let alarms = fixture.alarms().await;
    assert_eq!(alarms.len(), 1, "{alarms:?}");
    assert_eq!(alarms[0].container_id, Some(container.id));
    assert_eq!(alarms[0].status, "firing");
}

#[tokio::test]
async fn alarms_of_a_replaced_container_are_resolved_by_the_sweep() {
    let Some(fixture) = exit_fixture().await else {
        return;
    };
    let replaced = fixture.serving_container().await;
    let restart = fixture
        .open_alarm(&replaced, AlarmType::ContainerRestart)
        .await;
    deployment_containers::ActiveModel {
        id: Set(replaced.id),
        deleted_at: Set(Some(Utc::now())),
        ..Default::default()
    }
    .update(fixture.db.as_ref())
    .await
    .unwrap();

    fixture.poll_with_status(ContainerStatus::Running).await;

    let alarm = fixture.alarm_row(restart.id).await;
    assert_eq!(alarm.status, "resolved");
    assert_eq!(alarm.metadata.unwrap()["resolution"], "container_removed");
}

#[tokio::test]
async fn a_cpu_alarm_clears_after_as_many_healthy_checks_as_it_took_to_fire() {
    let Some(fixture) = exit_fixture().await else {
        return;
    };
    let container = fixture.serving_container().await;
    let cpu = fixture.open_alarm(&container, AlarmType::HighCpu).await;
    let memory = fixture.open_alarm(&container, AlarmType::HighMemory).await;

    // 10% of one core on a 4-core host, memory at 19.5%: both healthy.
    let deployer = running_since(Some(Utc::now() - Duration::minutes(1))).await;
    deployer.set_cpu(10.0, None, 4).await;
    let (monitor, notifications) =
        fixture.recording_monitor(deployer.clone(), ContainerHealthConfig::default());

    for _ in 0..2 {
        monitor.check_all_containers().await.unwrap();
    }
    assert_eq!(fixture.alarm_row(cpu.id).await.status, "firing");

    monitor.check_all_containers().await.unwrap();
    let cpu_row = fixture.alarm_row(cpu.id).await;
    assert_eq!(cpu_row.status, "resolved");
    let cpu_metadata = cpu_row.metadata.unwrap();
    assert_eq!(cpu_metadata["resolution"], "condition_cleared");
    assert!(
        cpu_metadata["resolution_detail"]
            .as_str()
            .unwrap()
            .starts_with("CPU back"),
        "{cpu_metadata}"
    );
    let memory_row = fixture.alarm_row(memory.id).await;
    assert_eq!(memory_row.status, "resolved");
    assert!(memory_row.metadata.unwrap()["resolution_detail"]
        .as_str()
        .unwrap()
        .starts_with("Memory back"),);
    // CPU and memory cleared on the same poll: one message, not one each.
    let sent = notifications.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].title.contains("2 alarms"), "{}", sent[0].title);

    // A new breach starts a new stretch: its next alarm can clear again.
    deployer.set_cpu(400.0, None, 4).await;
    monitor.check_all_containers().await.unwrap();
    let key = (container.id, AlarmType::HighCpu.as_str());
    assert!(
        !monitor
            .resource_clear_states
            .read()
            .await
            .contains_key(&key),
        "a breach must reset the healthy streak"
    );
}

#[tokio::test]
async fn lifecycle_and_resource_recovery_on_one_poll_send_one_notification_per_source() {
    let Some(fixture) = exit_fixture().await else {
        return;
    };
    let container = fixture.serving_container().await;
    let oom = fixture
        .open_alarm(&container, AlarmType::ContainerOomKilled)
        .await;
    let memory = fixture.open_alarm(&container, AlarmType::HighMemory).await;

    let deployer = running_since(Some(Utc::now() - Duration::minutes(20))).await;
    deployer.set_cpu(10.0, None, 4).await;
    let config = ContainerHealthConfig {
        consecutive_threshold_checks: 1,
        ..Default::default()
    };
    let (monitor, notifications) = fixture.recording_monitor(deployer, config);
    monitor.check_all_containers().await.unwrap();

    assert_eq!(fixture.alarm_row(oom.id).await.status, "resolved");
    assert_eq!(fixture.alarm_row(memory.id).await.status, "resolved");
    // Routes can filter by source, so the deployment and metric alert recoveries go apart.
    let sent = notifications.sent();
    assert_eq!(sent.len(), 2, "{sent:?}");
    let lifecycle = sent
        .iter()
        .find(|n| n.source == Some(NotificationSource::Deployment))
        .expect("the OOM recovery is a deployment notification");
    assert!(
        lifecycle.message.contains("without restarting or exiting"),
        "{}",
        lifecycle.message
    );
    let resource = sent
        .iter()
        .find(|n| n.source == Some(NotificationSource::MetricAlert))
        .expect("the memory recovery is a metric alert notification");
    assert!(
        resource.message.contains("Memory back"),
        "{}",
        resource.message
    );

    // Both stretches are marked cleared: the next poll resolves nothing.
    monitor.check_all_containers().await.unwrap();
    assert_eq!(notifications.sent().len(), 2);
}
