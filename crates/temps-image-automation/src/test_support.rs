// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Shared fixtures for this crate's tests: a migrated database with a
//! project and an environment, and stand-ins for the registry, the queue,
//! the audit log and the credential source.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sea_orm::{ConnectionTrait, DatabaseConnection, EntityTrait};
use temps_core::jobs::{JobQueue, JobReceiver, QueueError};
use temps_core::notifications::{
    EmailMessage, NotificationData, NotificationError, NotificationService,
};
use temps_core::{AuditLogger, AuditOperation, AuditResult, Job};
use temps_entities::environment_image_sources as sources;
use temps_test_utils::TestDatabase;

use crate::access::RegistryAccessSource;
use crate::image_ref::ImageRepository;
use crate::policy::{Policy, PolicyKind};
use crate::registry::{ImageRegistry, RegistryAccess, RegistryError, ResolvedImage};
use crate::services::{ImageSourceConfig, ImageSourceService};

pub(crate) const PROJECT: i32 = 7101;
pub(crate) const ENVIRONMENT: i32 = 7201;
pub(crate) const OTHER_ENVIRONMENT: i32 = 7202;
pub(crate) const USER: i32 = 7001;

pub(crate) fn digest(character: char) -> String {
    format!("sha256:{}", character.to_string().repeat(64))
}

/// A migrated database with one user, one project and two environments, or
/// `None` (after saying so) when no database can be started here.
pub(crate) async fn database() -> Option<TestDatabase> {
    if !temps_test_utils::external_database_configured()
        && !temps_test_utils::docker_available().await
    {
        eprintln!("Skipping: no database is available (Docker is not running)");
        return None;
    }
    let database = TestDatabase::with_migrations()
        .await
        .expect("migrated test database");
    database
        .connection()
        .execute_unprepared(&format!(
            "INSERT INTO users(id, name, email) VALUES ({USER}, 'Operator', 'operator@example.com'); \
             INSERT INTO projects(id, name, repo_name, repo_owner, directory, main_branch, preset, \
                 slug, created_at, updated_at) \
             VALUES ({PROJECT}, 'Shop', 'repo', 'owner', '/', 'main', 'dockerfile', 'shop', now(), now()); \
             INSERT INTO environments(id, name, slug, subdomain, host, upstreams, project_id, \
                 created_at, updated_at) \
             VALUES ({ENVIRONMENT}, 'Production', 'production', 'shop-production', '', '[]', \
                 {PROJECT}, now(), now()), \
                    ({OTHER_ENVIRONMENT}, 'Staging', 'staging', 'shop-staging', '', '[]', \
                 {PROJECT}, now(), now());"
        ))
        .await
        .expect("seed project and environments");
    Some(database)
}

pub(crate) fn follow_tag(image: &str, tag: &str) -> ImageSourceConfig {
    ImageSourceConfig {
        image: image.to_string(),
        policy: PolicyKind::Tag,
        tag: Some(tag.to_string()),
        semver_range: None,
        tag_pattern: None,
        interval_seconds: None,
        paused: None,
    }
}

/// Save a source that follows `ghcr.io/org/app:latest` on [`ENVIRONMENT`].
pub(crate) async fn saved_source(service: &ImageSourceService) -> sources::Model {
    service
        .put(
            PROJECT,
            ENVIRONMENT,
            follow_tag("ghcr.io/org/app", "latest"),
            Some(USER),
        )
        .await
        .expect("save image source")
        .after
}

pub(crate) async fn reload(db: &DatabaseConnection, id: i32) -> sources::Model {
    sources::Entity::find_by_id(id)
        .one(db)
        .await
        .expect("load image source")
        .expect("image source exists")
}

/// A registry that answers from a script: each scan takes the next entry,
/// and the last entry repeats.
pub(crate) struct ScriptedRegistry {
    answers: Mutex<VecDeque<Result<Option<ResolvedImage>, RegistryError>>>,
    calls: Mutex<Vec<(String, Option<String>)>>,
}

impl ScriptedRegistry {
    pub(crate) fn new(
        answers: impl IntoIterator<Item = Result<Option<ResolvedImage>, RegistryError>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(answers.into_iter().collect()),
            calls: Mutex::new(Vec::new()),
        })
    }

    /// Always resolves `tag` to `digest`.
    pub(crate) fn serving(tag: &str, digest: &str) -> Arc<Self> {
        Self::new([Ok(Some(resolved(tag, digest)))])
    }

    /// `(repository name, credential user)` of every scan, in order.
    pub(crate) fn calls(&self) -> Vec<(String, Option<String>)> {
        self.calls.lock().expect("calls lock").clone()
    }

    pub(crate) fn serve(&self, answer: Result<Option<ResolvedImage>, RegistryError>) {
        let mut answers = self.answers.lock().expect("answers lock");
        answers.clear();
        answers.push_back(answer);
    }
}

pub(crate) fn resolved(tag: &str, digest: &str) -> ResolvedImage {
    ResolvedImage {
        tag: tag.to_string(),
        digest: digest.to_string(),
    }
}

#[async_trait]
impl ImageRegistry for ScriptedRegistry {
    async fn resolve(
        &self,
        repository: &ImageRepository,
        access: &RegistryAccess,
        _policy: &Policy,
    ) -> Result<Option<ResolvedImage>, RegistryError> {
        self.calls.lock().expect("calls lock").push((
            repository.name(),
            access.credentials.as_ref().map(|c| c.username.clone()),
        ));
        let mut answers = self.answers.lock().expect("answers lock");
        if answers.len() > 1 {
            answers.pop_front().expect("non-empty script")
        } else {
            answers
                .front()
                .cloned()
                .expect("a scripted registry needs at least one answer")
        }
    }
}

/// Records every job sent. Fails the next `failures` sends first.
#[derive(Default)]
pub(crate) struct RecordingQueue {
    jobs: Mutex<Vec<Job>>,
    failures: Mutex<u32>,
}

impl RecordingQueue {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn failing_once() -> Arc<Self> {
        Arc::new(Self {
            jobs: Mutex::new(Vec::new()),
            failures: Mutex::new(1),
        })
    }

    pub(crate) fn image_jobs(&self) -> Vec<temps_core::DeployImageRequestedJob> {
        self.jobs
            .lock()
            .expect("jobs lock")
            .iter()
            .filter_map(|job| match job {
                Job::DeployImageRequested(job) => Some(job.clone()),
                _ => None,
            })
            .collect()
    }
}

struct ClosedReceiver;

#[async_trait]
impl JobReceiver for ClosedReceiver {
    async fn recv(&mut self) -> Result<Job, QueueError> {
        Err(QueueError::ChannelClosed)
    }
}

#[async_trait]
impl JobQueue for RecordingQueue {
    async fn send(&self, job: Job) -> Result<(), QueueError> {
        {
            let mut failures = self.failures.lock().expect("failures lock");
            if *failures > 0 {
                *failures -= 1;
                return Err(QueueError::SendError("queue unavailable".to_string()));
            }
        }
        self.jobs.lock().expect("jobs lock").push(job);
        Ok(())
    }

    fn subscribe(&self) -> Box<dyn JobReceiver> {
        Box::new(ClosedReceiver)
    }
}

/// Records `(operation type, user id, serialized body)` of every audit entry.
#[derive(Default)]
pub(crate) struct RecordingAudit {
    entries: Mutex<Vec<(String, Option<i32>, String)>>,
}

impl RecordingAudit {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn entries(&self) -> Vec<(String, Option<i32>, String)> {
        self.entries.lock().expect("entries lock").clone()
    }
}

#[async_trait]
impl AuditLogger for RecordingAudit {
    async fn create_audit_log(&self, operation: &dyn AuditOperation) -> AuditResult<()> {
        self.entries.lock().expect("entries lock").push((
            operation.operation_type(),
            operation.user_id(),
            operation.serialize()?,
        ));
        Ok(())
    }
}

/// Records every notification; `reachable` says whether somebody got it.
pub(crate) struct RecordingNotifications {
    pub(crate) reachable: std::sync::atomic::AtomicBool,
    sent: Mutex<Vec<NotificationData>>,
}

impl RecordingNotifications {
    pub(crate) fn new(reachable: bool) -> Arc<Self> {
        Arc::new(Self {
            reachable: reachable.into(),
            sent: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn sent(&self) -> Vec<NotificationData> {
        self.sent.lock().expect("sent lock").clone()
    }
}

#[async_trait]
impl NotificationService for RecordingNotifications {
    async fn send_email(&self, _message: EmailMessage) -> Result<(), NotificationError> {
        Ok(())
    }

    async fn send_notification(
        &self,
        notification: NotificationData,
    ) -> Result<(), NotificationError> {
        self.sent.lock().expect("sent lock").push(notification);
        Ok(())
    }

    async fn is_configured(&self) -> Result<bool, NotificationError> {
        Ok(true)
    }

    async fn send_notification_confirmed(
        &self,
        notification: NotificationData,
    ) -> Result<bool, NotificationError> {
        self.send_notification(notification).await?;
        Ok(self.reachable.load(std::sync::atomic::Ordering::SeqCst))
    }
}

/// A deployment row in `environment`, as the deployment paths write it.
/// `context` and `metadata` are JSON.
pub(crate) async fn insert_deployment(
    db: &DatabaseConnection,
    id: i32,
    environment: i32,
    state: &str,
    context: &str,
    metadata: &str,
) {
    db.execute_unprepared(&format!(
        "INSERT INTO deployments (id, project_id, environment_id, slug, state, metadata, \
             context_vars, created_at, updated_at) \
         VALUES ({id}, {PROJECT}, {environment}, 'shop-{id}', '{state}', '{metadata}'::jsonb, \
             '{context}'::jsonb, now(), now())"
    ))
    .await
    .expect("insert deployment");
}

/// What the queue consumer does with an attempt: the deployment it creates,
/// in `state`.
pub(crate) async fn insert_attempt_deployment(
    db: &DatabaseConnection,
    id: i32,
    environment: i32,
    state: &str,
    job: &temps_core::DeployImageRequestedJob,
) {
    let trigger = job.image_automation.as_ref().expect("an automated job");
    let context = serde_json::json!({
        "trigger": "image_automation",
        "image_source_id": trigger.source_id,
        "image_tag": trigger.tag,
        "image_digest": trigger.digest,
        "image_attempt_id": trigger.attempt_id,
    });
    insert_deployment(db, id, environment, state, &context.to_string(), "{}").await;
}

/// Anonymous access for every registry.
pub(crate) struct AnonymousAccess;

#[async_trait]
impl RegistryAccessSource for AnonymousAccess {
    async fn access_for(&self, _registry_host: &str) -> RegistryAccess {
        RegistryAccess::default()
    }
}
