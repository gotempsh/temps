// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Storage for image sources: the configuration people write and the scan
//! state the reconciler writes.
//!
//! The two kinds of write are kept apart by `generation`. A configuration
//! write increments it; every scan-state write is conditional on the
//! generation the scan read, so a scan that was in flight when the source was
//! repointed stores nothing.
//!
//! `next_scan_at` is always written and compared with the database's clock
//! (`now()`), never this process's: the claim compares it to `now()`, and a
//! control plane whose clock runs ahead of its database would otherwise write
//! "due now" values that are not due yet.

use std::sync::Arc;
use std::time::Duration;

use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseBackend,
    DatabaseConnection, EntityTrait, FromQueryResult, IntoActiveModel, QueryFilter, QuerySelect,
    Statement, TransactionTrait,
};
use temps_core::docker_socket_grant::process_grant;
use temps_entities::environment_image_sources as sources;
use temps_entities::preset::PresetConfig;
use temps_entities::source_type::SourceType;
use temps_entities::{deployments, environments, projects};

use crate::error::{
    is_unique_violation, ImageAutomationError, DEFAULT_INTERVAL_SECONDS, MAX_INTERVAL_SECONDS,
    MIN_INTERVAL_SECONDS,
};
use crate::image_ref::ImageRepository;
use crate::policy::{Policy, PolicyKind};
use crate::services::SourceHistory;

/// Longest failure message stored on a source.
const MAX_STORED_ERROR_CHARS: usize = 500;

/// `last_scan_status` values.
pub(crate) const STATUS_OK: &str = "ok";
pub(crate) const STATUS_NO_MATCH: &str = "no_match";
pub(crate) const STATUS_FAILED: &str = "failed";
pub(crate) const STATUS_HELD: &str = "held";

/// What a person configures on an image source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageSourceConfig {
    /// Repository without a tag (`ghcr.io/org/app`).
    pub image: String,
    pub policy: PolicyKind,
    pub tag: Option<String>,
    pub semver_range: Option<String>,
    pub tag_pattern: Option<String>,
    /// Seconds between scans; the default when `None`.
    pub interval_seconds: Option<i32>,
    /// Whether to scan; as it is now (or scanning, for a new source) when
    /// `None`.
    pub paused: Option<bool>,
}

/// An environment's source, and whether it could have one.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageSourceStatus {
    pub source: Option<sources::Model>,
    /// What became of the deployments the source asked for.
    pub history: SourceHistory,
    /// Why this environment cannot follow an image, when it cannot. A source
    /// saved before the project changed can exist alongside a reason; its
    /// scans fail with the same reason.
    pub unavailable_reason: Option<String>,
}

/// The row before and after a configuration write, for the audit entry.
#[derive(Debug, Clone)]
pub struct SavedImageSource {
    pub before: Option<sources::Model>,
    pub after: sources::Model,
}

/// What a deployment queued for a source should run with, and what the
/// environment runs now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeploymentTarget {
    /// `image_name` of the environment's current deployment.
    pub current_image: Option<String>,
    pub health_check_path: Option<String>,
    pub command: Option<Vec<String>>,
    /// The environment's current deployment, when a person paused it.
    pub paused_deployment_id: Option<i32>,
}

pub struct ImageSourceService {
    db: Arc<DatabaseConnection>,
}

impl ImageSourceService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    pub(super) fn db(&self) -> &DatabaseConnection {
        self.db.as_ref()
    }

    /// The image source of an environment, or `None` when it follows none.
    /// Fails when the environment is not in the project.
    pub async fn get(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<Option<sources::Model>, ImageAutomationError> {
        self.environment(project_id, environment_id).await?;
        sources::Entity::find()
            .filter(sources::Column::EnvironmentId.eq(environment_id))
            .filter(sources::Column::ProjectId.eq(project_id))
            .one(self.db.as_ref())
            .await
            .map_err(ImageAutomationError::database("load the image source"))
    }

    /// The environment's source together with the reason it cannot have
    /// one, if any. What the console reads: it offers the form only where
    /// saving it would be accepted.
    pub async fn status(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<ImageSourceStatus, ImageAutomationError> {
        let project = Self::project(self.db(), project_id).await?;
        let environment = self.environment(project_id, environment_id).await?;
        let source = sources::Entity::find()
            .filter(sources::Column::EnvironmentId.eq(environment_id))
            .filter(sources::Column::ProjectId.eq(project_id))
            .one(self.db.as_ref())
            .await
            .map_err(ImageAutomationError::database("load the image source"))?;
        let history = match &source {
            Some(source) => self.history(source).await?,
            None => SourceHistory::default(),
        };
        Ok(ImageSourceStatus {
            source,
            history,
            unavailable_reason: refuse_ineligible(&project, &environment)
                .err()
                .map(|refusal| refusal.to_string()),
        })
    }

    /// Create the environment's image source or replace its configuration.
    ///
    /// Changing what is followed (the repository or the policy) forgets the
    /// scan state, so the first scan of the new target deploys what it
    /// resolves. Changing only the interval or pausing keeps it.
    ///
    /// Creating, repointing or resuming a source confirms what the
    /// environment runs now: rollbacks and failures up to its newest
    /// deployment no longer hold the source back.
    pub async fn put(
        &self,
        project_id: i32,
        environment_id: i32,
        config: ImageSourceConfig,
        configured_by: Option<i32>,
    ) -> Result<SavedImageSource, ImageAutomationError> {
        // Validate everything before touching the database.
        let repository = ImageRepository::parse(&config.image)?;
        let trimmed = |value: &Option<String>| {
            value
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        let (tag, semver_range, tag_pattern) = (
            trimmed(&config.tag),
            trimmed(&config.semver_range),
            trimmed(&config.tag_pattern),
        );
        Policy::compile(
            config.policy,
            tag.as_deref(),
            semver_range.as_deref(),
            tag_pattern.as_deref(),
        )?;
        let interval_seconds = config.interval_seconds.unwrap_or(DEFAULT_INTERVAL_SECONDS);
        if !(MIN_INTERVAL_SECONDS..=MAX_INTERVAL_SECONDS).contains(&interval_seconds) {
            return Err(ImageAutomationError::InvalidInterval { interval_seconds });
        }

        let project = Self::project(self.db(), project_id).await?;
        let environment = self.environment(project_id, environment_id).await?;
        refuse_ineligible(&project, &environment)?;

        let txn = self
            .db
            .begin()
            .await
            .map_err(ImageAutomationError::database(
                "begin saving the image source",
            ))?;
        let existing = sources::Entity::find()
            .filter(sources::Column::EnvironmentId.eq(environment_id))
            .filter(sources::Column::ProjectId.eq(project_id))
            .lock_exclusive()
            .one(&txn)
            .await
            .map_err(ImageAutomationError::database("lock the image source"))?;

        let newest_deployment = Self::newest_deployment(&txn, environment_id).await?;
        let now = chrono::Utc::now();
        let after = match existing.clone() {
            Some(current) => {
                let retargeted = current.registry_host != repository.registry_host
                    || current.repository != repository.repository
                    || current.policy != config.policy.as_str()
                    || current.tag != tag
                    || current.semver_range != semver_range
                    || current.tag_pattern != tag_pattern;
                let paused = config.paused.unwrap_or(current.paused);
                let resumed = current.paused && !paused;
                let newly_paused = paused && !current.paused;
                let rescheduled = current.interval_seconds != interval_seconds;
                let generation = current.generation.wrapping_add(1);

                let mut model = current.into_active_model();
                model.registry_host = Set(repository.registry_host.clone());
                model.repository = Set(repository.repository.clone());
                model.policy = Set(config.policy.as_str().to_string());
                model.tag = Set(tag);
                model.semver_range = Set(semver_range);
                model.tag_pattern = Set(tag_pattern);
                model.interval_seconds = Set(interval_seconds);
                model.paused = Set(paused);
                if newly_paused {
                    model.pause_reason = Set(Some(sources::PAUSED_MANUALLY.to_string()));
                    model.paused_at = Set(Some(now));
                    model.paused_by_deployment_id = Set(None);
                }
                if resumed {
                    model.pause_reason = Set(None);
                    model.paused_at = Set(None);
                    model.paused_by_deployment_id = Set(None);
                }
                if resumed || (retargeted && !paused) {
                    model.acknowledged_deployment_id = Set(Some(newest_deployment));
                }
                model.generation = Set(generation);
                model.configured_by = Set(configured_by);
                if retargeted {
                    model.consecutive_failures = Set(0);
                    model.last_scan_at = Set(None);
                    model.last_scan_status = Set(None);
                    model.last_scan_error = Set(None);
                    model.last_seen_tag = Set(None);
                    model.last_seen_digest = Set(None);
                    model.last_attempted_tag = Set(None);
                    model.last_attempted_digest = Set(None);
                    model.last_attempted_at = Set(None);
                    model.attempt_id = Set(None);
                    model.attempt_baseline_deployment_id = Set(None);
                    model.failure_notified_at = Set(None);
                }
                let updated = model
                    .update(&txn)
                    .await
                    .map_err(ImageAutomationError::database("update the image source"))?;
                if retargeted || resumed {
                    Self::make_due(&txn, updated.id).await?
                } else if rescheduled {
                    Self::bring_forward(&txn, updated.id).await?
                } else {
                    updated
                }
            }
            None => {
                let paused = config.paused.unwrap_or(false);
                sources::ActiveModel {
                    project_id: Set(project_id),
                    environment_id: Set(environment_id),
                    registry_host: Set(repository.registry_host.clone()),
                    repository: Set(repository.repository.clone()),
                    policy: Set(config.policy.as_str().to_string()),
                    tag: Set(tag),
                    semver_range: Set(semver_range),
                    tag_pattern: Set(tag_pattern),
                    interval_seconds: Set(interval_seconds),
                    paused: Set(paused),
                    pause_reason: Set(paused.then(|| sources::PAUSED_MANUALLY.to_string())),
                    paused_at: Set(paused.then_some(now)),
                    acknowledged_deployment_id: Set(Some(newest_deployment)),
                    generation: Set(0),
                    // `next_scan_at` is left to its column default, `now()`.
                    consecutive_failures: Set(0),
                    configured_by: Set(configured_by),
                    ..Default::default()
                }
                .insert(&txn)
                .await
                .map_err(|error| {
                    // Two creates for one environment: the unique index decides.
                    if is_unique_violation(&error) {
                        ImageAutomationError::ConcurrentWrite {
                            project_id,
                            environment_id,
                        }
                    } else {
                        ImageAutomationError::Database {
                            operation: "create the image source",
                            source: error,
                        }
                    }
                })?
            }
        };
        txn.commit()
            .await
            .map_err(ImageAutomationError::database("commit the image source"))?;

        Ok(SavedImageSource {
            before: existing,
            after,
        })
    }

    /// Stop the environment following an image. Returns the removed row.
    pub async fn delete(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<sources::Model, ImageAutomationError> {
        let source = self.require(project_id, environment_id).await?;
        // By primary key, and still scoped to the project the caller was
        // authorized for.
        sources::Entity::delete_many()
            .filter(sources::Column::Id.eq(source.id))
            .filter(sources::Column::ProjectId.eq(project_id))
            .exec(self.db.as_ref())
            .await
            .map_err(ImageAutomationError::database("delete the image source"))?;
        Ok(source)
    }

    /// Make the source due now. With `redeploy`, also forget the digest that
    /// was last attempted, so the scan deploys what it resolves even when the
    /// registry has not changed (after a failed deployment or a rollback).
    pub async fn request_sync(
        &self,
        project_id: i32,
        environment_id: i32,
        redeploy: bool,
    ) -> Result<sources::Model, ImageAutomationError> {
        let source = self.require(project_id, environment_id).await?;
        if source.paused {
            return Err(ImageAutomationError::SourcePaused {
                project_id,
                environment_id,
            });
        }
        let mut update = sources::Entity::update_many()
            .col_expr(
                sources::Column::NextScanAt,
                Expr::current_timestamp().into(),
            )
            .col_expr(sources::Column::UpdatedAt, Expr::value(chrono::Utc::now()))
            // A scan already in flight read the old generation and stores
            // nothing; the scan this request asks for is the one that counts.
            .col_expr(
                sources::Column::Generation,
                Expr::col(sources::Column::Generation).add(1),
            )
            .filter(sources::Column::Id.eq(source.id))
            .filter(sources::Column::ProjectId.eq(project_id));
        if redeploy {
            let newest = Self::newest_deployment(self.db(), environment_id).await?;
            update = update
                .col_expr(
                    sources::Column::AcknowledgedDeploymentId,
                    Expr::value(Some(newest)),
                )
                .col_expr(sources::Column::AttemptId, Expr::value(None::<uuid::Uuid>))
                .col_expr(
                    sources::Column::AttemptBaselineDeploymentId,
                    Expr::value(None::<i32>),
                )
                .col_expr(
                    sources::Column::LastAttemptedDigest,
                    Expr::value(None::<String>),
                )
                .col_expr(
                    sources::Column::LastAttemptedTag,
                    Expr::value(None::<String>),
                );
        }
        update
            .exec(self.db.as_ref())
            .await
            .map_err(ImageAutomationError::database(
                "schedule the image source scan",
            ))?;
        self.require(project_id, environment_id).await
    }

    // ------------------------------------------------------------------
    // Reconciler
    // ------------------------------------------------------------------

    /// Claim up to `limit` due sources. The statement that selects a row
    /// also moves its `next_scan_at` one interval (±10%) ahead, so a second
    /// process running the same statement does not see it, and a process that
    /// dies mid-scan leaves a row that becomes due again by itself.
    ///
    /// Sources whose environment or project was removed are never claimed.
    pub(crate) async fn claim_due(
        &self,
        limit: u32,
    ) -> Result<Vec<sources::Model>, ImageAutomationError> {
        sources::Model::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            r#"
WITH due AS (
    SELECT s.id
    FROM environment_image_sources s
    JOIN environments e ON e.id = s.environment_id AND e.deleted_at IS NULL
    JOIN projects p ON p.id = s.project_id AND p.is_deleted = false
    WHERE s.paused = false AND s.next_scan_at <= now()
    ORDER BY s.next_scan_at, s.id
    LIMIT $1
    FOR UPDATE OF s SKIP LOCKED
)
UPDATE environment_image_sources s
SET next_scan_at = now()
    + (s.interval_seconds * (0.9 + random() * 0.2)) * interval '1 second'
FROM due
WHERE s.id = due.id
RETURNING s.*
"#,
            [i64::from(limit).into()],
        ))
        .all(self.db.as_ref())
        .await
        .map_err(ImageAutomationError::database("claim due image sources"))
    }

    /// Store a failed scan and when to try again.
    pub(crate) async fn record_failure(
        &self,
        source: &sources::Model,
        message: &str,
        retry_in: Duration,
    ) -> Result<(), ImageAutomationError> {
        let now = chrono::Utc::now();
        let message: String = message
            .chars()
            .filter(|character| !character.is_control())
            .take(MAX_STORED_ERROR_CHARS)
            .collect();
        sources::Entity::update_many()
            .col_expr(sources::Column::LastScanAt, Expr::value(Some(now)))
            .col_expr(
                sources::Column::LastScanStatus,
                Expr::value(Some(STATUS_FAILED.to_string())),
            )
            .col_expr(sources::Column::LastScanError, Expr::value(Some(message)))
            .col_expr(
                sources::Column::ConsecutiveFailures,
                Expr::col(sources::Column::ConsecutiveFailures).add(1),
            )
            .col_expr(sources::Column::NextScanAt, seconds_from_now(retry_in))
            .filter(sources::Column::Id.eq(source.id))
            .filter(sources::Column::Generation.eq(source.generation))
            .exec(self.db.as_ref())
            .await
            .map_err(ImageAutomationError::database("store the scan failure"))?;
        Ok(())
    }

    /// Remember that people were told this source keeps failing, so they are
    /// told once per run of failures.
    pub(crate) async fn record_failure_notified(
        &self,
        source: &sources::Model,
    ) -> Result<(), ImageAutomationError> {
        sources::Entity::update_many()
            .col_expr(
                sources::Column::FailureNotifiedAt,
                Expr::value(Some(chrono::Utc::now())),
            )
            .filter(sources::Column::Id.eq(source.id))
            .filter(sources::Column::Generation.eq(source.generation))
            .exec(self.db())
            .await
            .map_err(ImageAutomationError::database(
                "store that the scan failure was notified",
            ))?;
        Ok(())
    }

    /// `(project name, environment name)` of a source, for a notification.
    pub(crate) async fn names(
        &self,
        source: &sources::Model,
    ) -> Result<(String, String), ImageAutomationError> {
        let project = Self::project(self.db(), source.project_id).await?;
        let environment = self
            .environment(source.project_id, source.environment_id)
            .await?;
        Ok((project.name, environment.name))
    }

    /// A registry asked callers to wait: no source on that host is scanned
    /// before `wait` has passed. Never brings a scan forward.
    pub(crate) async fn defer_registry(
        &self,
        registry_host: &str,
        wait: Duration,
    ) -> Result<(), ImageAutomationError> {
        sources::Entity::update_many()
            .col_expr(sources::Column::NextScanAt, seconds_from_now(wait))
            .filter(sources::Column::RegistryHost.eq(registry_host))
            .filter(sources::Column::Paused.eq(false))
            .filter(Expr::col(sources::Column::NextScanAt).lt(seconds_from_now(wait)))
            .exec(self.db.as_ref())
            .await
            .map_err(ImageAutomationError::database(
                "defer the sources of a rate-limited registry",
            ))?;
        Ok(())
    }

    /// A claimed scan did not contact its registry, which asked callers to
    /// wait. The claim moved the source a whole interval ahead; bring it back
    /// to the end of that wait, so a scan somebody asked for is late rather
    /// than lost.
    pub(crate) async fn reschedule_deferred(
        &self,
        source: &sources::Model,
        wait: Duration,
    ) -> Result<(), ImageAutomationError> {
        sources::Entity::update_many()
            .col_expr(sources::Column::NextScanAt, seconds_from_now(wait))
            .filter(sources::Column::Id.eq(source.id))
            .filter(sources::Column::Generation.eq(source.generation))
            .exec(self.db.as_ref())
            .await
            .map_err(ImageAutomationError::database(
                "reschedule a scan its registry held back",
            ))?;
        Ok(())
    }

    /// What the environment runs now and what a new deployment of it should
    /// run with. The project's saved image runtime wins; without one, the
    /// command and health-check path of the current deployment carry over, so
    /// an automated deployment changes the image and nothing else.
    pub(super) async fn deployment_target<C: ConnectionTrait>(
        connection: &C,
        project_id: i32,
        environment: &environments::Model,
    ) -> Result<DeploymentTarget, ImageAutomationError> {
        let project = Self::project(connection, project_id).await?;
        refuse_undeployable_project(&project)?;

        let current = match environment.current_deployment_id {
            Some(deployment_id) => deployments::Entity::find_by_id(deployment_id)
                .filter(deployments::Column::ProjectId.eq(project_id))
                .filter(deployments::Column::EnvironmentId.eq(environment.id))
                .one(connection)
                .await
                .map_err(ImageAutomationError::database(
                    "load the environment's current deployment",
                ))?,
            None => None,
        };
        let current_image = current
            .as_ref()
            .and_then(|deployment| deployment.image_name.clone());
        let paused_deployment_id = current
            .as_ref()
            .filter(|deployment| deployment.state == "paused")
            .map(|deployment| deployment.id);

        if let Some(PresetConfig::Dockerfile(config)) = &project.preset_config {
            if let Some(runtime) = &config.image_runtime {
                return Ok(DeploymentTarget {
                    current_image,
                    health_check_path: runtime.health_check_path.clone(),
                    command: runtime.command.clone(),
                    paused_deployment_id,
                });
            }
        }
        let metadata = current.and_then(|deployment| deployment.metadata);
        Ok(DeploymentTarget {
            current_image,
            health_check_path: metadata
                .as_ref()
                .and_then(|metadata| metadata.health_check_path.clone()),
            command: metadata.and_then(|metadata| metadata.command),
            paused_deployment_id,
        })
    }

    // ------------------------------------------------------------------
    // Lookups
    // ------------------------------------------------------------------

    /// Set `next_scan_at` to the database's `now()` and return the row.
    /// Apply a changed interval to the scan that is already scheduled: it
    /// happens no later than one new interval from now. The scheduled time
    /// was computed from the old interval (or from a failure backoff), so
    /// without this a source changed from daily to every minute would still
    /// wait out the day. A longer interval moves nothing: the next claim
    /// applies it.
    async fn bring_forward<C: ConnectionTrait>(
        connection: &C,
        source_id: i32,
    ) -> Result<sources::Model, ImageAutomationError> {
        const OPERATION: &str = "apply the image source's new interval";
        sources::Model::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            r#"
UPDATE environment_image_sources
SET next_scan_at = LEAST(next_scan_at, now() + interval_seconds * interval '1 second')
WHERE id = $1
RETURNING *
"#,
            [source_id.into()],
        ))
        .one(connection)
        .await
        .map_err(ImageAutomationError::database(OPERATION))?
        .ok_or(ImageAutomationError::Database {
            operation: OPERATION,
            source: sea_orm::DbErr::RecordNotUpdated,
        })
    }

    async fn make_due<C: ConnectionTrait>(
        connection: &C,
        source_id: i32,
    ) -> Result<sources::Model, ImageAutomationError> {
        sources::Entity::update_many()
            .col_expr(
                sources::Column::NextScanAt,
                Expr::current_timestamp().into(),
            )
            .filter(sources::Column::Id.eq(source_id))
            .exec_with_returning(connection)
            .await
            .map_err(ImageAutomationError::database("make the image source due"))?
            .into_iter()
            .next()
            .ok_or(ImageAutomationError::Database {
                operation: "make the image source due",
                source: sea_orm::DbErr::RecordNotUpdated,
            })
    }

    async fn require(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<sources::Model, ImageAutomationError> {
        self.get(project_id, environment_id)
            .await?
            .ok_or(ImageAutomationError::SourceNotFound {
                project_id,
                environment_id,
            })
    }

    async fn project<C: ConnectionTrait>(
        connection: &C,
        project_id: i32,
    ) -> Result<projects::Model, ImageAutomationError> {
        projects::Entity::find_by_id(project_id)
            .filter(projects::Column::IsDeleted.eq(false))
            .one(connection)
            .await
            .map_err(ImageAutomationError::database("load the project"))?
            .ok_or(ImageAutomationError::ProjectNotFound { project_id })
    }

    /// The environment, only if it belongs to the project and is not deleted.
    async fn environment(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<environments::Model, ImageAutomationError> {
        environments::Entity::find_by_id(environment_id)
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::DeletedAt.is_null())
            .one(self.db.as_ref())
            .await
            .map_err(ImageAutomationError::database("load the environment"))?
            .ok_or(ImageAutomationError::EnvironmentNotFound {
                project_id,
                environment_id,
            })
    }
}

/// `now() + <wait>` on the database's clock, at whole-second precision.
fn seconds_from_now(wait: Duration) -> sea_orm::sea_query::SimpleExpr {
    let seconds = i64::try_from(wait.as_secs()).unwrap_or(i64::MAX / 2);
    Expr::cust_with_values("now() + $1 * interval '1 second'", [seconds])
}

/// Why this environment of this project cannot follow an image, if it cannot.
fn refuse_ineligible(
    project: &projects::Model,
    environment: &environments::Model,
) -> Result<(), ImageAutomationError> {
    refuse_undeployable_project(project)?;
    if environment.is_preview {
        return Err(ImageAutomationError::PreviewEnvironment {
            project_id: project.id,
            environment_id: environment.id,
        });
    }
    Ok(())
}

/// The reasons a project cannot be deployed by an image source, checked both
/// when a source is saved and again on every scan (a project can change
/// after its source was configured).
fn refuse_undeployable_project(project: &projects::Model) -> Result<(), ImageAutomationError> {
    if let Some(reason) = project.hosting.deploy_refusal(&project.name) {
        return Err(ImageAutomationError::ProjectNotDeployable {
            project_id: project.id,
            reason,
        });
    }
    if !project
        .source_type
        .allows_deployment_method(&SourceType::DockerImage)
    {
        return Err(ImageAutomationError::ProjectNotDeployable {
            project_id: project.id,
            reason: format!(
                "its source type ({}) does not allow image deployments",
                project.source_type
            ),
        });
    }
    // ADR 045: deploying a project that holds host Docker access needs an
    // instance administrator. An automated deployment has no user at all.
    if process_grant().declares(&project.slug) {
        return Err(ImageAutomationError::HostDockerAccess {
            project_id: project.id,
            slug: project.slug.clone(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests;
