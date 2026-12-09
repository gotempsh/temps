// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Experiments: definition, start and stop (ADR-126 D7).
//!
//! An experiment compares the variants of one flag. Starting it raises the
//! flag's exposure sample rate to the experiment's (keeping the previous
//! rate to restore when it ends) and registers it with the
//! [`ExposureRecorder`], so ingest starts recording which variant each
//! visitor saw first. Flags are only ever changed through [`FlagService`],
//! which validates and invalidates its delivery cache.

use std::collections::HashSet;
use std::sync::Arc;

use chrono::{DateTime, Duration, SubsecRound, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Set, TransactionTrait,
};
use temps_analytics_funnels::goals::{AnalyticsGoalError, AnalyticsGoalService};
use temps_entities::{environments, experiments, feature_flags, funnels};
use temps_flags::services::flag_service::{
    parse_rules, parse_variants, SetEnvironmentValue, SetRules, UpdateFlag,
};
use temps_flags::FlagError;
use tracing::{info, warn};

use super::exposure::ExposureRecorder;
use super::flags::ExperimentFlags;
use super::types::*;
use crate::common::{normalize_page, statement, Binds, StorageProfile};
use crate::error::InsightsError;

pub const MAX_VARIANTS: usize = 10;
pub const MAX_SECONDARY_GOALS: usize = 5;
pub const DEFAULT_PLANNED_DAYS: i32 = 14;
pub const MAX_PLANNED_DAYS: i32 = 90;
const MAX_NAME_LEN: usize = 200;
const MAX_TEXT_LEN: usize = 2_000;
/// How long a stop holds its claim before another may take it over, for a
/// process that died mid-stop.
pub(super) const STOP_CLAIM_SECS: i64 = 300;

/// A stop's hold on its experiment: the `stop_claimed_at` it last wrote.
/// Every write the stop makes is conditional on that value still being
/// there, and the stop renews it before each flag change, so a stop whose
/// claim expired and was taken over by another stop finds out and stops
/// instead of overwriting the newer stop's work.
#[derive(Debug, Clone, Copy)]
struct StopClaim {
    /// The value in `stop_claimed_at`, at the database's microsecond
    /// precision so it compares equal.
    at: DateTime<Utc>,
    /// The caller's `now` when it claimed, and when that was by the
    /// monotonic clock: a renewal moves the claim forward by the time
    /// spent, on the caller's clock.
    claimed: DateTime<Utc>,
    started: std::time::Instant,
}

impl StopClaim {
    fn new(now: DateTime<Utc>) -> Self {
        let at = now.trunc_subsecs(6);
        Self {
            at,
            claimed: at,
            started: std::time::Instant::now(),
        }
    }

    /// The value a renewal writes: later than the current one.
    fn next(&self) -> DateTime<Utc> {
        let elapsed =
            Duration::from_std(self.started.elapsed()).unwrap_or_else(|_| Duration::zero());
        let next = (self.claimed + elapsed).trunc_subsecs(6);
        if next > self.at {
            next
        } else {
            self.at + Duration::microseconds(1)
        }
    }
}

/// What a stop sets out to do, recorded when it claims the experiment.
/// How a stop ends an experiment.
#[derive(Debug, Clone)]
pub struct StopIntent {
    /// `stopped` (early) or `completed`.
    pub outcome: ExperimentStatus,
    pub reason: Option<String>,
    /// Serve the control in every environment.
    pub serve_control: bool,
    /// What ends it; `None` (a resumed stop) keeps what the first attempt
    /// recorded.
    pub by: Option<EndedBy>,
}

/// What ends an experiment, recorded on it when the stop claims it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndedBy {
    /// A user, by hand.
    User(i32),
    /// The safety check's automatic stop.
    SafetyCheck,
    /// Its planned end.
    PlannedEnd,
}

impl EndedBy {
    fn source(self) -> ExperimentStopSource {
        match self {
            Self::User(_) => ExperimentStopSource::User,
            Self::SafetyCheck => ExperimentStopSource::SafetyCheck,
            Self::PlannedEnd => ExperimentStopSource::PlannedEnd,
        }
    }

    fn user(self) -> Option<i32> {
        match self {
            Self::User(id) => Some(id),
            Self::SafetyCheck | Self::PlannedEnd => None,
        }
    }
}

pub struct ExperimentService {
    pub(super) db: Arc<DatabaseConnection>,
    pub(super) flags: Arc<dyn ExperimentFlags>,
    pub(super) goals: Arc<AnalyticsGoalService>,
    pub(super) funnels: Arc<temps_analytics_funnels::services::FunnelService>,
    pub(super) recorder: Arc<ExposureRecorder>,
    pub(super) storage: StorageProfile,
}

/// A definition as it will be stored, validated as a whole.
#[derive(Debug, Clone, PartialEq)]
pub struct Definition {
    pub name: String,
    pub hypothesis: Option<String>,
    pub control_variant: String,
    pub variants: Vec<String>,
    pub primary_goal_id: Option<i32>,
    pub primary_funnel_id: Option<i32>,
    pub secondary_goal_ids: Vec<i32>,
    pub exposure_sample_rate: f64,
    pub planned_days: i32,
}

/// The name of a run-again copy: "Checkout (2)", then "Checkout (3)" for
/// a copy of the copy, kept within [`MAX_NAME_LEN`].
pub fn run_again_name(name: &str) -> String {
    let trimmed = name.trim();
    let (base, n) = match trimmed
        .strip_suffix(')')
        .and_then(|rest| rest.rsplit_once(" ("))
    {
        Some((base, digits))
            if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) =>
        {
            (
                base,
                digits.parse::<u32>().map_or(2, |n| n.saturating_add(1)),
            )
        }
        _ => (trimmed, 2),
    };
    let suffix = format!(" ({n})");
    let room = MAX_NAME_LEN.saturating_sub(suffix.len());
    let mut cut = base.len().min(room);
    while !base.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{suffix}", &base[..cut])
}

/// A stop that no longer holds its claim: it was paused past
/// [`STOP_CLAIM_SECS`] and another stop took the experiment over.
fn lost_claim(project_id: i32, experiment_id: i32) -> InsightsError {
    InsightsError::Conflict {
        project_id,
        message: format!(
            "the stop of experiment {experiment_id} lost its claim to another stop, or the \
             experiment changed while it was being stopped; this stop made no further change"
        ),
    }
}

/// Map a flag error onto this crate's, keeping its message.
pub fn flag_error(project_id: i32, error: FlagError) -> InsightsError {
    match error {
        FlagError::NotFound { key, .. } => InsightsError::ResourceNotFound {
            project_id,
            resource: "Flag",
            id: key,
        },
        FlagError::StaleWrite { .. } | FlagError::ArchivedKey { .. } => InsightsError::Conflict {
            project_id,
            message: error.to_string(),
        },
        FlagError::Validation { .. }
        | FlagError::ValueTypeMismatch { .. }
        | FlagError::InvalidValueType { .. } => {
            InsightsError::validation(project_id, error.to_string())
        }
        other => InsightsError::Dependency {
            project_id,
            service: "feature flags",
            operation: "change the experiment's flag".into(),
            reason: other.to_string(),
        },
    }
}

/// Check a definition against the flag's declared variants. Existence of
/// goals and funnels is checked separately, against the database.
pub fn validate_definition(
    project_id: i32,
    definition: &Definition,
    flag_variants: &[String],
) -> Result<(), InsightsError> {
    let invalid = |message: String| Err(InsightsError::validation(project_id, message));
    let name = definition.name.trim();
    if name.is_empty() || name.len() > MAX_NAME_LEN {
        return invalid(format!("name must be 1 to {MAX_NAME_LEN} characters"));
    }
    if definition
        .hypothesis
        .as_ref()
        .is_some_and(|h| h.len() > MAX_TEXT_LEN)
    {
        return invalid(format!(
            "hypothesis must be at most {MAX_TEXT_LEN} characters"
        ));
    }
    if flag_variants.is_empty() {
        return invalid(
            "the flag declares no variants; add variants to the flag first".to_string(),
        );
    }
    if !(2..=MAX_VARIANTS).contains(&definition.variants.len()) {
        return invalid(format!(
            "an experiment compares 2 to {MAX_VARIANTS} variants; got {}",
            definition.variants.len()
        ));
    }
    let mut seen = HashSet::new();
    for variant in &definition.variants {
        if !seen.insert(variant) {
            return invalid(format!("variant '{variant}' is listed twice"));
        }
        if !flag_variants.contains(variant) {
            return invalid(format!(
                "variant '{variant}' is not declared on the flag (declared: {})",
                flag_variants.join(", ")
            ));
        }
    }
    if !definition.variants.contains(&definition.control_variant) {
        return invalid(format!(
            "control variant '{}' must be one of the compared variants",
            definition.control_variant
        ));
    }
    match (definition.primary_goal_id, definition.primary_funnel_id) {
        (Some(_), None) | (None, Some(_)) => {}
        _ => {
            return invalid(
                "set exactly one primary metric: primary_goal_id or primary_funnel_id".into(),
            )
        }
    }
    if definition.secondary_goal_ids.len() > MAX_SECONDARY_GOALS {
        return invalid(format!(
            "at most {MAX_SECONDARY_GOALS} secondary goals; got {}",
            definition.secondary_goal_ids.len()
        ));
    }
    let unique: HashSet<_> = definition.secondary_goal_ids.iter().collect();
    if unique.len() != definition.secondary_goal_ids.len()
        || definition
            .primary_goal_id
            .is_some_and(|g| unique.contains(&g))
    {
        return invalid("secondary goals must be distinct and not the primary goal".into());
    }
    if !(definition.exposure_sample_rate > 0.0 && definition.exposure_sample_rate <= 1.0) {
        return invalid(format!(
            "exposure_sample_rate must be greater than 0 and at most 1; got {}",
            definition.exposure_sample_rate
        ));
    }
    if !(1..=MAX_PLANNED_DAYS).contains(&definition.planned_days) {
        return invalid(format!(
            "planned_days must be 1 to {MAX_PLANNED_DAYS}; got {}",
            definition.planned_days
        ));
    }
    Ok(())
}

/// Stored replaced rules, decoded; an unreadable value reads as none.
fn replaced(model: &experiments::Model) -> Vec<ReplacedEnvironment> {
    model
        .replaced_rules
        .clone()
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default()
}

pub fn to_response(model: experiments::Model, flag_key: String) -> ExperimentResponse {
    let replaced_rules = replaced(&model);
    ExperimentResponse {
        results_path: format!(
            "/projects/{}/experiments/{}/results",
            model.project_id, model.id
        ),
        status: ExperimentStatus::parse(&model.status).unwrap_or(ExperimentStatus::Stopped),
        id: model.id,
        project_id: model.project_id,
        flag_id: model.flag_id,
        flag_key,
        name: model.name,
        hypothesis: model.hypothesis,
        control_variant: model.control_variant,
        variants: model.variants,
        primary_goal_id: model.primary_goal_id,
        primary_funnel_id: model.primary_funnel_id,
        secondary_goal_ids: model.secondary_goal_ids,
        exposure_sample_rate: model.exposure_sample_rate,
        previous_exposure_sample_rate: model.previous_exposure_sample_rate,
        planned_days: model.planned_days,
        started_at: model.started_at,
        ends_at: model.ends_at,
        stopped_at: model.stopped_at,
        stop_reason: model.stop_reason,
        stop_serve_control: model.stop_serve_control,
        stop_source: model
            .stop_source
            .as_deref()
            .and_then(ExperimentStopSource::parse),
        stopped_by: model.stopped_by,
        breach_notified_at: model.breach_notified_at,
        safety_checked_at: model.safety_checked_at,
        replaced_rules: Some(replaced_rules),
        created_at: model.created_at,
        updated_at: model.updated_at,
    }
}

impl ExperimentService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        flags: Arc<dyn ExperimentFlags>,
        goals: Arc<AnalyticsGoalService>,
        funnels: Arc<temps_analytics_funnels::services::FunnelService>,
        recorder: Arc<ExposureRecorder>,
        storage: StorageProfile,
    ) -> Self {
        Self {
            db,
            flags,
            goals,
            funnels,
            recorder,
            storage,
        }
    }

    pub fn recorder(&self) -> &ExposureRecorder {
        &self.recorder
    }

    /// Load the running experiments at startup.
    pub async fn refresh_running_now(&self) {
        self.refresh_running().await;
    }

    /// Reload what ingest records; failures are logged, the next refresh
    /// (at most five minutes later) heals them.
    pub(super) async fn refresh_running(&self) {
        if let Err(e) = self.recorder.refresh(self.db.as_ref()).await {
            warn!(error = %e, "Failed to refresh running experiments; retrying on the next tick");
        }
    }

    /// The experiment and its flag's key.
    pub async fn load(
        &self,
        project_id: i32,
        experiment_id: i32,
    ) -> Result<(experiments::Model, String), InsightsError> {
        let found = experiments::Entity::find_by_id(experiment_id)
            .filter(experiments::Column::ProjectId.eq(project_id))
            .find_also_related(feature_flags::Entity)
            .one(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                format!("load experiment {experiment_id}"),
            ))?;
        match found {
            Some((model, Some(flag))) => Ok((model, flag.key)),
            _ => Err(InsightsError::ResourceNotFound {
                project_id,
                resource: "Experiment",
                id: experiment_id.to_string(),
            }),
        }
    }

    pub async fn get(
        &self,
        project_id: i32,
        experiment_id: i32,
    ) -> Result<ExperimentResponse, InsightsError> {
        let (model, key) = self.load(project_id, experiment_id).await?;
        Ok(to_response(model, key))
    }

    pub async fn list(
        &self,
        project_id: i32,
        query: &ExperimentListQuery,
    ) -> Result<ExperimentListResponse, InsightsError> {
        let (page, page_size) = normalize_page(query.page, query.page_size);
        let mut select =
            experiments::Entity::find().filter(experiments::Column::ProjectId.eq(project_id));
        if let Some(status) = query.status {
            select = select.filter(experiments::Column::Status.eq(status.as_str()));
        }
        let total = select
            .clone()
            .count(self.db.as_ref())
            .await
            .map_err(InsightsError::db(project_id, "count experiments"))?;
        let rows = select
            .find_also_related(feature_flags::Entity)
            .order_by_desc(experiments::Column::CreatedAt)
            .order_by_desc(experiments::Column::Id)
            .offset((page - 1) * page_size)
            .limit(page_size)
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(project_id, "list experiments"))?;
        if rows.is_empty() {
            crate::common::ensure_project(self.db.as_ref(), project_id).await?;
        }
        Ok(ExperimentListResponse {
            items: rows
                .into_iter()
                .filter_map(|(model, flag)| Some(to_response(model, flag?.key)))
                .collect(),
            total,
            page,
            page_size,
        })
    }

    /// The flag's declared variant keys, refusing an archived flag.
    async fn flag_variants(
        &self,
        project_id: i32,
        flag_key: &str,
    ) -> Result<(feature_flags::Model, Vec<String>), InsightsError> {
        let flag = self
            .flags
            .get(project_id, flag_key)
            .await
            .map_err(|e| flag_error(project_id, e))?
            .flag;
        if flag.archived_at.is_some() {
            return Err(InsightsError::Conflict {
                project_id,
                message: format!("flag '{flag_key}' is archived; restore it to experiment on it"),
            });
        }
        let variants = parse_variants(&flag).into_iter().map(|v| v.key).collect();
        Ok((flag, variants))
    }

    /// Goals and funnel named by a definition exist in the project.
    async fn check_metrics(
        &self,
        project_id: i32,
        definition: &Definition,
    ) -> Result<(), InsightsError> {
        for goal_id in definition
            .primary_goal_id
            .iter()
            .chain(definition.secondary_goal_ids.iter())
        {
            self.goals
                .get(project_id, *goal_id)
                .await
                .map_err(|e| match e {
                    AnalyticsGoalError::NotFound { .. } => InsightsError::ResourceNotFound {
                        project_id,
                        resource: "Goal",
                        id: goal_id.to_string(),
                    },
                    other => InsightsError::Dependency {
                        project_id,
                        service: "analytics goals",
                        operation: format!("load goal {goal_id}"),
                        reason: other.to_string(),
                    },
                })?;
        }
        if let Some(funnel_id) = definition.primary_funnel_id {
            let found = funnels::Entity::find_by_id(funnel_id)
                .filter(funnels::Column::ProjectId.eq(project_id))
                .one(self.db.as_ref())
                .await
                .map_err(InsightsError::db(
                    project_id,
                    format!("load funnel {funnel_id}"),
                ))?;
            if found.is_none() {
                return Err(InsightsError::ResourceNotFound {
                    project_id,
                    resource: "Funnel",
                    id: funnel_id.to_string(),
                });
            }
        }
        Ok(())
    }

    pub async fn create(
        &self,
        project_id: i32,
        request: CreateExperimentRequest,
        created_by: Option<i32>,
        now: DateTime<Utc>,
    ) -> Result<ExperimentResponse, InsightsError> {
        // A cookieless visitor lasts one day, so a returning visitor could
        // not be kept on the variant they saw.
        crate::common::ensure_persistent_identity(self.db.as_ref(), project_id, "Experiments")
            .await?;
        let (flag, flag_variants) = self.flag_variants(project_id, &request.flag_key).await?;
        let definition = Definition {
            name: request.name.trim().to_string(),
            hypothesis: request.hypothesis.filter(|h| !h.trim().is_empty()),
            control_variant: request.control_variant,
            variants: request.variants.unwrap_or_else(|| flag_variants.clone()),
            primary_goal_id: request.primary_goal_id,
            primary_funnel_id: request.primary_funnel_id,
            secondary_goal_ids: request.secondary_goal_ids.unwrap_or_default(),
            exposure_sample_rate: request.exposure_sample_rate.unwrap_or(1.0),
            planned_days: request.planned_days.unwrap_or(DEFAULT_PLANNED_DAYS),
        };
        validate_definition(project_id, &definition, &flag_variants)?;
        self.check_metrics(project_id, &definition).await?;
        let model = experiments::ActiveModel {
            project_id: Set(project_id),
            flag_id: Set(flag.id),
            name: Set(definition.name),
            hypothesis: Set(definition.hypothesis),
            status: Set(ExperimentStatus::Draft.as_str().to_string()),
            control_variant: Set(definition.control_variant),
            variants: Set(definition.variants),
            primary_goal_id: Set(definition.primary_goal_id),
            primary_funnel_id: Set(definition.primary_funnel_id),
            secondary_goal_ids: Set(definition.secondary_goal_ids),
            exposure_sample_rate: Set(definition.exposure_sample_rate),
            planned_days: Set(definition.planned_days),
            created_by: Set(created_by),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .map_err(InsightsError::db(project_id, "create experiment"))?;
        info!(
            project_id,
            experiment_id = model.id,
            flag_key = %flag.key,
            "Experiment created"
        );
        Ok(to_response(model, flag.key))
    }

    /// Copy a stopped or completed experiment into a new draft, so it can
    /// be run again. A stop is final: a second run is a new experiment with
    /// its own exposure window, not a resumed one.
    ///
    /// The definition is checked against the flag and metrics as they are
    /// now. What no longer holds (a deleted goal or funnel, a variant the
    /// flag dropped) is left out of the copy and listed in `needs_fixing`
    /// rather than failing: the draft is created, and the edit form shows
    /// what to fix before it can start.
    pub async fn duplicate(
        &self,
        project_id: i32,
        experiment_id: i32,
        created_by: Option<i32>,
        now: DateTime<Utc>,
    ) -> Result<DuplicateExperimentResponse, InsightsError> {
        let (model, flag_key) = self.load(project_id, experiment_id).await?;
        if model.status != ExperimentStatus::Stopped.as_str()
            && model.status != ExperimentStatus::Completed.as_str()
        {
            return Err(InsightsError::Conflict {
                project_id,
                message: format!(
                    "experiment {experiment_id} is {}; only a stopped or completed experiment can \
                     be run again",
                    model.status
                ),
            });
        }
        crate::common::ensure_persistent_identity(self.db.as_ref(), project_id, "Experiments")
            .await?;
        let (flag, flag_variants) = self.flag_variants(project_id, &flag_key).await?;
        let mut needs_fixing = Vec::new();

        let mut variants: Vec<String> = model
            .variants
            .iter()
            .filter(|v| flag_variants.contains(v))
            .cloned()
            .collect();
        for gone in model.variants.iter().filter(|v| !flag_variants.contains(v)) {
            needs_fixing.push(format!(
                "Variant '{gone}' is no longer declared by flag '{flag_key}' and was left out"
            ));
        }
        if variants.len() < 2 {
            variants = flag_variants.clone();
            needs_fixing.push(format!(
                "Fewer than two of the original variants remain; the draft compares every \
                 variant flag '{flag_key}' declares now"
            ));
        }
        let mut control_variant = model.control_variant.clone();
        if !variants.contains(&control_variant) {
            control_variant = variants.first().cloned().unwrap_or_default();
            needs_fixing.push(format!(
                "The control '{}' is gone; '{control_variant}' was picked, choose the control",
                model.control_variant
            ));
        }
        if variants.len() < 2 {
            // The flag itself declares fewer than two variants now.
            return Err(InsightsError::validation(
                project_id,
                format!(
                    "flag '{flag_key}' declares fewer than two variants; add variants to the flag \
                     to run experiment {experiment_id} again"
                ),
            ));
        }

        let goal_exists = |goal_id: i32| async move {
            match self.goals.get(project_id, goal_id).await {
                Ok(_) => Ok(true),
                Err(AnalyticsGoalError::NotFound { .. }) => Ok(false),
                Err(other) => Err(InsightsError::Dependency {
                    project_id,
                    service: "analytics goals",
                    operation: format!("load goal {goal_id}"),
                    reason: other.to_string(),
                }),
            }
        };
        let mut primary_goal_id = model.primary_goal_id;
        if let Some(goal_id) = primary_goal_id {
            if !goal_exists(goal_id).await? {
                primary_goal_id = None;
            }
        }
        let mut primary_funnel_id = model.primary_funnel_id;
        if let Some(funnel_id) = primary_funnel_id {
            let found = funnels::Entity::find_by_id(funnel_id)
                .filter(funnels::Column::ProjectId.eq(project_id))
                .one(self.db.as_ref())
                .await
                .map_err(InsightsError::db(
                    project_id,
                    format!("load funnel {funnel_id}"),
                ))?;
            if found.is_none() {
                primary_funnel_id = None;
            }
        }
        if primary_goal_id.is_none() && primary_funnel_id.is_none() {
            needs_fixing.push(
                "The primary goal or funnel was deleted; pick the metric to measure".to_string(),
            );
        }
        let mut secondary_goal_ids = Vec::with_capacity(model.secondary_goal_ids.len());
        for goal_id in &model.secondary_goal_ids {
            if goal_exists(*goal_id).await? {
                secondary_goal_ids.push(*goal_id);
            } else {
                needs_fixing.push(format!(
                    "Secondary goal {goal_id} was deleted and was left out"
                ));
            }
        }

        let name = run_again_name(&model.name);
        let draft = experiments::ActiveModel {
            project_id: Set(project_id),
            flag_id: Set(flag.id),
            name: Set(name),
            hypothesis: Set(model.hypothesis.clone()),
            status: Set(ExperimentStatus::Draft.as_str().to_string()),
            control_variant: Set(control_variant),
            variants: Set(variants),
            primary_goal_id: Set(primary_goal_id),
            primary_funnel_id: Set(primary_funnel_id),
            secondary_goal_ids: Set(secondary_goal_ids),
            exposure_sample_rate: Set(model.exposure_sample_rate),
            planned_days: Set(model.planned_days),
            created_by: Set(created_by),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .map_err(InsightsError::db(
            project_id,
            format!("copy experiment {experiment_id} into a new draft"),
        ))?;
        info!(
            project_id,
            experiment_id = draft.id,
            copied_from = experiment_id,
            needs_fixing = needs_fixing.len(),
            "Experiment copied into a new draft"
        );
        Ok(DuplicateExperimentResponse {
            experiment: to_response(draft, flag.key),
            needs_fixing,
        })
    }

    /// Change a draft.
    pub async fn update(
        &self,
        project_id: i32,
        experiment_id: i32,
        request: UpdateExperimentRequest,
        now: DateTime<Utc>,
    ) -> Result<ExperimentResponse, InsightsError> {
        let (model, flag_key) = self.load(project_id, experiment_id).await?;
        if model.status != ExperimentStatus::Draft.as_str() {
            return Err(InsightsError::Conflict {
                project_id,
                message: format!(
                    "experiment {experiment_id} is {}; only a draft can be changed",
                    model.status
                ),
            });
        }
        let (_, flag_variants) = self.flag_variants(project_id, &flag_key).await?;
        let (primary_goal_id, primary_funnel_id) =
            match (request.primary_goal_id, request.primary_funnel_id) {
                (Some(goal), None) => (Some(goal), None),
                (None, Some(funnel)) => (None, Some(funnel)),
                (None, None) => (model.primary_goal_id, model.primary_funnel_id),
                (Some(_), Some(_)) => {
                    return Err(InsightsError::validation(
                        project_id,
                        "set exactly one primary metric: primary_goal_id or primary_funnel_id",
                    ))
                }
            };
        let definition = Definition {
            name: request
                .name
                .map(|n| n.trim().to_string())
                .unwrap_or_else(|| model.name.clone()),
            hypothesis: match request.hypothesis {
                Some(h) if h.trim().is_empty() => None,
                Some(h) => Some(h),
                None => model.hypothesis.clone(),
            },
            control_variant: request
                .control_variant
                .unwrap_or_else(|| model.control_variant.clone()),
            variants: request.variants.unwrap_or_else(|| model.variants.clone()),
            primary_goal_id,
            primary_funnel_id,
            secondary_goal_ids: request
                .secondary_goal_ids
                .unwrap_or_else(|| model.secondary_goal_ids.clone()),
            exposure_sample_rate: request
                .exposure_sample_rate
                .unwrap_or(model.exposure_sample_rate),
            planned_days: request.planned_days.unwrap_or(model.planned_days),
        };
        validate_definition(project_id, &definition, &flag_variants)?;
        self.check_metrics(project_id, &definition).await?;
        let revision = model.updated_at;
        let mut active: experiments::ActiveModel = model.into();
        active.name = Set(definition.name);
        active.hypothesis = Set(definition.hypothesis);
        active.control_variant = Set(definition.control_variant);
        active.variants = Set(definition.variants);
        active.primary_goal_id = Set(definition.primary_goal_id);
        active.primary_funnel_id = Set(definition.primary_funnel_id);
        active.secondary_goal_ids = Set(definition.secondary_goal_ids);
        active.exposure_sample_rate = Set(definition.exposure_sample_rate);
        active.planned_days = Set(definition.planned_days);
        active.updated_at = Set(now);
        // Still the draft that was read: a start that ran since the load above
        // must not have its definition changed under it, and another edit
        // (every edit moves `updated_at`) must not be written back over with
        // the values it replaced.
        let model = experiments::Entity::update(active)
            .filter(experiments::Column::Status.eq(ExperimentStatus::Draft.as_str()))
            .filter(experiments::Column::UpdatedAt.eq(revision))
            .exec(self.db.as_ref())
            .await
            .map_err(|e| match e {
                sea_orm::DbErr::RecordNotUpdated => InsightsError::Conflict {
                    project_id,
                    message: format!(
                        "experiment {experiment_id} changed while it was being updated; \
                         reload it and try again (only a draft can be changed)"
                    ),
                },
                e => InsightsError::db(project_id, format!("update experiment {experiment_id}"))(e),
            })?;
        Ok(to_response(model, flag_key))
    }

    /// Start a draft: record exposures from now, for `planned_days`.
    pub async fn start(
        &self,
        project_id: i32,
        experiment_id: i32,
        now: DateTime<Utc>,
    ) -> Result<ExperimentResponse, InsightsError> {
        let (model, flag_key) = self.load(project_id, experiment_id).await?;
        if model.status != ExperimentStatus::Draft.as_str() {
            return Err(InsightsError::Conflict {
                project_id,
                message: format!(
                    "experiment {experiment_id} is {}; only a draft can be started",
                    model.status
                ),
            });
        }
        // The project may have switched to cookieless since the draft.
        crate::common::ensure_persistent_identity(self.db.as_ref(), project_id, "Experiments")
            .await?;
        let (flag, flag_variants) = self.flag_variants(project_id, &flag_key).await?;
        let definition = Definition {
            name: model.name.clone(),
            hypothesis: model.hypothesis.clone(),
            control_variant: model.control_variant.clone(),
            variants: model.variants.clone(),
            primary_goal_id: model.primary_goal_id,
            primary_funnel_id: model.primary_funnel_id,
            secondary_goal_ids: model.secondary_goal_ids.clone(),
            exposure_sample_rate: model.exposure_sample_rate,
            planned_days: model.planned_days,
        };
        // A goal or funnel deleted since the draft was written leaves no
        // primary metric; refuse rather than run an experiment that cannot
        // be read.
        validate_definition(project_id, &definition, &flag_variants)?;
        self.check_metrics(project_id, &definition).await?;

        let previous = flag.exposure_sample_rate;
        let raised = previous.max(model.exposure_sample_rate);
        let ends_at = now + Duration::days(model.planned_days as i64);
        // `running` is committed first, with the rate a stop restores, and
        // only then is the flag's rate raised: no connection is held while
        // the flag service takes its own, and a crash after this commit
        // leaves a running experiment whose stop restores the right rate.
        //
        // It runs only while the flag is live, holding a share lock on the
        // flag's row: an archive locks that row before it looks for a
        // running experiment, so it either sees this one or archives first,
        // and then this finds no live flag.
        //
        // And only while the draft is the one read above: every edit moves
        // `updated_at`, so an edit saved since then (a new rate or length)
        // fails this start rather than run with the settings it replaced.
        let mut b = Binds::default();
        let sql = format!(
            "WITH live_flag AS ( \
                 SELECT id FROM feature_flags \
                 WHERE id = {flag} AND archived_at IS NULL FOR SHARE) \
             UPDATE experiments SET status = 'running', started_at = {now}, ends_at = {ends}, \
                 previous_exposure_sample_rate = {previous}, stopped_at = NULL, stop_reason = NULL, \
                 breach_notified_at = NULL, updated_at = {now} \
             WHERE id = {id} AND project_id = {p} AND status = 'draft' \
                 AND updated_at = {revision} AND EXISTS (SELECT 1 FROM live_flag)",
            flag = b.push(flag.id),
            now = b.push(now),
            ends = b.push(ends_at),
            previous = b.push(previous),
            id = b.push(experiment_id),
            p = b.push(project_id),
            revision = b.push(model.updated_at),
        );
        let result = self
            .db
            .execute(statement(sql, b))
            .await
            .map_err(|e| match e.sql_err() {
                Some(sea_orm::SqlErr::UniqueConstraintViolation(_)) => InsightsError::Conflict {
                    project_id,
                    message: format!(
                        "flag '{flag_key}' already has a running experiment; stop it first"
                    ),
                },
                _ => InsightsError::db(project_id, format!("start experiment {experiment_id}"))(e),
            })?;
        if result.rows_affected() == 0 {
            let archived = self.flag_variants(project_id, &flag_key).await.is_err();
            let edited = !archived
                && self
                    .load(project_id, experiment_id)
                    .await
                    .is_ok_and(|(current, _)| current.status == ExperimentStatus::Draft.as_str());
            return Err(InsightsError::Conflict {
                project_id,
                message: if archived {
                    format!("flag '{flag_key}' was archived while experiment {experiment_id} was being started")
                } else if edited {
                    format!(
                        "experiment {experiment_id} was edited while it was being started; \
                         review its settings and start it again"
                    )
                } else {
                    format!("experiment {experiment_id} changed while it was being started")
                },
            });
        }
        if raised != previous {
            let raise = self
                .flags
                .update(
                    project_id,
                    &flag_key,
                    UpdateFlag {
                        exposure_sample_rate: Some(raised),
                        ..Default::default()
                    },
                )
                .await;
            if let Err(e) = raise {
                if let Err(revert) = self.revert_failed_start(experiment_id).await {
                    warn!(project_id, experiment_id, error = %revert, "Failed to put a draft back after its flag update failed");
                }
                return Err(flag_error(project_id, e));
            }
            // A stop that claimed the experiment before the raise landed may
            // already have restored the rate, which the raise then undid.
            // A stop claims before it restores, so if the experiment is
            // still running here, any stop restores after the raise; if it
            // is not, put the rate back now (restoring twice is harmless).
            let status = experiments::Entity::find_by_id(experiment_id)
                .one(self.db.as_ref())
                .await
                .map_err(InsightsError::db(
                    project_id,
                    format!("check experiment {experiment_id} after raising its flag's rate"),
                ))?
                .map(|m| m.status);
            if status.as_deref() != Some(ExperimentStatus::Running.as_str()) {
                self.flags
                    .update(
                        project_id,
                        &flag_key,
                        UpdateFlag {
                            exposure_sample_rate: Some(previous),
                            ..Default::default()
                        },
                    )
                    .await
                    .map_err(|e| flag_error(project_id, e))?;
                return Err(InsightsError::Conflict {
                    project_id,
                    message: format!(
                        "experiment {experiment_id} was stopped while it was being started; \
                         flag '{flag_key}' is back at exposure rate {previous}"
                    ),
                });
            }
        }
        self.refresh_running().await;
        info!(
            project_id,
            experiment_id,
            flag_key = %flag_key,
            exposure_sample_rate = raised,
            "Experiment started"
        );
        self.get(project_id, experiment_id).await
    }

    /// Put an experiment whose start failed back to a draft, unless a stop
    /// has claimed it meanwhile (that stop finishes it). Exposures recorded
    /// while it briefly ran go with it, so a later start counts only its own
    /// visitors; the row lock taken here orders this against any exposure
    /// batch still inserting (see [`super::exposure::write_batch`]).
    async fn revert_failed_start(&self, experiment_id: i32) -> Result<(), sea_orm::DbErr> {
        let txn = self.db.begin().await?;
        let mut b = Binds::default();
        let sql = format!(
            "UPDATE experiments SET status = 'draft', started_at = NULL, ends_at = NULL, \
                 previous_exposure_sample_rate = NULL \
             WHERE id = {} AND status = 'running'",
            b.push(experiment_id)
        );
        let reverted = txn.execute(statement(sql, b)).await?.rows_affected();
        if reverted > 0 {
            let mut b = Binds::default();
            let sql = format!(
                "DELETE FROM experiment_exposures WHERE experiment_id = {}",
                b.push(experiment_id)
            );
            txn.execute(statement(sql, b)).await?;
        }
        txn.commit().await
    }

    /// Make the flag serve the control in every environment. Each
    /// environment's original rules and value are recorded on the
    /// experiment *before* it is changed, and a recorded original is never
    /// overwritten, so a stop that fails part way and is retried keeps the
    /// true originals. Changing an environment again is harmless, so a
    /// retry re-applies every environment.
    async fn serve_control(
        &self,
        project_id: i32,
        model: &experiments::Model,
        flag_key: &str,
        claim: &mut StopClaim,
    ) -> Result<(), InsightsError> {
        let flag = self
            .flags
            .get(project_id, flag_key)
            .await
            .map_err(|e| flag_error(project_id, e))?;
        let control = parse_variants(&flag.flag)
            .into_iter()
            .find(|v| v.key == model.control_variant)
            .ok_or_else(|| {
                InsightsError::validation(
                    project_id,
                    format!(
                        "control variant '{}' is no longer declared on flag '{flag_key}'",
                        model.control_variant
                    ),
                )
            })?;
        for environment_id in self.project_environments(project_id).await? {
            let row = flag
                .environments
                .iter()
                .find(|e| e.environment_id == environment_id);
            // An environment without an override, or with its switch off,
            // serves the flag's default. It already serves the control when
            // that is the default; otherwise it gets an override that is on.
            let serves_default = row.is_none_or(|e| !e.enabled);
            if serves_default && flag.flag.default_value == control.value {
                continue;
            }
            self.renew_claim(project_id, model.id, claim).await?;
            self.record_original(
                project_id,
                model.id,
                claim,
                &ReplacedEnvironment {
                    environment_id,
                    rules: row.and_then(parse_rules).unwrap_or_default(),
                    value_json: row.and_then(|e| e.value.as_ref()).map(|v| v.to_string()),
                    enabled: row.map(|e| e.enabled),
                },
            )
            .await?;
            if let Some(row) = row {
                self.flags
                    .set_rules(
                        project_id,
                        flag_key,
                        environment_id,
                        SetRules {
                            rules: Vec::new(),
                            expected_updated_at: Some(row.updated_at),
                        },
                    )
                    .await
                    .map_err(|e| flag_error(project_id, e))?;
            }
            self.flags
                .set_environment_value(
                    project_id,
                    flag_key,
                    environment_id,
                    SetEnvironmentValue {
                        value: Some(Some(control.value.clone())),
                        enabled: Some(true),
                    },
                )
                .await
                .map_err(|e| flag_error(project_id, e))?;
        }
        Ok(())
    }

    /// The project's environments, oldest first.
    async fn project_environments(&self, project_id: i32) -> Result<Vec<i32>, InsightsError> {
        environments::Entity::find()
            .select_only()
            .column(environments::Column::Id)
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::DeletedAt.is_null())
            .order_by_asc(environments::Column::Id)
            .into_tuple::<i32>()
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                "list the project's environments",
            ))
    }

    /// Move the claim forward, or fail when another stop has taken it over.
    async fn renew_claim(
        &self,
        project_id: i32,
        experiment_id: i32,
        claim: &mut StopClaim,
    ) -> Result<(), InsightsError> {
        let next = claim.next();
        let mut b = Binds::default();
        let sql = format!(
            "UPDATE experiments SET stop_claimed_at = {next} \
             WHERE id = {id} AND project_id = {p} AND status = 'stopping' \
               AND stop_claimed_at = {held}",
            next = b.push(next),
            id = b.push(experiment_id),
            p = b.push(project_id),
            held = b.push(claim.at),
        );
        let renewed = self
            .db
            .execute(statement(sql, b))
            .await
            .map_err(InsightsError::db(
                project_id,
                format!("renew the stop claim on experiment {experiment_id}"),
            ))?
            .rows_affected();
        if renewed == 0 {
            return Err(lost_claim(project_id, experiment_id));
        }
        claim.at = next;
        Ok(())
    }

    /// Append an environment's originals unless that environment is
    /// already recorded: append-only, so nothing recorded is ever lost.
    async fn record_original(
        &self,
        project_id: i32,
        experiment_id: i32,
        claim: &StopClaim,
        original: &ReplacedEnvironment,
    ) -> Result<(), InsightsError> {
        let value = serde_json::to_value(original).map_err(|e| {
            InsightsError::validation(project_id, format!("encode replaced rules: {e}"))
        })?;
        let mut b = Binds::default();
        let sql = format!(
            "UPDATE experiments \
             SET replaced_rules = COALESCE(replaced_rules, '[]'::jsonb) || jsonb_build_array({value}::jsonb) \
             WHERE id = {id} AND status = 'stopping' AND stop_claimed_at = {held} AND NOT EXISTS ( \
                 SELECT 1 FROM jsonb_array_elements(COALESCE(replaced_rules, '[]'::jsonb)) r \
                 WHERE (r ->> 'environment_id')::int = {environment})",
            value = b.push(value),
            id = b.push(experiment_id),
            held = b.push(claim.at),
            environment = b.push(original.environment_id),
        );
        self.db
            .execute(statement(sql, b))
            .await
            .map_err(InsightsError::db(
                project_id,
                format!(
                    "record the rules of environment {} replaced by experiment {experiment_id}",
                    original.environment_id
                ),
            ))?;
        Ok(())
    }

    /// Move a running experiment (or one whose earlier stop failed or whose
    /// stopper died) to `stopping`. Only one stop holds the claim.
    /// Claim the experiment and record what the stop sets out to do, so a
    /// stop that fails part way can be resumed the same way.
    async fn claim_stop(
        &self,
        project_id: i32,
        experiment_id: i32,
        intent: &StopIntent,
        now: DateTime<Utc>,
    ) -> Result<StopClaim, InsightsError> {
        let claim = StopClaim::new(now);
        let mut b = Binds::default();
        let sql = format!(
            "UPDATE experiments SET status = 'stopping', stop_claimed_at = {claimed}, \
                 stop_outcome = {outcome}, stop_reason = {reason}, \
                 stop_serve_control = stop_serve_control OR {serve}, \
                 stop_source = COALESCE({source}::text, stop_source), \
                 stopped_by = CASE WHEN {source}::text IS NULL THEN stopped_by ELSE {by}::int4 END, \
                 updated_at = {now} \
             WHERE id = {id} AND project_id = {p} AND (status = 'running' OR ( \
                 status = 'stopping' AND (stop_claimed_at IS NULL OR stop_claimed_at < {stale})))",
            claimed = b.push(claim.at),
            now = b.push(now),
            outcome = b.push(intent.outcome.as_str()),
            reason = b.push(intent.reason.clone()),
            serve = b.push(intent.serve_control),
            source = b.push(intent.by.map(|by| by.source().as_str().to_string())),
            by = b.push(intent.by.and_then(EndedBy::user)),
            id = b.push(experiment_id),
            p = b.push(project_id),
            stale = b.push(now - Duration::seconds(STOP_CLAIM_SECS)),
        );
        let result = self
            .db
            .execute(statement(sql, b))
            .await
            .map_err(InsightsError::db(
                project_id,
                format!("claim experiment {experiment_id} to stop it"),
            ))?;
        if result.rows_affected() == 0 {
            return Err(InsightsError::Conflict {
                project_id,
                message: format!(
                    "experiment {experiment_id} is already being stopped by another request, or is \
                     no longer running"
                ),
            });
        }
        Ok(claim)
    }

    /// Let the next stop resume a stop that failed.
    async fn release_stop(&self, project_id: i32, experiment_id: i32, claim: &StopClaim) {
        let mut b = Binds::default();
        let sql = format!(
            "UPDATE experiments SET stop_claimed_at = NULL \
             WHERE id = {} AND status = 'stopping' AND stop_claimed_at = {}",
            b.push(experiment_id),
            b.push(claim.at)
        );
        if let Err(e) = self.db.execute(statement(sql, b)).await {
            warn!(
                project_id,
                experiment_id,
                error = %e,
                "Failed to release a failed stop; it can be retried after five minutes"
            );
        }
    }

    /// The part of a stop done under the claim.
    #[allow(
        clippy::too_many_arguments,
        reason = "one call site, each argument is the stop's own"
    )]
    async fn finish_stop(
        &self,
        project_id: i32,
        model: &experiments::Model,
        flag_key: &str,
        outcome: ExperimentStatus,
        reason: Option<String>,
        serve_control: bool,
        now: DateTime<Utc>,
        claim: &mut StopClaim,
    ) -> Result<(), InsightsError> {
        // A stop that already began serving the control finishes doing so,
        // so no environment is left half switched.
        if serve_control || !replaced(model).is_empty() {
            self.serve_control(project_id, model, flag_key, claim)
                .await?;
        }
        // A failed restore keeps the experiment `stopping`, so the stop is
        // retried instead of leaving the raised rate on for good. A stop
        // that lost its claim never restores: the stop that took it over
        // does, and a newer experiment may have raised the rate since.
        self.renew_claim(project_id, model.id, claim).await?;
        self.restore_rate(project_id, model, flag_key).await?;
        let mut b = Binds::default();
        let sql = format!(
            "UPDATE experiments SET status = {status}, stopped_at = {now}, stop_reason = {reason}, \
                 stop_claimed_at = NULL, updated_at = {now} \
             WHERE id = {id} AND project_id = {p} AND status = 'stopping' \
               AND stop_claimed_at = {held}",
            status = b.push(outcome.as_str()),
            now = b.push(now),
            reason = b.push(reason),
            id = b.push(model.id),
            p = b.push(project_id),
            held = b.push(claim.at),
        );
        let result = self
            .db
            .execute(statement(sql, b))
            .await
            .map_err(InsightsError::db(
                project_id,
                format!("end experiment {}", model.id),
            ))?;
        if result.rows_affected() == 0 {
            return Err(lost_claim(project_id, model.id));
        }
        Ok(())
    }

    /// Put the flag's exposure sample rate back to what it was before.
    async fn restore_rate(
        &self,
        project_id: i32,
        model: &experiments::Model,
        flag_key: &str,
    ) -> Result<(), InsightsError> {
        let Some(previous) = model.previous_exposure_sample_rate else {
            return Ok(());
        };
        self.flags
            .update(
                project_id,
                flag_key,
                UpdateFlag {
                    exposure_sample_rate: Some(previous),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| {
                warn!(
                    project_id,
                    experiment_id = model.id,
                    flag_key,
                    error = %e,
                    "Failed to restore the flag's exposure sample rate; the stop stays pending and is retried"
                );
                flag_error(project_id, e)
            })
    }

    /// End a running experiment as `stopped` (early) or `completed`.
    ///
    /// The experiment is claimed first (`stopping`), so a concurrent stop
    /// gets a conflict instead of racing. With `serve_control`, or when an
    /// earlier stop already began serving the control, every environment
    /// is switched to the control after its originals are recorded. If
    /// anything fails, the experiment stays `stopping` with its claim
    /// released, and stopping it again resumes.
    ///
    /// `intent.by` is recorded as what ended it; `None` (a resumed stop)
    /// keeps what the first attempt recorded.
    pub async fn end(
        &self,
        project_id: i32,
        experiment_id: i32,
        intent: StopIntent,
        now: DateTime<Utc>,
    ) -> Result<ExperimentResponse, InsightsError> {
        let StopIntent {
            outcome,
            reason,
            serve_control,
            by,
        } = intent;
        let (model, flag_key) = self.load(project_id, experiment_id).await?;
        if model.status != ExperimentStatus::Running.as_str()
            && model.status != ExperimentStatus::Stopping.as_str()
        {
            return Err(InsightsError::Conflict {
                project_id,
                message: format!(
                    "experiment {experiment_id} is {}; only a running experiment can be stopped",
                    model.status
                ),
            });
        }
        if let Some(reason) = &reason {
            if reason.trim().is_empty() || reason.len() > MAX_TEXT_LEN {
                return Err(InsightsError::validation(
                    project_id,
                    format!("reason must be 1 to {MAX_TEXT_LEN} characters"),
                ));
            }
        }
        // Stopping it again after a stop failed part way resumes what that
        // stop set out to do, whoever resumes it: the outcome, the reason,
        // whether the control is served and what ended it stay as the first
        // attempt recorded them, so a retry never changes live flag rules
        // the first attempt chose to keep.
        let resuming = model.status == ExperimentStatus::Stopping.as_str();
        let (outcome, reason, serve_control, by) = if resuming {
            (
                model
                    .stop_outcome
                    .as_deref()
                    .and_then(ExperimentStatus::parse)
                    .unwrap_or(outcome),
                model.stop_reason.clone().or(reason),
                model.stop_serve_control,
                None,
            )
        } else {
            (outcome, reason, serve_control, by)
        };
        let intent = StopIntent {
            outcome,
            reason: reason.clone(),
            serve_control,
            by,
        };
        let mut claim = self
            .claim_stop(project_id, experiment_id, &intent, now)
            .await?;
        let finished = self
            .finish_stop(
                project_id,
                &model,
                &flag_key,
                outcome,
                reason,
                serve_control,
                now,
                &mut claim,
            )
            .await;
        if finished.is_err() {
            self.release_stop(project_id, experiment_id, &claim).await;
        }
        finished?;
        self.refresh_running().await;
        info!(
            project_id,
            experiment_id,
            outcome = outcome.as_str(),
            serve_control,
            "Experiment ended"
        );
        self.get(project_id, experiment_id).await
    }

    /// Stops that failed part way and are no longer claimed (released, or
    /// claimed longer ago than a stop can take), oldest first.
    pub(super) async fn stalled_stops(
        &self,
        now: DateTime<Utc>,
        limit: u64,
    ) -> Result<Vec<experiments::Model>, InsightsError> {
        let stale = now - Duration::seconds(STOP_CLAIM_SECS);
        experiments::Entity::find()
            .filter(experiments::Column::Status.eq(ExperimentStatus::Stopping.as_str()))
            .filter(
                Condition::any()
                    .add(experiments::Column::StopClaimedAt.is_null())
                    .add(experiments::Column::StopClaimedAt.lt(stale)),
            )
            .order_by_asc(experiments::Column::UpdatedAt)
            .order_by_asc(experiments::Column::Id)
            .limit(limit)
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(0, "list stalled experiment stops"))
    }

    /// Delete an experiment that is not running, with its exposures.
    pub async fn delete(
        &self,
        project_id: i32,
        experiment_id: i32,
    ) -> Result<ExperimentResponse, InsightsError> {
        let (model, flag_key) = self.load(project_id, experiment_id).await?;
        if model.status == ExperimentStatus::Running.as_str()
            || model.status == ExperimentStatus::Stopping.as_str()
        {
            return Err(InsightsError::Conflict {
                project_id,
                message: format!(
                    "experiment {experiment_id} is {}; stop it first",
                    model.status
                ),
            });
        }
        // Still not running when deleted: a start that ran since the load
        // above keeps its experiment.
        let deleted = experiments::Entity::delete_many()
            .filter(experiments::Column::Id.eq(experiment_id))
            .filter(experiments::Column::ProjectId.eq(project_id))
            .filter(experiments::Column::Status.is_not_in([
                ExperimentStatus::Running.as_str(),
                ExperimentStatus::Stopping.as_str(),
            ]))
            .exec(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                format!("delete experiment {experiment_id}"),
            ))?;
        if deleted.rows_affected == 0 {
            return Err(InsightsError::Conflict {
                project_id,
                message: format!(
                    "experiment {experiment_id} changed while it was being deleted; stop it first"
                ),
            });
        }
        Ok(to_response(model, flag_key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn definition() -> Definition {
        Definition {
            name: "Checkout button".into(),
            hypothesis: None,
            control_variant: "control".into(),
            variants: vec!["control".into(), "test".into()],
            primary_goal_id: Some(3),
            primary_funnel_id: None,
            secondary_goal_ids: vec![4],
            exposure_sample_rate: 1.0,
            planned_days: 14,
        }
    }

    fn declared() -> Vec<String> {
        vec!["control".into(), "test".into(), "other".into()]
    }

    fn refused(change: impl FnOnce(&mut Definition)) -> String {
        let mut d = definition();
        change(&mut d);
        validate_definition(5, &d, &declared())
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn a_sound_definition_passes() {
        validate_definition(5, &definition(), &declared()).unwrap();
    }

    #[test]
    fn every_rule_is_explained_with_the_project() {
        assert!(refused(|d| d.name = " ".into()).contains("name"));
        assert!(refused(|d| d.variants = vec!["control".into()]).contains("2 to 10"));
        assert!(refused(|d| d.variants.push("control".into())).contains("listed twice"));
        assert!(refused(|d| d.variants.push("missing".into())).contains("not declared"));
        assert!(refused(|d| d.control_variant = "other".into()).contains("control variant"));
        assert!(refused(|d| d.primary_funnel_id = Some(2)).contains("exactly one primary"));
        assert!(refused(|d| d.primary_goal_id = None).contains("exactly one primary"));
        assert!(refused(|d| d.secondary_goal_ids = vec![1, 2, 4, 5, 6, 7]).contains("at most 5"));
        assert!(refused(|d| d.secondary_goal_ids = vec![3]).contains("not the primary"));
        assert!(refused(|d| d.exposure_sample_rate = 0.0).contains("exposure_sample_rate"));
        assert!(refused(|d| d.planned_days = 91).contains("planned_days"));
        assert!(refused(|d| d.name = String::new()).contains("project 5"));
    }

    #[test]
    fn a_flag_without_variants_says_to_add_them() {
        let error = validate_definition(5, &definition(), &[]).unwrap_err();
        assert!(error.to_string().contains("add variants to the flag first"));
    }

    #[test]
    fn a_run_again_copy_counts_up_and_stays_within_the_name_limit() {
        assert_eq!(run_again_name("Checkout"), "Checkout (2)");
        assert_eq!(run_again_name("Checkout (2)"), "Checkout (3)");
        assert_eq!(run_again_name("Plan (beta)"), "Plan (beta) (2)");
        let long = "x".repeat(MAX_NAME_LEN);
        let copied = run_again_name(&long);
        assert_eq!(copied.len(), MAX_NAME_LEN);
        assert!(copied.ends_with(" (2)"));
    }

    #[test]
    fn flag_errors_keep_their_status_meaning() {
        let not_found = flag_error(
            2,
            FlagError::NotFound {
                project_id: 2,
                key: "checkout".into(),
            },
        );
        assert!(matches!(not_found, InsightsError::ResourceNotFound { .. }));
        let stale = flag_error(
            2,
            FlagError::StaleWrite {
                project_id: 2,
                key: "checkout".into(),
                environment_id: Some(4),
            },
        );
        assert!(matches!(stale, InsightsError::Conflict { .. }));
    }

    /// A draft experiment with its flag, as `load` reads it.
    fn draft_row() -> (experiments::Model, feature_flags::Model) {
        let now = Utc::now();
        let experiment = experiments::Model {
            id: 5,
            project_id: 1,
            flag_id: 3,
            name: "Checkout button".into(),
            hypothesis: None,
            status: "draft".into(),
            control_variant: "control".into(),
            variants: vec!["control".into(), "test".into()],
            primary_goal_id: Some(2),
            primary_funnel_id: None,
            secondary_goal_ids: vec![],
            exposure_sample_rate: 1.0,
            previous_exposure_sample_rate: None,
            planned_days: 14,
            started_at: None,
            ends_at: None,
            stopped_at: None,
            stop_reason: None,
            replaced_rules: None,
            stop_claimed_at: None,
            stop_outcome: None,
            stop_serve_control: false,
            breach_notified_at: None,
            safety_checked_at: None,
            stop_source: None,
            stopped_by: None,
            created_by: None,
            created_at: now,
            updated_at: now,
        };
        let flag = feature_flags::Model {
            id: 3,
            project_id: 1,
            key: "checkout-button".into(),
            value_type: "string".into(),
            default_value: serde_json::json!("control"),
            description: None,
            salt: "s".into(),
            client_visible: true,
            archived_at: None,
            last_evaluated_at: None,
            variants: serde_json::json!([]),
            exposure_sample_rate: 1.0,
            created_at: now,
            updated_at: now,
        };
        (experiment, flag)
    }

    #[tokio::test]
    async fn a_delete_keeps_an_experiment_started_since_its_check() {
        // The load sees a draft; by the delete it is running, so no row
        // matches the delete's status condition.
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![draft_row()]])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 0,
                }])
                .into_connection(),
        );
        let (recorder, _receiver) = ExposureRecorder::new();
        let service = ExperimentService::new(
            db.clone(),
            Arc::new(temps_flags::FlagService::new(db.clone())),
            Arc::new(AnalyticsGoalService::new(db.clone())),
            Arc::new(temps_analytics_funnels::services::FunnelService::new(
                db.clone(),
            )),
            Arc::new(recorder),
            StorageProfile::postgres_only(),
        );
        let error = service.delete(1, 5).await.expect_err("started meanwhile");
        assert!(
            error
                .to_string()
                .contains("experiment 5 changed while it was being deleted"),
            "{error}"
        );
        drop(service);
        let log = Arc::try_unwrap(db)
            .map(|d| d.into_transaction_log())
            .expect("the only handle");
        let delete = log
            .iter()
            .flat_map(|t| t.statements())
            .find(|s| s.sql.starts_with("DELETE"))
            .expect("a delete");
        assert!(
            delete.sql.contains(r#""experiments"."status" NOT IN"#),
            "{}",
            delete.sql
        );
    }
}
