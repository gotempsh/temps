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
//! Two scans of one source are kept apart by `claim_seq`. Every claim
//! increases it, and every scan-state write is also conditional on the number
//! the scan claimed with: when a claim expires before its scan ends and
//! another scan starts, the older one stores nothing, whatever it found. The
//! number a scan held when it recorded an attempt is that attempt's identity
//! (`last_attempt_seq`), carried by the deployment request.
//!
//! A person's write names the configuration it was made for
//! ([`config_version`]) and is refused when the row is another one by then.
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
use temps_entities::approval_settings;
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
use crate::registry::ResolvedImage;
use crate::services::history::{self, SourceHistory};

/// Longest failure message stored on a source.
const MAX_STORED_ERROR_CHARS: usize = 500;

/// `last_scan_status` values.
pub(crate) const STATUS_OK: &str = "ok";
pub(crate) const STATUS_NO_MATCH: &str = "no_match";
pub(crate) const STATUS_FAILED: &str = "failed";

/// Outstanding rollouts: deployments that are on their way to becoming an
/// environment's current one.
const IN_FLIGHT_DEPLOYMENT_STATES: [&str; 5] =
    ["pending", "running", "deploying", "built", "ready"];

/// An opaque name for one configuration of one source: it changes with every
/// configuration write, and a source removed and created again never reuses
/// one. A write that carries it applies only to that configuration.
pub fn config_version(source: &sources::Model) -> String {
    format!("{}.{}", source.id, source.generation)
}

/// The version of an environment that follows nothing. A save that carries
/// it creates the source only while there is still none, so two people who
/// both saw an empty form do not replace each other's first save.
pub const NO_SOURCE_VERSION: &str = "none";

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
    /// `None` leaves a saved source paused or running as it is, and starts a
    /// new one running.
    pub paused: Option<bool>,
}

/// An environment's source, and whether it could have one.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageSourceStatus {
    pub source: Option<sources::Model>,
    /// Why this environment cannot follow an image, when it cannot. A source
    /// saved before the project changed can exist alongside a reason; its
    /// scans fail with the same reason.
    pub unavailable_reason: Option<String>,
    pub history: SourceHistory,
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
}

/// What an environment runs and whether something else is on its way.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RolloutState {
    /// `image_name` of the environment's current deployment.
    pub current_image: Option<String>,
    /// A deployment other than the current one is pending, building or
    /// deploying: when it finishes, the environment runs that one.
    pub outstanding: bool,
}

/// The row [`ImageSourceService::rollout_state`] reads.
#[derive(Debug, FromQueryResult)]
struct RolloutRow {
    current_image: Option<String>,
    outstanding: bool,
}

pub struct ImageSourceService {
    db: Arc<DatabaseConnection>,
    /// Asked whether an image a scan found may be deployed.
    workload_sources: temps_core::WorkloadSources,
}

impl ImageSourceService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self {
            db,
            workload_sources: temps_core::WorkloadSources::default(),
        }
    }

    /// Ask about the images scans find through `sources`. Without this nothing
    /// is asked.
    pub fn with_workload_sources(mut self, sources: temps_core::WorkloadSources) -> Self {
        self.workload_sources = sources;
        self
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

    /// What became of the deployments the source asked for.
    pub async fn history(
        &self,
        source: &sources::Model,
    ) -> Result<SourceHistory, ImageAutomationError> {
        history::of_source(self.db.as_ref(), source).await
    }

    /// The environment's source together with the reason it cannot have
    /// one, if any. What the console reads: it offers the form only where
    /// saving it would be accepted.
    pub async fn status(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<ImageSourceStatus, ImageAutomationError> {
        let project = self.project(project_id).await?;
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
    /// With `expected_version`, the write applies only while the source is
    /// still the configuration that version names ([`config_version`]), or
    /// while there is still no source when it is [`NO_SOURCE_VERSION`];
    /// otherwise nothing is written and the error says it changed. Without
    /// one, the write replaces whatever is there.
    pub async fn put(
        &self,
        project_id: i32,
        environment_id: i32,
        config: ImageSourceConfig,
        expected_version: Option<&str>,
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

        let project = self.project(project_id).await?;

        let txn = self
            .db
            .begin()
            .await
            .map_err(ImageAutomationError::database(
                "begin saving the image source",
            ))?;
        // Deleting an environment locks its row, removes its image source and
        // marks it deleted in one transaction. Holding the row here until the
        // source is written means a source is never saved for an environment
        // that is deleted, or being deleted: a deleted environment's row is
        // reused when one with its name or branch is created again, and a
        // source left on it would start deploying there.
        let environment = environments::Entity::find_by_id(environment_id)
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::DeletedAt.is_null())
            .lock_shared()
            .one(&txn)
            .await
            .map_err(ImageAutomationError::database("lock the environment"))?
            .ok_or(ImageAutomationError::EnvironmentNotFound {
                project_id,
                environment_id,
            })?;
        refuse_ineligible(&project, &environment)?;
        let existing = Self::lock_source(&txn, project_id, environment_id).await?;
        if let Some(expected) = expected_version {
            let current = existing.as_ref().map(config_version);
            if current.as_deref().unwrap_or(NO_SOURCE_VERSION) != expected {
                return Err(ImageAutomationError::SourceChanged {
                    project_id,
                    environment_id,
                });
            }
        }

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
                let pause_changed = current.paused != paused;
                let shortened = interval_seconds < current.interval_seconds;
                let moved_registry = current.registry_host != repository.registry_host;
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
                if pause_changed {
                    // Whoever pauses or resumes it does so by hand. A change
                    // that leaves it paused leaves the reason too.
                    model.pause_reason = Set(None);
                }
                model.generation = Set(generation);
                model.configured_by = Set(configured_by);
                if moved_registry {
                    // The wait was the other registry's.
                    model.registry_wait_until = Set(None);
                }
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
                    // A deployment request still on its way for what was
                    // followed before finds no attempt of that number.
                    model.last_attempt_seq = Set(None);
                    model.last_attempt_settled_at = Set(None);
                    model.last_attempt_resent_at = Set(None);
                }
                let updated = model
                    .update(&txn)
                    .await
                    .map_err(ImageAutomationError::database("update the image source"))?;
                let updated = if moved_registry {
                    Self::inherit_registry_wait(&txn, updated).await?
                } else {
                    updated
                };
                if retargeted || resumed {
                    Self::make_due(&txn, updated.id).await?
                } else if shortened {
                    Self::bring_forward(&txn, updated.id).await?
                } else {
                    updated
                }
            }
            None => {
                let created = sources::ActiveModel {
                    project_id: Set(project_id),
                    environment_id: Set(environment_id),
                    registry_host: Set(repository.registry_host.clone()),
                    repository: Set(repository.repository.clone()),
                    policy: Set(config.policy.as_str().to_string()),
                    tag: Set(tag),
                    semver_range: Set(semver_range),
                    tag_pattern: Set(tag_pattern),
                    interval_seconds: Set(interval_seconds),
                    paused: Set(config.paused.unwrap_or(false)),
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
                })?;
                Self::inherit_registry_wait(&txn, created).await?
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
    ///
    /// `expected_version` is the configuration the caller was shown
    /// ([`config_version`]): the row is removed only if it is still that
    /// one, checked on the locked row in the transaction that removes it.
    pub async fn delete(
        &self,
        project_id: i32,
        environment_id: i32,
        expected_version: &str,
    ) -> Result<sources::Model, ImageAutomationError> {
        self.environment(project_id, environment_id).await?;
        let txn = self
            .db
            .begin()
            .await
            .map_err(ImageAutomationError::database(
                "begin removing the image source",
            ))?;
        let source =
            Self::lock_expected(&txn, project_id, environment_id, expected_version).await?;
        // By primary key, and still scoped to the project the caller was
        // authorized for.
        sources::Entity::delete_many()
            .filter(sources::Column::Id.eq(source.id))
            .filter(sources::Column::ProjectId.eq(project_id))
            .exec(&txn)
            .await
            .map_err(ImageAutomationError::database("delete the image source"))?;
        txn.commit().await.map_err(ImageAutomationError::database(
            "commit removing the image source",
        ))?;
        Ok(source)
    }

    /// Make the source due now. With `redeploy`, also forget the digest that
    /// was last attempted, so the scan deploys what it resolves even when the
    /// registry has not changed (after a failed deployment or a rollback).
    ///
    /// `expected_version` is the configuration the caller was shown: a
    /// source that follows something else by now is not scanned, and above
    /// all not redeployed, on the strength of what somebody saw before.
    /// Returns the row as this request left it.
    pub async fn request_sync(
        &self,
        project_id: i32,
        environment_id: i32,
        expected_version: &str,
        redeploy: bool,
    ) -> Result<sources::Model, ImageAutomationError> {
        self.environment(project_id, environment_id).await?;
        let txn = self
            .db
            .begin()
            .await
            .map_err(ImageAutomationError::database(
                "begin scheduling the image source scan",
            ))?;
        let source =
            Self::lock_expected(&txn, project_id, environment_id, expected_version).await?;
        if source.paused {
            return Err(ImageAutomationError::SourcePaused {
                project_id,
                environment_id,
            });
        }
        let mut update = sources::Entity::update_many()
            .col_expr(sources::Column::NextScanAt, due_now())
            .col_expr(sources::Column::UpdatedAt, Expr::value(chrono::Utc::now()))
            // A scan already in flight claimed with the old number and stores
            // nothing; the scan this request asks for is the one that counts.
            // The configuration, and so its version, is unchanged.
            .col_expr(
                sources::Column::ClaimSeq,
                Expr::col(sources::Column::ClaimSeq).add(1),
            )
            .filter(sources::Column::Id.eq(source.id))
            .filter(sources::Column::ProjectId.eq(project_id));
        if redeploy {
            // With the attempt goes its number: a deployment request still on
            // its way for it creates nothing, and the scan asked for here
            // records and deploys afresh.
            update = update
                .col_expr(
                    sources::Column::LastAttemptedDigest,
                    Expr::value(None::<String>),
                )
                .col_expr(
                    sources::Column::LastAttemptedTag,
                    Expr::value(None::<String>),
                )
                .col_expr(sources::Column::LastAttemptSeq, Expr::value(None::<i64>))
                .col_expr(
                    sources::Column::LastAttemptSettledAt,
                    Expr::value(None::<chrono::DateTime<chrono::Utc>>),
                )
                .col_expr(
                    sources::Column::LastAttemptResentAt,
                    Expr::value(None::<chrono::DateTime<chrono::Utc>>),
                );
        }
        let updated = update
            .exec_with_returning(&txn)
            .await
            .map_err(ImageAutomationError::database(
                "schedule the image source scan",
            ))?
            .into_iter()
            .next()
            .ok_or(ImageAutomationError::SourceChanged {
                project_id,
                environment_id,
            })?;
        txn.commit().await.map_err(ImageAutomationError::database(
            "commit scheduling the image source scan",
        ))?;
        Ok(updated)
    }

    /// The environment's source, locked until the transaction ends.
    async fn lock_source(
        txn: &sea_orm::DatabaseTransaction,
        project_id: i32,
        environment_id: i32,
    ) -> Result<Option<sources::Model>, ImageAutomationError> {
        sources::Entity::find()
            .filter(sources::Column::EnvironmentId.eq(environment_id))
            .filter(sources::Column::ProjectId.eq(project_id))
            .lock_exclusive()
            .one(txn)
            .await
            .map_err(ImageAutomationError::database("lock the image source"))
    }

    /// The environment's source, locked, only if it is still the
    /// configuration `expected_version` names.
    async fn lock_expected(
        txn: &sea_orm::DatabaseTransaction,
        project_id: i32,
        environment_id: i32,
        expected_version: &str,
    ) -> Result<sources::Model, ImageAutomationError> {
        let source = Self::lock_source(txn, project_id, environment_id)
            .await?
            .ok_or(ImageAutomationError::SourceNotFound {
                project_id,
                environment_id,
            })?;
        if config_version(&source) != expected_version {
            return Err(ImageAutomationError::SourceChanged {
                project_id,
                environment_id,
            });
        }
        Ok(source)
    }

    // ------------------------------------------------------------------
    // Reconciler
    // ------------------------------------------------------------------

    /// Claim up to `limit` due sources. The statement that selects a row
    /// also moves its `next_scan_at` one interval (±10%) ahead, so a second
    /// process running the same statement does not see it, and a process that
    /// dies mid-scan leaves a row that becomes due again by itself.
    ///
    /// It also increases the row's `claim_seq` and returns it: the number
    /// this scan must still hold when it stores anything. A scan that
    /// outlasts its claim is claimed again by somebody else, and from then on
    /// only that newer scan writes.
    ///
    /// Sources whose environment or project was removed are never claimed,
    /// and neither is one whose registry asked callers to wait until a time
    /// that has not come ([`Self::defer_registry`]): whatever wrote
    /// `next_scan_at`, the wait holds here.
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
      AND (s.registry_wait_until IS NULL OR s.registry_wait_until <= now())
    ORDER BY s.next_scan_at, s.id
    LIMIT $1
    FOR UPDATE OF s SKIP LOCKED
)
UPDATE environment_image_sources s
SET next_scan_at = now()
        + (s.interval_seconds * (0.9 + random() * 0.2)) * interval '1 second',
    claim_seq = s.claim_seq + 1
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

    /// Store a scan that read the registry and found nothing new to deploy:
    /// `resolved` is what the policy selected, or `None` when no tag
    /// qualifies. Returns whether it was stored: `false` when the scan no
    /// longer holds its claim ([`still_claimed`]).
    pub(crate) async fn record_seen(
        &self,
        source: &sources::Model,
        resolved: Option<&ResolvedImage>,
    ) -> Result<bool, ImageAutomationError> {
        let now = chrono::Utc::now();
        let status = if resolved.is_some() {
            STATUS_OK
        } else {
            STATUS_NO_MATCH
        };
        let result = still_claimed(
            sources::Entity::update_many()
                .col_expr(sources::Column::LastScanAt, Expr::value(Some(now)))
                .col_expr(
                    sources::Column::LastScanStatus,
                    Expr::value(Some(status.to_string())),
                )
                .col_expr(sources::Column::LastScanError, Expr::value(None::<String>))
                .col_expr(sources::Column::ConsecutiveFailures, Expr::value(0))
                .col_expr(
                    sources::Column::LastSeenTag,
                    Expr::value(resolved.map(|image| image.tag.clone())),
                )
                .col_expr(
                    sources::Column::LastSeenDigest,
                    Expr::value(resolved.map(|image| image.digest.clone())),
                ),
            source,
        )
        .exec(self.db.as_ref())
        .await
        .map_err(ImageAutomationError::database("store the scan result"))?;
        Ok(result.rows_affected == 1)
    }

    /// Record `resolved` as attempted, if it is not already. Returns the
    /// number of the attempt, or `None` when this call changed nothing: the
    /// scan no longer holds its claim (another scan was claimed since, the
    /// source was reconfigured, or a scan was asked for), or the digest is
    /// the one already attempted. The caller must not deploy then.
    ///
    /// The number is the scan's `claim_seq`. No other attempt of the source
    /// ever has it: one claim records at most one attempt, and every claim
    /// has a number of its own. It names the attempt in the deployment
    /// request and to [`Self::release_attempt`].
    ///
    /// The failure count is left alone: the attempt is not a success until
    /// its deployment is asked for ([`Self::record_requested`]).
    pub(crate) async fn mark_attempted(
        &self,
        source: &sources::Model,
        resolved: &ResolvedImage,
    ) -> Result<Option<i64>, ImageAutomationError> {
        let result = still_claimed(
            sources::Entity::update_many()
                .col_expr(
                    sources::Column::LastSeenTag,
                    Expr::value(Some(resolved.tag.clone())),
                )
                .col_expr(
                    sources::Column::LastSeenDigest,
                    Expr::value(Some(resolved.digest.clone())),
                )
                .col_expr(
                    sources::Column::LastAttemptedTag,
                    Expr::value(Some(resolved.tag.clone())),
                )
                .col_expr(
                    sources::Column::LastAttemptedDigest,
                    Expr::value(Some(resolved.digest.clone())),
                )
                // The database's clock, which is the one the resend bound is
                // measured with.
                .col_expr(sources::Column::LastAttemptedAt, Expr::cust("now()"))
                .col_expr(
                    sources::Column::LastAttemptSeq,
                    Expr::value(Some(source.claim_seq)),
                )
                .col_expr(
                    sources::Column::LastAttemptSettledAt,
                    Expr::value(None::<chrono::DateTime<chrono::Utc>>),
                )
                .col_expr(
                    sources::Column::LastAttemptResentAt,
                    Expr::value(None::<chrono::DateTime<chrono::Utc>>),
                ),
            source,
        )
        .filter(Expr::cust_with_values(
            "last_attempted_digest IS DISTINCT FROM $1",
            [resolved.digest.clone()],
        ))
        .exec(self.db.as_ref())
        .await
        .map_err(ImageAutomationError::database(
            "mark the digest as attempted",
        ))?;
        Ok((result.rows_affected == 1).then_some(source.claim_seq))
    }

    /// The attempt's deployment was asked for, or the environment already
    /// runs it: the scan succeeded. With `settled`, the attempt needs
    /// nothing more (nothing was queued for it), so it is never sent again.
    ///
    /// Matched on the attempt, not on the claim: the request is already
    /// queued, and a claim taken meanwhile does not undo that.
    pub(crate) async fn record_requested(
        &self,
        source: &sources::Model,
        attempt: i64,
        settled: bool,
    ) -> Result<(), ImageAutomationError> {
        let mut update = sources::Entity::update_many()
            .col_expr(
                sources::Column::LastScanAt,
                Expr::value(Some(chrono::Utc::now())),
            )
            .col_expr(
                sources::Column::LastScanStatus,
                Expr::value(Some(STATUS_OK.to_string())),
            )
            .col_expr(sources::Column::LastScanError, Expr::value(None::<String>))
            .col_expr(sources::Column::ConsecutiveFailures, Expr::value(0))
            .filter(sources::Column::Id.eq(source.id))
            .filter(sources::Column::LastAttemptSeq.eq(attempt));
        if settled {
            update = update.col_expr(sources::Column::LastAttemptSettledAt, Expr::cust("now()"));
        }
        update
            .exec(self.db.as_ref())
            .await
            .map_err(ImageAutomationError::database(
                "store that the deployment was asked for",
            ))?;
        Ok(())
    }

    /// There is an image to deploy and `reason` it is not deployed now. The
    /// attempt was given back before, so a later scan decides again; that
    /// scan is soon even for a source that is read once a day.
    pub(crate) async fn record_held(
        &self,
        source: &sources::Model,
        reason: &str,
    ) -> Result<bool, ImageAutomationError> {
        let result = still_claimed(
            sources::hold(sources::Entity::update_many(), reason),
            source,
        )
        .exec(self.db.as_ref())
        .await
        .map_err(ImageAutomationError::database(
            "store why the image is held back",
        ))?;
        Ok(result.rows_affected == 1)
    }

    /// Undo [`Self::mark_attempted`] after the deployment could not be
    /// queued, so the next scan tries the digest again. Restores what the
    /// source held before, and only while the attempt is still this one.
    ///
    /// The attempt is recognised by its number, not by the configuration
    /// generation or the claim: saving another interval meanwhile changes
    /// the generation and keeps the attempt, which would otherwise stay
    /// recorded for a deployment nobody queued. Following another image, or
    /// asking for a redeploy, clears the attempt, and then there is nothing
    /// to release; and a later attempt, of the same digest or another, has a
    /// number of its own and is not this one's to release.
    pub(crate) async fn release_attempt(
        &self,
        source: &sources::Model,
        attempt: i64,
    ) -> Result<(), ImageAutomationError> {
        sources::Entity::update_many()
            .col_expr(
                sources::Column::LastAttemptedTag,
                Expr::value(source.last_attempted_tag.clone()),
            )
            .col_expr(
                sources::Column::LastAttemptedDigest,
                Expr::value(source.last_attempted_digest.clone()),
            )
            .col_expr(
                sources::Column::LastAttemptedAt,
                Expr::value(source.last_attempted_at),
            )
            .col_expr(
                sources::Column::LastAttemptSeq,
                Expr::value(source.last_attempt_seq),
            )
            .col_expr(
                sources::Column::LastAttemptSettledAt,
                Expr::value(source.last_attempt_settled_at),
            )
            .col_expr(
                sources::Column::LastAttemptResentAt,
                Expr::value(source.last_attempt_resent_at),
            )
            .filter(sources::Column::Id.eq(source.id))
            .filter(sources::Column::LastAttemptSeq.eq(attempt))
            .exec(self.db.as_ref())
            .await
            .map_err(ImageAutomationError::database(
                "release the attempted digest",
            ))?;
        Ok(())
    }

    /// Take the one chance to send again the deployment request of the
    /// source's attempt: it was recorded at least `after` ago, no deployment
    /// was created for it, and it was not sent a second time before. Returns
    /// whether this scan took it.
    ///
    /// A request is lost when the process stops between recording the
    /// attempt and queueing it, or when the queue is the in-memory one and
    /// the process restarts before the consumer got to it. One that is only
    /// late is not harmed by the second: the consumer creates one deployment
    /// per attempt.
    pub(crate) async fn claim_resend(
        &self,
        source: &sources::Model,
        after: Duration,
    ) -> Result<bool, ImageAutomationError> {
        let Some(attempt) = source.last_attempt_seq else {
            return Ok(false);
        };
        let seconds = i64::try_from(after.as_secs()).unwrap_or(i64::MAX / 2);
        let result = still_claimed(
            sources::Entity::update_many()
                .col_expr(sources::Column::LastAttemptResentAt, Expr::cust("now()")),
            source,
        )
        .filter(sources::Column::LastAttemptSeq.eq(attempt))
        .filter(sources::Column::LastAttemptSettledAt.is_null())
        .filter(sources::Column::LastAttemptResentAt.is_null())
        .filter(Expr::cust_with_values(
            "last_attempted_at <= now() - $1 * interval '1 second'",
            [seconds],
        ))
        .exec(self.db.as_ref())
        .await
        .map_err(ImageAutomationError::database(
            "take the second send of a deployment request",
        ))?;
        Ok(result.rows_affected == 1)
    }

    /// The source's attempt has no deployment yet and is not `after` old:
    /// scan again when it is, if the next scan is later than that. Never
    /// before the registry's own wait has passed.
    pub(crate) async fn scan_when_lost(
        &self,
        source: &sources::Model,
        after: Duration,
    ) -> Result<(), ImageAutomationError> {
        let seconds = i64::try_from(after.as_secs()).unwrap_or(i64::MAX / 2);
        still_claimed(
            sources::Entity::update_many().col_expr(
                sources::Column::NextScanAt,
                Expr::cust_with_values(
                    "LEAST(next_scan_at, GREATEST(last_attempted_at + $1 * interval '1 second', \
                     registry_wait_until))",
                    [seconds],
                ),
            ),
            source,
        )
        .filter(sources::Column::LastAttemptSettledAt.is_null())
        .filter(sources::Column::LastAttemptResentAt.is_null())
        .exec(self.db.as_ref())
        .await
        .map_err(ImageAutomationError::database(
            "schedule the scan that sends a lost request again",
        ))?;
        Ok(())
    }

    /// Give back the chance [`Self::claim_resend`] took, after the second
    /// send could not be queued either.
    pub(crate) async fn release_resend(
        &self,
        source: &sources::Model,
        attempt: i64,
    ) -> Result<(), ImageAutomationError> {
        sources::Entity::update_many()
            .col_expr(
                sources::Column::LastAttemptResentAt,
                Expr::value(None::<chrono::DateTime<chrono::Utc>>),
            )
            .filter(sources::Column::Id.eq(source.id))
            .filter(sources::Column::LastAttemptSeq.eq(attempt))
            .filter(sources::Column::LastAttemptSettledAt.is_null())
            .exec(self.db.as_ref())
            .await
            .map_err(ImageAutomationError::database(
                "give back the second send of a deployment request",
            ))?;
        Ok(())
    }

    /// Store a failed scan and when to try again. Returns how many
    /// scans in a row have failed now, or `None` when nothing was stored: the
    /// scan no longer holds its claim, so a slow scan's failure never
    /// replaces what a newer scan found.
    pub(crate) async fn record_failure(
        &self,
        source: &sources::Model,
        message: &str,
        retry_in: Duration,
    ) -> Result<Option<i32>, ImageAutomationError> {
        let now = chrono::Utc::now();
        let message: String = message
            .chars()
            .filter(|character| !character.is_control())
            .take(MAX_STORED_ERROR_CHARS)
            .collect();
        let result = still_claimed(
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
                .col_expr(sources::Column::NextScanAt, after_wait(retry_in)),
            source,
        )
        .exec_with_returning(self.db.as_ref())
        .await
        .map_err(ImageAutomationError::database("store the scan failure"))?;
        Ok(result
            .into_iter()
            .next()
            .map(|source| source.consecutive_failures))
    }

    /// A registry asked the scan of `source` to wait: no source on that host
    /// is scanned before `wait` has passed, and each of them remembers until
    /// when, so that nothing written meanwhile cuts the wait short: a shorter
    /// interval ([`Self::bring_forward`]), a failure's own backoff, a scan
    /// somebody asked for, or resuming a source that was paused when the
    /// registry said so. Never brings a scan forward.
    ///
    /// Applies only while the scan still holds its claim, like every other
    /// result, and returns whether it did. An answer that arrives after a
    /// newer scan of the same source talked to the registry is older than
    /// what that scan learned.
    pub(crate) async fn defer_registry(
        &self,
        source: &sources::Model,
        wait: Duration,
    ) -> Result<bool, ImageAutomationError> {
        let seconds = i64::try_from(wait.as_secs()).unwrap_or(i64::MAX / 2);
        // `GREATEST` ignores a NULL, so a source never told to wait takes
        // this one, and a longer wait already recorded stays.
        let result = self
            .db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                r#"
UPDATE environment_image_sources t
SET registry_wait_until = GREATEST(t.registry_wait_until, now() + $2 * interval '1 second'),
    next_scan_at = GREATEST(t.next_scan_at, now() + $2 * interval '1 second')
WHERE t.registry_host = $1
  AND EXISTS (
      SELECT 1 FROM environment_image_sources claimed
      WHERE claimed.id = $3 AND claimed.generation = $4 AND claimed.claim_seq = $5
  )
"#,
                [
                    source.registry_host.clone().into(),
                    seconds.into(),
                    source.id.into(),
                    source.generation.into(),
                    source.claim_seq.into(),
                ],
            ))
            .await
            .map_err(ImageAutomationError::database(
                "defer the sources of a rate-limited registry",
            ))?;
        Ok(result.rows_affected() > 0)
    }

    /// A claimed source was not scanned because its registry asked this
    /// process to wait: scan it when the wait ends, not one whole interval
    /// after the claim.
    pub(crate) async fn wait_out_registry(
        &self,
        source: &sources::Model,
        wait: Duration,
    ) -> Result<(), ImageAutomationError> {
        let seconds = i64::try_from(wait.as_secs()).unwrap_or(i64::MAX / 2);
        still_claimed(
            sources::Entity::update_many()
                .col_expr(
                    sources::Column::RegistryWaitUntil,
                    Expr::cust_with_values(
                        "GREATEST(registry_wait_until, now() + $1 * interval '1 second')",
                        [seconds],
                    ),
                )
                .col_expr(
                    sources::Column::NextScanAt,
                    Expr::cust_with_values(
                        "GREATEST(registry_wait_until, now() + $1 * interval '1 second')",
                        [seconds],
                    ),
                ),
            source,
        )
        .exec(self.db.as_ref())
        .await
        .map_err(ImageAutomationError::database(
            "schedule the scan for the end of the registry's wait",
        ))?;
        Ok(())
    }

    /// What the environment runs, and whether another deployment is on its
    /// way to replace it. Read after the attempt is recorded: from then on a
    /// deployment request of an older attempt creates nothing, and one that
    /// was being created while the attempt was recorded is committed by the
    /// time that statement returns (the consumer holds the source's row), so
    /// what is outstanding here is all there will be.
    pub(crate) async fn rollout_state(
        &self,
        source: &sources::Model,
    ) -> Result<RolloutState, ImageAutomationError> {
        // One statement, so both answers are of the same moment. Read one
        // after the other, a deployment that became the current one and
        // finished in between would be missed by both: the image read
        // first would be the one it replaced, nothing would look
        // outstanding, and the image the registry serves would be recorded
        // as running while the other one is.
        let state = RolloutRow::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            r#"
SELECT current.image_name AS current_image,
       EXISTS (
           SELECT 1
           FROM deployments other
           WHERE other.project_id = environment.project_id
             AND other.environment_id = environment.id
             AND other.state = ANY($3)
             AND other.id IS DISTINCT FROM environment.current_deployment_id
       ) AS outstanding
FROM environments environment
LEFT JOIN deployments current
       ON current.id = environment.current_deployment_id
      AND current.project_id = environment.project_id
      AND current.environment_id = environment.id
WHERE environment.id = $1
  AND environment.project_id = $2
  AND environment.deleted_at IS NULL
"#,
            [
                source.environment_id.into(),
                source.project_id.into(),
                IN_FLIGHT_DEPLOYMENT_STATES
                    .iter()
                    .map(|state| (*state).to_string())
                    .collect::<Vec<_>>()
                    .into(),
            ],
        ))
        .one(self.db.as_ref())
        .await
        .map_err(ImageAutomationError::database(
            "read what the environment runs and what is on its way",
        ))?
        .ok_or(ImageAutomationError::EnvironmentNotFound {
            project_id: source.project_id,
            environment_id: source.environment_id,
        })?;
        Ok(RolloutState {
            current_image: state.current_image,
            outstanding: state.outstanding,
        })
    }

    /// Why the image must not be deployed to the environment now, if so
    /// ([`sources::deployment_hold`]).
    pub(crate) async fn deployment_hold(
        &self,
        source: &sources::Model,
    ) -> Result<Option<String>, ImageAutomationError> {
        sources::deployment_hold(self.db.as_ref(), source)
            .await
            .map_err(ImageAutomationError::database(
                "look for work in progress in the environment",
            ))
    }

    /// The names of the source's project and environment.
    pub(crate) async fn names(
        &self,
        source: &sources::Model,
    ) -> Result<(String, String), ImageAutomationError> {
        let project = self.project(source.project_id).await?;
        let environment = self
            .environment(source.project_id, source.environment_id)
            .await?;
        Ok((project.name, environment.name))
    }

    /// Refuse to deploy `image` to a protected environment while second-person
    /// approvals are on (ADR-136), as a push to a branch is never deployed
    /// there: nobody is behind a scan who could ask for an approval, and one
    /// given to a source would stand for images nobody has seen. Following an
    /// image there is allowed, since it has no other effect.
    ///
    /// Read without a lock, to say why on the source. What decides is the same
    /// check under the environment's lock where the deployment is created.
    pub(crate) async fn refuse_unapproved(
        &self,
        source: &sources::Model,
        image: &str,
    ) -> Result<(), ImageAutomationError> {
        let environment = self
            .environment(source.project_id, source.environment_id)
            .await?;
        if !environment.protected {
            return Ok(());
        }
        let approvals_on =
            approval_settings::Entity::find_by_id(approval_settings::SETTINGS_ROW_ID)
                .one(self.db.as_ref())
                .await
                .map_err(ImageAutomationError::database("read the approval settings"))?
                .is_some_and(|settings| settings.enabled);
        if approvals_on {
            return Err(ImageAutomationError::NeedsSecondPerson {
                project_id: source.project_id,
                environment_id: source.environment_id,
                environment_name: environment.name,
                image: image.to_string(),
            });
        }
        Ok(())
    }

    /// Refuse to ask for the deployment of `image`, which `tag` names now, when
    /// it may not run in this environment, to say why on the source. The
    /// deployment itself is asked about again when it starts.
    pub(crate) async fn refuse_disallowed(
        &self,
        source: &sources::Model,
        image: &str,
        tag: &str,
    ) -> Result<(), ImageAutomationError> {
        let scope = temps_core::WorkloadSourceScope {
            project_id: Some(source.project_id),
            environment_id: Some(source.environment_id),
        };
        let requested = temps_core::WorkloadSource::Image {
            reference: image.to_string(),
            role: temps_core::ImageRole::Application,
        };
        let repository = ImageRepository::from_parts(&source.registry_host, &source.repository);
        let followed = temps_core::FollowedImage {
            reference: image.to_string(),
            follows: format!("{}:{tag}", repository.name()),
        };
        let answer = async {
            self.workload_sources.check(scope, &[requested]).await?;
            self.workload_sources
                .check_followed_image(scope, &followed)
                .await
        };
        answer
            .await
            .map_err(|refusal| ImageAutomationError::SourceRefused {
                project_id: source.project_id,
                environment_id: source.environment_id,
                image: image.to_string(),
                source: refusal,
            })
    }

    /// What the environment runs now and what a new deployment of it should
    /// run with. The project's saved image runtime wins; without one, the
    /// command and health-check path of the current deployment carry over, so
    /// an automated deployment changes the image and nothing else.
    pub(crate) async fn deployment_target(
        &self,
        source: &sources::Model,
    ) -> Result<DeploymentTarget, ImageAutomationError> {
        let project = self.project(source.project_id).await?;
        refuse_undeployable_project(&project)?;
        let environment = self
            .environment(source.project_id, source.environment_id)
            .await?;

        let current = match environment.current_deployment_id {
            Some(deployment_id) => deployments::Entity::find_by_id(deployment_id)
                .filter(deployments::Column::ProjectId.eq(source.project_id))
                .filter(deployments::Column::EnvironmentId.eq(source.environment_id))
                .one(self.db.as_ref())
                .await
                .map_err(ImageAutomationError::database(
                    "load the environment's current deployment",
                ))?,
            None => None,
        };
        let current_image = current
            .as_ref()
            .and_then(|deployment| deployment.image_name.clone());

        if let Some(PresetConfig::Dockerfile(config)) = &project.preset_config {
            if let Some(runtime) = &config.image_runtime {
                return Ok(DeploymentTarget {
                    current_image,
                    health_check_path: runtime.health_check_path.clone(),
                    command: runtime.command.clone(),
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
        })
    }

    // ------------------------------------------------------------------
    // Lookups
    // ------------------------------------------------------------------

    /// Apply a shorter interval to the scan that is already scheduled: it
    /// happens no later than one new interval from now. The scheduled time
    /// was computed from the old interval (or from a failure backoff that
    /// grew out of it), so without this a source changed from daily to every
    /// minute would still wait out the day.
    ///
    /// It never moves a scan later, and never to before the time a
    /// rate-limited registry asked callers to wait until
    /// ([`Self::defer_registry`]). The caller does not use it for a longer
    /// interval: the next claim applies that one.
    async fn bring_forward<C: ConnectionTrait>(
        connection: &C,
        source_id: i32,
    ) -> Result<sources::Model, ImageAutomationError> {
        const OPERATION: &str = "apply the image source's shorter interval";
        // `GREATEST` ignores a NULL `registry_wait_until`.
        sources::Model::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            r#"
UPDATE environment_image_sources
SET next_scan_at = LEAST(
    next_scan_at,
    GREATEST(now() + interval_seconds * interval '1 second', registry_wait_until)
)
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

    /// A source that starts following a registry takes the wait that
    /// registry already asked its other sources for, so its first scan
    /// happens when the wait ends: not during it, and not one whole interval
    /// after a claim that could not scan.
    async fn inherit_registry_wait<C: ConnectionTrait>(
        connection: &C,
        source: sources::Model,
    ) -> Result<sources::Model, ImageAutomationError> {
        let waited = sources::Model::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            r#"
UPDATE environment_image_sources s
SET registry_wait_until = host.wait_until,
    next_scan_at = GREATEST(s.next_scan_at, host.wait_until)
FROM (
    SELECT max(registry_wait_until) AS wait_until
    FROM environment_image_sources
    WHERE registry_host = $2 AND id <> $1 AND registry_wait_until > now()
) host
WHERE s.id = $1 AND host.wait_until IS NOT NULL
RETURNING s.*
"#,
            [source.id.into(), source.registry_host.clone().into()],
        ))
        .one(connection)
        .await
        .map_err(ImageAutomationError::database(
            "apply the registry's wait to the image source",
        ))?;
        Ok(waited.unwrap_or(source))
    }

    /// Make the source due by the database's clock, or when the wait its
    /// registry asked for ends, and return the row.
    async fn make_due<C: ConnectionTrait>(
        connection: &C,
        source_id: i32,
    ) -> Result<sources::Model, ImageAutomationError> {
        sources::Entity::update_many()
            .col_expr(sources::Column::NextScanAt, due_now())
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

    async fn project(&self, project_id: i32) -> Result<projects::Model, ImageAutomationError> {
        projects::Entity::find_by_id(project_id)
            .filter(projects::Column::IsDeleted.eq(false))
            .one(self.db.as_ref())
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

/// Narrow a scan's write to the claim the scan holds: the configuration it
/// read (`generation`) and the claim it was given (`claim_seq`). When either
/// has moved on, the write matches nothing.
fn still_claimed(
    update: sea_orm::UpdateMany<sources::Entity>,
    source: &sources::Model,
) -> sea_orm::UpdateMany<sources::Entity> {
    update
        .filter(sources::Column::Id.eq(source.id))
        .filter(sources::Column::Generation.eq(source.generation))
        .filter(sources::Column::ClaimSeq.eq(source.claim_seq))
}

/// `wait` from now by the database's clock, and not before the time the
/// source's registry asked callers to wait until. `GREATEST` ignores a NULL.
fn after_wait(wait: Duration) -> sea_orm::sea_query::SimpleExpr {
    let seconds = i64::try_from(wait.as_secs()).unwrap_or(i64::MAX / 2);
    Expr::cust_with_values(
        "GREATEST(now() + $1 * interval '1 second', registry_wait_until)",
        [seconds],
    )
}

/// Now by the database's clock, or when the wait the source's registry asked
/// for ends.
fn due_now() -> sea_orm::sea_query::SimpleExpr {
    Expr::cust("GREATEST(now(), registry_wait_until)")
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
