// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Shared fixtures for the `alarm_service` submodule tests: recording
//! notification/job doubles and an isolated real database with one project,
//! environment and deployment to hang alarms and containers off.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sea_orm::{ActiveModelTrait, DatabaseConnection, Set};
use temps_core::jobs::QueueError;
use temps_core::notifications::{
    EmailMessage, NotificationData, NotificationError, NotificationService,
};
use temps_core::{Job, JobQueue};
use temps_entities::{alarms, deployment_containers, deployments, environments, projects};

use super::AlarmService;

/// Records every notification so tests can assert on count and content.
#[derive(Default)]
pub(super) struct RecordingNotifications {
    sent: Mutex<Vec<NotificationData>>,
}

impl RecordingNotifications {
    pub(super) fn sent(&self) -> Vec<NotificationData> {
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

/// Counts `AlarmResolved` jobs.
#[derive(Default)]
pub(super) struct RecordingJobs {
    resolved: AtomicU32,
}

impl RecordingJobs {
    pub(super) fn resolved(&self) -> u32 {
        self.resolved.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl JobQueue for RecordingJobs {
    async fn send(&self, job: Job) -> Result<(), QueueError> {
        if matches!(job, Job::AlarmResolved(_)) {
            self.resolved.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }

    fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
        unimplemented!("alarm service tests never subscribe")
    }
}

/// An isolated, migrated database with one project, environment and
/// deployment. `None` when no container runtime is available, so the test
/// can return early with a message instead of failing.
pub(super) struct AlarmDb {
    _database: temps_test_utils::TestDatabase,
    pub(super) db: Arc<DatabaseConnection>,
    pub(super) service: AlarmService,
    pub(super) notifications: Arc<RecordingNotifications>,
    pub(super) jobs: Arc<RecordingJobs>,
    pub(super) project_id: i32,
    pub(super) environment_id: i32,
    pub(super) deployment_id: i32,
}

pub(super) async fn alarm_db(test: &str) -> Option<AlarmDb> {
    use temps_entities::{preset::Preset, upstream_config::UpstreamList};

    let database = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(database) => database,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Skipping {test}: Docker runtime unavailable");
            return None;
        }
        Err(error) => panic!("Could not create isolated test database for {test}: {error}"),
    };
    let db = database.connection_arc();
    let now = Utc::now();
    let project = projects::ActiveModel {
        name: Set("app".to_string()),
        slug: Set("app".to_string()),
        repo_owner: Set("owner".to_string()),
        repo_name: Set("app".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::NextJs),
        directory: Set("/".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        is_deleted: Set(false),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert project");
    let environment = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("production".to_string()),
        slug: Set("production".to_string()),
        host: Set("app.example.com".to_string()),
        subdomain: Set("app.example.com".to_string()),
        upstreams: Set(UpstreamList::default()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert environment");
    let deployment = deployments::ActiveModel {
        project_id: Set(project.id),
        environment_id: Set(environment.id),
        slug: Set("app-1".to_string()),
        state: Set("completed".to_string()),
        metadata: Set(Some(deployments::DeploymentMetadata::default())),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert deployment");

    let notifications = Arc::new(RecordingNotifications::default());
    let jobs = Arc::new(RecordingJobs::default());
    let service = AlarmService::new(db.clone(), notifications.clone(), jobs.clone());
    Some(AlarmDb {
        _database: database,
        db,
        service,
        notifications,
        jobs,
        project_id: project.id,
        environment_id: environment.id,
        deployment_id: deployment.id,
    })
}

impl AlarmDb {
    pub(super) async fn container(&self, name: &str) -> deployment_containers::Model {
        deployment_containers::ActiveModel {
            deployment_id: Set(self.deployment_id),
            container_id: Set(format!("{name}-runtime-id")),
            container_name: Set(name.to_string()),
            status: Set(Some("running".to_string())),
            created_at: Set(Utc::now()),
            deployed_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .expect("insert container")
    }

    /// Insert an alarm scoped to this fixture's project/deployment.
    pub(super) async fn alarm(
        &self,
        container_id: Option<i32>,
        alarm_type: &str,
        status: &str,
        fired_at: DateTime<Utc>,
    ) -> alarms::Model {
        alarms::ActiveModel {
            project_id: Set(Some(self.project_id)),
            environment_id: Set(Some(self.environment_id)),
            deployment_id: Set(Some(self.deployment_id)),
            container_id: Set(container_id),
            alarm_type: Set(alarm_type.to_string()),
            severity: Set("critical".to_string()),
            status: Set(status.to_string()),
            title: Set(format!("{alarm_type} alarm")),
            fired_at: Set(fired_at),
            created_at: Set(fired_at),
            updated_at: Set(fired_at),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .expect("insert alarm")
    }

    pub(super) async fn reload(&self, alarm_id: i32) -> alarms::Model {
        use sea_orm::EntityTrait;
        alarms::Entity::find_by_id(alarm_id)
            .one(self.db.as_ref())
            .await
            .expect("load alarm")
            .expect("alarm exists")
    }
}
