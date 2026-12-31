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
        paused: Some(false),
    }
}

/// Save a source that follows `ghcr.io/org/app:latest` on [`ENVIRONMENT`].
pub(crate) async fn saved_source(service: &ImageSourceService) -> sources::Model {
    service
        .put(
            PROJECT,
            ENVIRONMENT,
            follow_tag("ghcr.io/org/app", "latest"),
            None,
            Some(USER),
        )
        .await
        .expect("save image source")
        .after
}

/// The version of the source saved on [`ENVIRONMENT`], as a client that just
/// read it would send it back.
pub(crate) async fn shown_version(service: &ImageSourceService) -> String {
    let source = service
        .get(PROJECT, ENVIRONMENT)
        .await
        .expect("read image source")
        .expect("an image source is saved");
    crate::services::config_version(&source)
}

/// Make the source due and claim it, as a reconciler tick does. Every claim
/// has a number of its own, so a test that needs two scans of one source
/// claims twice. Other sources that happen to be due are claimed with it.
pub(crate) async fn claim(
    service: &ImageSourceService,
    db: &DatabaseConnection,
    source_id: i32,
) -> sources::Model {
    db.execute_unprepared(&format!(
        "UPDATE environment_image_sources SET next_scan_at = now() - interval '1 second' \
         WHERE id = {source_id}"
    ))
    .await
    .expect("make the image source due");
    service
        .claim_due(100)
        .await
        .expect("claim due image sources")
        .into_iter()
        .find(|claimed| claimed.id == source_id)
        .expect("the image source is claimed")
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
        Self::failing(1)
    }

    /// Refuses the next `failures` sends.
    pub(crate) fn failing(failures: u32) -> Arc<Self> {
        Arc::new(Self {
            jobs: Mutex::new(Vec::new()),
            failures: Mutex::new(failures),
        })
    }

    /// Refuse the next `failures` sends from now on.
    pub(crate) fn fail_next(&self, failures: u32) {
        *self.failures.lock().expect("failures lock") = failures;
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

/// Anonymous access for every registry.
pub(crate) struct AnonymousAccess;

#[async_trait]
impl RegistryAccessSource for AnonymousAccess {
    async fn access_for(&self, _project_id: i32, _repository: &ImageRepository) -> RegistryAccess {
        RegistryAccess::default()
    }
}

/// Keeps what people are told, and refuses it when `failing`.
#[derive(Default)]
pub(crate) struct RecordingNotifications {
    sent: Mutex<Vec<NotificationData>>,
    failing: bool,
}

impl RecordingNotifications {
    pub(crate) fn failing() -> Self {
        Self {
            failing: true,
            ..Default::default()
        }
    }

    pub(crate) fn sent(&self) -> Vec<NotificationData> {
        self.sent.lock().unwrap().clone()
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
        self.sent.lock().unwrap().push(notification);
        if self.failing {
            return Err(NotificationError::ServiceUnavailable(
                "no provider answered".to_string(),
            ));
        }
        Ok(())
    }

    async fn is_configured(&self) -> Result<bool, NotificationError> {
        Ok(true)
    }
}
