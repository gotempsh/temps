// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ActiveValue::NotSet, ColumnTrait, DatabaseConnection, EntityTrait, Order,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Set,
};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, RwLock};

use temps_entities::{agent_run_logs, agent_runs};

use crate::error::AgentError;

pub use temps_agent_core::run_status::{ACTIVE_RUN_STATUSES, TERMINAL_RUN_STATUSES};

/// The status of a run the user cancelled. Nothing moves a run out of it.
const CANCELLED_STATUS: &str = "cancelled";

/// Fields that can be updated when changing a run's status.
#[derive(Default)]
pub struct UpdateRunFields {
    pub status: Option<String>,
    pub branch_name: Option<String>,
    pub pr_url: Option<String>,
    pub pr_number: Option<i32>,
    pub preview_url: Option<String>,
    pub preview_deployment_id: Option<i32>,
    pub error_message: Option<String>,
    pub ai_output: Option<String>,
    pub ai_model: Option<String>,
    pub ai_provider: Option<String>,
    pub tokens_input: Option<i32>,
    pub tokens_output: Option<i32>,
    pub estimated_cost_cents: Option<i32>,
    pub files_changed: Option<i32>,
    pub started_at: Option<chrono::DateTime<Utc>>,
    pub completed_at: Option<chrono::DateTime<Utc>>,
    pub commit_sha: Option<String>,
    /// Autofixer phase (e.g. "analyzing", "analyzed", "fixing", "fix_ready", "completed")
    pub phase: Option<String>,
    /// Root cause analysis text produced by the autofixer analysis phase
    pub analysis: Option<String>,
    /// Additional user context appended during the run
    pub user_context: Option<String>,
    /// Claude CLI session UUID for resuming conversations
    pub ai_session_id: Option<String>,
    /// Final assembled prompt that was sent to the AI CLI (captured once per
    /// run, just before the CLI invocation). Exposed in the run detail UI.
    pub prompt_text: Option<String>,
    /// Docker volume name backing `/workspace` for this run (e.g.
    /// `temps-wfrun-42`). Set once when the sandbox is created. Retained
    /// after the run finishes so "Open in workspace" can re-mount the
    /// same filesystem.
    pub workspace_volume: Option<String>,
}

/// A run record together with its logs
pub struct RunWithLogs {
    pub run: agent_runs::Model,
    pub logs: Vec<agent_run_logs::Model>,
}

pub struct AgentRunService {
    db: Arc<DatabaseConnection>,
    redactions: RwLock<SecretRedactions>,
}

/// Placeholder written in place of a secret value in persisted run output.
pub const REDACTED_SECRET: &str = "[redacted]";

/// Secret values shorter than this are not redacted: replacing every
/// occurrence of a two-character string would shred the log, and a value that
/// short offers no protection anyway.
const MIN_REDACTED_SECRET_LEN: usize = 4;

/// Bound on runs whose secret values are held for redaction. Entries are
/// dropped when a run finishes; this only caps the registry if a run path
/// ever forgets to, so memory stays constant on a small host.
const MAX_REDACTED_RUNS: usize = 256;

/// Per-run secret values that must never be persisted in run logs or run
/// output. Agent output is arbitrary text the run's project members can read
/// back, and an agent can print its environment, so redaction is by value
/// rather than by a token-prefix heuristic.
#[derive(Default)]
struct SecretRedactions {
    by_run: HashMap<i32, Arc<Vec<String>>>,
    order: VecDeque<i32>,
}

impl AgentRunService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self {
            db,
            redactions: RwLock::new(SecretRedactions::default()),
        }
    }

    /// Register the secret values injected into `run_id`'s sandbox. From now
    /// on every log line and output field persisted for the run has them
    /// replaced with [`REDACTED_SECRET`].
    ///
    /// Registering again adds to the run's values and makes it the most
    /// recent entry, so a run that resumes after sitting idle (an autofixer
    /// run waiting for "Generate Fix") is protected again even if the cap
    /// evicted it in the meantime.
    pub fn register_secret_values<I>(&self, run_id: i32, values: I)
    where
        I: IntoIterator<Item = String>,
    {
        let mut values: Vec<String> = values
            .into_iter()
            .flat_map(|value| {
                // A file secret (certificate, kubeconfig) can be printed line
                // by line, so each substantial line is redacted on its own.
                let lines: Vec<String> = if value.contains('\n') {
                    value
                        .lines()
                        .map(str::trim)
                        .filter(|line| line.chars().count() >= MIN_REDACTED_SECRET_LEN * 2)
                        .map(str::to_string)
                        .collect()
                } else {
                    Vec::new()
                };
                std::iter::once(value).chain(lines)
            })
            .flat_map(|value| {
                // Agent CLIs stream JSON, where a value holding a newline,
                // quote or backslash appears escaped; redact that form too.
                let escaped = json_escaped(&value).filter(|escaped| *escaped != value);
                std::iter::once(value).chain(escaped)
            })
            .filter(|value| value.chars().count() >= MIN_REDACTED_SECRET_LEN)
            .collect();
        if values.is_empty() {
            return;
        }

        let mut redactions = self
            .redactions
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = redactions.by_run.get(&run_id) {
            values.extend(existing.iter().cloned());
        }
        // Longest first, so a value containing another is replaced whole.
        values.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        values.dedup();
        if redactions.by_run.insert(run_id, Arc::new(values)).is_some() {
            redactions.order.retain(|id| *id != run_id);
        }
        redactions.order.push_back(run_id);
        while redactions.order.len() > MAX_REDACTED_RUNS {
            if let Some(evicted) = redactions.order.pop_front() {
                redactions.by_run.remove(&evicted);
            }
        }
    }

    /// Drop `run_id`'s registered secret values once nothing more will be
    /// persisted for it.
    pub fn forget_secret_values(&self, run_id: i32) {
        let mut redactions = self
            .redactions
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if redactions.by_run.remove(&run_id).is_some() {
            redactions.order.retain(|id| *id != run_id);
        }
    }

    fn secret_values_for(&self, run_id: i32) -> Option<Arc<Vec<String>>> {
        self.redactions
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .by_run
            .get(&run_id)
            .cloned()
    }

    /// `text` with every registered secret value of `run_id` replaced.
    pub fn redact(&self, run_id: i32, text: &str) -> String {
        match self.secret_values_for(run_id) {
            Some(values) => redact_values(text, &values),
            None => text.to_string(),
        }
    }

    pub async fn create_run(
        &self,
        project_id: i32,
        agent_id: i32,
        trigger_type: String,
        trigger_source_id: Option<i32>,
        trigger_source_type: Option<String>,
        user_context: Option<String>,
    ) -> Result<agent_runs::Model, AgentError> {
        let active = agent_runs::ActiveModel {
            project_id: Set(project_id),
            config_id: Set(Some(agent_id)),
            agent_id: Set(Some(agent_id)),
            trigger_type: Set(trigger_type),
            trigger_source_id: Set(trigger_source_id),
            trigger_source_type: Set(trigger_source_type),
            user_context: Set(user_context),
            status: Set("pending".to_string()),
            source: Set("committed".to_string()),
            tokens_input: Set(0),
            tokens_output: Set(0),
            estimated_cost_cents: Set(0),
            files_changed: Set(0),
            ..Default::default()
        };

        let model = active
            .insert(self.db.as_ref())
            .await
            .map_err(AgentError::Database)?;

        Ok(model)
    }

    /// Create a run record specifically for the autofixer (no agent_id, trigger_type="autofixer").
    ///
    /// `ai_provider` is the resolved provider id the run will execute with
    /// (e.g. "claude_cli"); `run_config` is the user-chosen per-run options
    /// JSON (provider, model, max_turns, branch) persisted so the retry
    /// dialog can prefill exactly what this run used.
    pub async fn create_autofixer_run(
        &self,
        project_id: i32,
        error_group_id: i32,
        user_context: Option<String>,
        ai_provider: Option<String>,
        run_config: Option<serde_json::Value>,
        triggered_by_user_id: Option<i32>,
    ) -> Result<agent_runs::Model, AgentError> {
        let active = agent_runs::ActiveModel {
            project_id: Set(project_id),
            config_id: Set(None),
            agent_id: Set(None),
            triggered_by_user_id: Set(triggered_by_user_id),
            trigger_type: Set("autofixer".to_string()),
            trigger_source_type: Set(Some("error_group".to_string())),
            trigger_source_id: Set(Some(error_group_id)),
            status: Set("pending".to_string()),
            phase: Set(Some("analyzing".to_string())),
            user_context: Set(user_context),
            ai_provider: Set(ai_provider),
            run_config: Set(run_config),
            source: Set("committed".to_string()),
            tokens_input: Set(0),
            tokens_output: Set(0),
            estimated_cost_cents: Set(0),
            files_changed: Set(0),
            ..Default::default()
        };

        let model = active
            .insert(self.db.as_ref())
            .await
            .map_err(AgentError::Database)?;

        Ok(model)
    }

    /// Create a run that executes an ephemeral YAML config uploaded by the CLI.
    /// `config_id` and `agent_id` stay NULL — the executor reads
    /// `ephemeral_yaml` and builds a synthetic config in memory.
    ///
    /// `trigger_source` is optional `(type, id)` for linking this run to an
    /// external entity (e.g. `("error_group", 5)`). The executor's
    /// `load_error_context` path keys off these fields to inject the error
    /// type / message / stack trace into the prompt — identical to the
    /// committed-workflow path.
    pub async fn create_ephemeral_run(
        &self,
        project_id: i32,
        ephemeral_yaml: String,
        user_context: Option<String>,
        trigger_source: Option<(String, i32)>,
    ) -> Result<agent_runs::Model, AgentError> {
        let (trigger_source_type, trigger_source_id) = match trigger_source {
            Some((t, id)) => (Some(t), Some(id)),
            None => (None, None),
        };
        let active = agent_runs::ActiveModel {
            project_id: Set(project_id),
            config_id: Set(None),
            agent_id: Set(None),
            trigger_type: Set("cli_ephemeral".to_string()),
            trigger_source_type: Set(trigger_source_type),
            trigger_source_id: Set(trigger_source_id),
            status: Set("pending".to_string()),
            user_context: Set(user_context),
            source: Set("cli_ephemeral".to_string()),
            ephemeral_yaml: Set(Some(ephemeral_yaml)),
            tokens_input: Set(0),
            tokens_output: Set(0),
            estimated_cost_cents: Set(0),
            files_changed: Set(0),
            ..Default::default()
        };

        let model = active
            .insert(self.db.as_ref())
            .await
            .map_err(AgentError::Database)?;

        Ok(model)
    }

    /// Mark `run_id` failed with `error_message` and append `log_message` as
    /// an error line, both redacted, then drop the run's secret values:
    /// nothing more is persisted for a failed run. Best effort -- a failed
    /// write is logged, and the secret values are dropped either way.
    pub async fn record_run_failure(&self, run_id: i32, error_message: String, log_message: &str) {
        if let Err(e) = self
            .update_status(
                run_id,
                UpdateRunFields {
                    status: Some("failed".to_string()),
                    phase: Some("failed".to_string()),
                    error_message: Some(error_message),
                    completed_at: Some(Utc::now()),
                    ..Default::default()
                },
            )
            .await
        {
            tracing::error!("Failed to mark agent run {} as failed: {}", run_id, e);
        }
        if let Err(e) = self.append_log(run_id, "error", log_message, None).await {
            tracing::error!(
                "Failed to append failure log for agent run {}: {}",
                run_id,
                e
            );
        }
        self.forget_secret_values(run_id);
    }

    /// Write `fields` to the run. A cancelled run stays cancelled: its status,
    /// phase, error and completion time are not overwritten, including by a
    /// cancel that lands between the read and the write here.
    ///
    /// A step moving the run on to another active status gets
    /// [`AgentError::RunCancelled`], so the run stops at that step. A late
    /// finish (a terminal status) succeeds and returns the cancelled row, with
    /// what the finished work produced (tokens, cost, output) still recorded:
    /// that spend happened.
    pub async fn update_status(
        &self,
        run_id: i32,
        fields: UpdateRunFields,
    ) -> Result<agent_runs::Model, AgentError> {
        let run = self.get_run(run_id).await?;
        let was_cancelled = run.status == CANCELLED_STATUS;
        let moves_run_on = fields
            .status
            .as_deref()
            .is_some_and(|status| !TERMINAL_RUN_STATUSES.contains(&status));
        if was_cancelled && moves_run_on {
            return Err(AgentError::RunCancelled { run_id });
        }
        let mut active: agent_runs::ActiveModel = run.into();
        let mut fields = fields;
        if let Some(values) = self.secret_values_for(run_id) {
            for text in [
                &mut fields.error_message,
                &mut fields.ai_output,
                &mut fields.analysis,
            ]
            .into_iter()
            .flatten()
            {
                *text = redact_values(text, &values);
            }
        }

        if let Some(status) = fields.status {
            active.status = Set(status);
        }
        if let Some(branch_name) = fields.branch_name {
            active.branch_name = Set(Some(branch_name));
        }
        if let Some(pr_url) = fields.pr_url {
            active.pr_url = Set(Some(pr_url));
        }
        if let Some(pr_number) = fields.pr_number {
            active.pr_number = Set(Some(pr_number));
        }
        if let Some(preview_url) = fields.preview_url {
            active.preview_url = Set(Some(preview_url));
        }
        if let Some(preview_deployment_id) = fields.preview_deployment_id {
            active.preview_deployment_id = Set(Some(preview_deployment_id));
        }
        if let Some(error_message) = fields.error_message {
            active.error_message = Set(Some(error_message));
        }
        if let Some(ai_output) = fields.ai_output {
            active.ai_output = Set(Some(ai_output));
        }
        if let Some(ai_model) = fields.ai_model {
            active.ai_model = Set(Some(ai_model));
        }
        if let Some(ai_provider) = fields.ai_provider {
            active.ai_provider = Set(Some(ai_provider));
        }
        if let Some(tokens_input) = fields.tokens_input {
            active.tokens_input = Set(tokens_input);
        }
        if let Some(tokens_output) = fields.tokens_output {
            active.tokens_output = Set(tokens_output);
        }
        if let Some(estimated_cost_cents) = fields.estimated_cost_cents {
            active.estimated_cost_cents = Set(estimated_cost_cents);
        }
        if let Some(files_changed) = fields.files_changed {
            active.files_changed = Set(files_changed);
        }
        if let Some(started_at) = fields.started_at {
            active.started_at = Set(Some(started_at));
        }
        if let Some(completed_at) = fields.completed_at {
            active.completed_at = Set(Some(completed_at));
        }
        if let Some(commit_sha) = fields.commit_sha {
            active.commit_sha = Set(Some(commit_sha));
        }
        if let Some(phase) = fields.phase {
            active.phase = Set(Some(phase));
        }
        if let Some(analysis) = fields.analysis {
            active.analysis = Set(Some(analysis));
        }
        if let Some(user_context) = fields.user_context {
            active.user_context = Set(Some(user_context));
        }
        if let Some(ai_session_id) = fields.ai_session_id {
            active.ai_session_id = Set(Some(ai_session_id));
        }
        if let Some(prompt_text) = fields.prompt_text {
            active.prompt_text = Set(Some(prompt_text));
        }
        if let Some(workspace_volume) = fields.workspace_volume {
            active.workspace_volume = Set(Some(workspace_volume));
        }

        if !was_cancelled {
            let updated = agent_runs::Entity::update_many()
                .set(active.clone())
                .filter(agent_runs::Column::Id.eq(run_id))
                .filter(agent_runs::Column::Status.ne(CANCELLED_STATUS))
                .exec_with_returning(self.db.as_ref())
                .await
                .map_err(AgentError::Database)?;
            if let Some(model) = updated.into_iter().next() {
                return Ok(model);
            }
            // Cancelled after the read above.
            if moves_run_on {
                return Err(AgentError::RunCancelled { run_id });
            }
        }

        active.status = NotSet;
        active.phase = NotSet;
        active.error_message = NotSet;
        active.completed_at = NotSet;
        active
            .update(self.db.as_ref())
            .await
            .map_err(AgentError::Database)
    }

    pub async fn list_runs(
        &self,
        project_id: i32,
        page: Option<u64>,
        page_size: Option<u64>,
    ) -> Result<(Vec<agent_runs::Model>, u64), AgentError> {
        let page = page.unwrap_or(1);
        let page_size = temps_core::pagination::clamp_page_size(page_size);

        let paginator = agent_runs::Entity::find()
            .filter(agent_runs::Column::ProjectId.eq(project_id))
            .order_by(agent_runs::Column::CreatedAt, Order::Desc)
            .paginate(self.db.as_ref(), page_size);

        let total = paginator.num_items().await.map_err(AgentError::Database)?;
        let items = paginator
            .fetch_page(temps_core::config::page_index(page))
            .await
            .map_err(AgentError::Database)?;

        Ok((items, total))
    }

    /// List runs for a specific agent (by agent_id)
    pub async fn list_runs_for_agent(
        &self,
        agent_id: i32,
        page: Option<u64>,
        page_size: Option<u64>,
    ) -> Result<(Vec<agent_runs::Model>, u64), AgentError> {
        let page = page.unwrap_or(1);
        let page_size = temps_core::pagination::clamp_page_size(page_size);

        let paginator = agent_runs::Entity::find()
            .filter(
                sea_orm::Condition::any()
                    .add(agent_runs::Column::AgentId.eq(agent_id))
                    .add(agent_runs::Column::ConfigId.eq(agent_id)),
            )
            .order_by(agent_runs::Column::CreatedAt, Order::Desc)
            .paginate(self.db.as_ref(), page_size);

        let total = paginator.num_items().await.map_err(AgentError::Database)?;
        let items = paginator
            .fetch_page(temps_core::config::page_index(page))
            .await
            .map_err(AgentError::Database)?;

        Ok((items, total))
    }

    /// Find the latest run targeting a specific trigger source (e.g. an
    /// error_group). Returns None if no run exists. Uses the
    /// `idx_autopilot_runs_trigger_source` index, so this is O(log n) even
    /// with millions of runs.
    pub async fn latest_run_for_trigger_source(
        &self,
        project_id: i32,
        trigger_source_type: &str,
        trigger_source_id: i32,
    ) -> Result<Option<agent_runs::Model>, AgentError> {
        agent_runs::Entity::find()
            .filter(agent_runs::Column::ProjectId.eq(project_id))
            .filter(agent_runs::Column::TriggerSourceType.eq(trigger_source_type))
            .filter(agent_runs::Column::TriggerSourceId.eq(trigger_source_id))
            .order_by(agent_runs::Column::CreatedAt, Order::Desc)
            .one(self.db.as_ref())
            .await
            .map_err(AgentError::Database)
    }

    pub async fn get_run(&self, run_id: i32) -> Result<agent_runs::Model, AgentError> {
        agent_runs::Entity::find_by_id(run_id)
            .one(self.db.as_ref())
            .await
            .map_err(AgentError::Database)?
            .ok_or(AgentError::RunNotFound { run_id })
    }

    /// Verify that `run_id` belongs to `project_id`.
    ///
    /// Returns `Ok(())` when the run exists and its `project_id` matches.
    /// Returns `Err(AgentError::RunNotFound)` in every other case — including
    /// when the run exists but belongs to a *different* project — so that
    /// cross-project callers cannot infer the existence of foreign runs from
    /// the error (no information-disclosure via 403 vs 404 distinction).
    pub async fn ensure_run_in_project(
        &self,
        run_id: i32,
        project_id: i32,
    ) -> Result<(), AgentError> {
        let run = agent_runs::Entity::find_by_id(run_id)
            .one(self.db.as_ref())
            .await
            .map_err(AgentError::Database)?
            .ok_or(AgentError::RunNotFound { run_id })?;

        if run.project_id != project_id {
            tracing::warn!(
                run_id,
                run_project_id = run.project_id,
                requested_project_id = project_id,
                "Cross-project run access rejected: run belongs to project {}, \
                 caller presented project {}",
                run.project_id,
                project_id
            );
            return Err(AgentError::RunNotFound { run_id });
        }

        Ok(())
    }

    pub async fn get_run_with_logs(&self, run_id: i32) -> Result<RunWithLogs, AgentError> {
        let run = self.get_run(run_id).await?;

        let logs = agent_run_logs::Entity::find()
            .filter(agent_run_logs::Column::RunId.eq(run_id))
            .order_by(agent_run_logs::Column::CreatedAt, Order::Asc)
            .all(self.db.as_ref())
            .await
            .map_err(AgentError::Database)?;

        Ok(RunWithLogs { run, logs })
    }

    /// Get logs for a run with ID greater than `after_id` (for SSE streaming)
    pub async fn get_logs_after(
        &self,
        run_id: i32,
        after_id: i64,
    ) -> Result<Vec<agent_run_logs::Model>, AgentError> {
        agent_run_logs::Entity::find()
            .filter(agent_run_logs::Column::RunId.eq(run_id))
            .filter(agent_run_logs::Column::Id.gt(after_id))
            .order_by(agent_run_logs::Column::Id, Order::Asc)
            .all(self.db.as_ref())
            .await
            .map_err(AgentError::Database)
    }

    pub async fn append_log(
        &self,
        run_id: i32,
        level: &str,
        message: &str,
        metadata: Option<serde_json::Value>,
    ) -> Result<agent_run_logs::Model, AgentError> {
        let (message, metadata) = match self.secret_values_for(run_id) {
            Some(values) => (
                redact_values(message, &values),
                metadata.map(|mut metadata| {
                    redact_json(&mut metadata, &values);
                    metadata
                }),
            ),
            None => (message.to_string(), metadata),
        };
        let active = agent_run_logs::ActiveModel {
            run_id: Set(run_id),
            level: Set(level.to_string()),
            message: Set(message),
            metadata: Set(metadata),
            ..Default::default()
        };

        let model = active
            .insert(self.db.as_ref())
            .await
            .map_err(AgentError::Database)?;

        Ok(model)
    }

    /// Return the total estimated_cost_cents spent on runs for the given project today (UTC).
    pub async fn get_daily_spend(&self, project_id: i32) -> Result<i32, AgentError> {
        use sea_orm::sea_query::Expr;

        let today_naive = Utc::now().date_naive().and_time(chrono::NaiveTime::MIN);
        let today_start_utc = chrono::DateTime::<Utc>::from_naive_utc_and_offset(today_naive, Utc);

        let rows = agent_runs::Entity::find()
            .filter(agent_runs::Column::ProjectId.eq(project_id))
            .filter(agent_runs::Column::CreatedAt.gte(today_start_utc))
            .select_only()
            .column_as(
                Expr::col(agent_runs::Column::EstimatedCostCents).sum(),
                "total",
            )
            .into_tuple::<Option<i64>>()
            .all(self.db.as_ref())
            .await
            .map_err(AgentError::Database)?;

        // rows: Vec<Option<i64>>
        // .next() -> Option<Option<i64>>
        // .flatten() -> Option<i64>
        let total = rows.into_iter().next().flatten().unwrap_or(0) as i32;

        Ok(total)
    }

    /// Returns `true` if there is an active cooldown for the project+trigger combo.
    /// A cooldown is active if any run for the same trigger_source_type and trigger_source_id
    /// was created within the last `cooldown_minutes` minutes.
    pub async fn check_cooldown(
        &self,
        project_id: i32,
        trigger_source_type: Option<&str>,
        trigger_source_id: Option<i32>,
        cooldown_minutes: i32,
    ) -> Result<bool, AgentError> {
        let cutoff = Utc::now() - chrono::Duration::minutes(cooldown_minutes as i64);

        let mut query = agent_runs::Entity::find()
            .filter(agent_runs::Column::ProjectId.eq(project_id))
            .filter(agent_runs::Column::CreatedAt.gte(cutoff));

        if let Some(stype) = trigger_source_type {
            query = query.filter(agent_runs::Column::TriggerSourceType.eq(stype));
        }
        if let Some(sid) = trigger_source_id {
            query = query.filter(agent_runs::Column::TriggerSourceId.eq(sid));
        }

        let count = query
            .count(self.db.as_ref())
            .await
            .map_err(AgentError::Database)?;

        Ok(count > 0)
    }

    /// Recover stuck runs after server restart.
    /// Marks all runs in active (non-terminal) states as failed.
    ///
    /// Note on sandboxes: this runs during the plugin *register* phase,
    /// before the temps-sandbox plugin has injected its managed
    /// `RunSandboxService` seam, so the runs' `sandboxes` rows (and their
    /// containers) cannot be released from here. The sandbox plugin's
    /// `initialize_plugin_services` calls
    /// `SandboxService::release_orphaned_agent_run_sandboxes` afterwards,
    /// which releases every sandbox attributed to a now-terminal run.
    pub async fn recover_stuck_runs(&self) -> Result<u64, AgentError> {
        let stuck_runs = agent_runs::Entity::find()
            .filter(agent_runs::Column::Status.is_in(ACTIVE_RUN_STATUSES.iter().copied()))
            .all(self.db.as_ref())
            .await
            .map_err(AgentError::Database)?;

        let count = stuck_runs.len() as u64;

        for run in stuck_runs {
            let mut active: agent_runs::ActiveModel = run.into();
            active.status = Set("failed".to_string());
            active.error_message = Set(Some("Run interrupted by server restart".to_string()));
            active.completed_at = Set(Some(chrono::Utc::now()));
            let _ = active.update(self.db.as_ref()).await;
        }

        if count > 0 {
            tracing::info!("Recovered {} stuck agent run(s) after restart", count);
        }

        Ok(count)
    }

    /// Record that an active run is cancelled, unless it reached a terminal
    /// status first. This only writes the row: the run's next status write
    /// stops it (see [`Self::update_status`]), and
    /// [`AgentExecutor::cancel_run`](crate::services::executor::AgentExecutor::cancel_run)
    /// also stops its sandbox, so call that to cancel a running run.
    pub async fn cancel_run(&self, run_id: i32) -> Result<agent_runs::Model, AgentError> {
        let run = self.get_run(run_id).await?;
        let already_terminal = |status: &str| AgentError::Validation {
            message: format!("Run {run_id} is already in terminal state '{status}'"),
        };

        if TERMINAL_RUN_STATUSES.contains(&run.status.as_str()) {
            return Err(already_terminal(&run.status));
        }

        let updated = agent_runs::Entity::update_many()
            .set(agent_runs::ActiveModel {
                status: Set(CANCELLED_STATUS.to_string()),
                error_message: Set(Some("Cancelled by user".to_string())),
                completed_at: Set(Some(chrono::Utc::now())),
                ..Default::default()
            })
            .filter(agent_runs::Column::Id.eq(run_id))
            .filter(agent_runs::Column::Status.is_not_in(TERMINAL_RUN_STATUSES.iter().copied()))
            .exec_with_returning(self.db.as_ref())
            .await
            .map_err(AgentError::Database)?;

        match updated.into_iter().next() {
            Some(model) => Ok(model),
            // The run finished after the read above; its outcome stands.
            None => Err(already_terminal(&self.get_run(run_id).await?.status)),
        }
    }

    /// Count runs in active (non-terminal) states for a project.
    pub async fn count_active_runs(&self, project_id: i32) -> Result<u64, AgentError> {
        let count = agent_runs::Entity::find()
            .filter(agent_runs::Column::ProjectId.eq(project_id))
            .filter(agent_runs::Column::Status.is_in(ACTIVE_RUN_STATUSES.iter().copied()))
            .count(self.db.as_ref())
            .await
            .map_err(AgentError::Database)?;

        Ok(count)
    }
}

/// `value` as it appears inside a JSON string literal, without the quotes.
fn json_escaped(value: &str) -> Option<String> {
    let quoted = serde_json::to_string(value).ok()?;
    quoted
        .strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .map(str::to_string)
}

fn redact_values(text: &str, values: &[String]) -> String {
    let mut redacted = text.to_string();
    for value in values {
        if redacted.contains(value.as_str()) {
            redacted = redacted.replace(value.as_str(), REDACTED_SECRET);
        }
    }
    redacted
}

fn redact_json(value: &mut serde_json::Value, values: &[String]) {
    match value {
        serde_json::Value::String(text) => *text = redact_values(text, values),
        serde_json::Value::Array(items) => {
            for item in items {
                redact_json(item, values);
            }
        }
        serde_json::Value::Object(map) => {
            for item in map.values_mut() {
                redact_json(item, values);
            }
        }
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase, Value};
    use std::collections::BTreeMap;

    /// Build a MockRow representing a COUNT(*) result for the sea-orm paginator.
    /// The paginator's `num_items()` executes `SELECT COUNT(*) AS num_items ...`
    /// and reads it as `try_get::<i64>("", "num_items")` on Postgres.
    fn count_row(n: i64) -> BTreeMap<String, Value> {
        let mut m = BTreeMap::new();
        m.insert("num_items".to_string(), Value::BigInt(Some(n)));
        m
    }

    /// Build a MockRow representing a SUM result for `get_daily_spend`.
    /// The query uses `.column_as(Expr::col(...).sum(), "total")` and then
    /// `.into_tuple::<Option<i64>>()`. Sea-ORM reads the first column by position
    /// — so the key name doesn't matter, but we use "total" for clarity.
    fn sum_row(n: Option<i64>) -> BTreeMap<String, Value> {
        let mut m = BTreeMap::new();
        m.insert("total".to_string(), Value::BigInt(n));
        m
    }

    fn make_run(id: i32, project_id: i32) -> agent_runs::Model {
        agent_runs::Model {
            id,
            project_id,
            config_id: Some(1),
            agent_id: None,
            trigger_type: "manual".to_string(),
            trigger_source_id: None,
            trigger_source_type: None,
            status: "pending".to_string(),
            branch_name: None,
            commit_sha: None,
            pr_url: None,
            pr_number: None,
            preview_url: None,
            preview_deployment_id: None,
            error_message: None,
            ai_output: None,
            ai_reasoning: None,
            ai_model: None,
            ai_provider: None,
            tokens_input: 0,
            tokens_output: 0,
            estimated_cost_cents: 0,
            files_changed: 0,
            started_at: None,
            completed_at: None,
            created_at: Utc::now(),
            phase: None,
            analysis: None,
            user_context: None,
            ai_session_id: None,
            source: "committed".to_string(),
            ephemeral_yaml: None,

            prompt_text: None,
            workspace_volume: None,
            run_config: None,
            triggered_by_user_id: None,
        }
    }

    fn make_run_with_status(id: i32, project_id: i32, status: &str) -> agent_runs::Model {
        agent_runs::Model {
            status: status.to_string(),
            ..make_run(id, project_id)
        }
    }

    fn finished_fields() -> UpdateRunFields {
        UpdateRunFields {
            status: Some("completed".to_string()),
            phase: Some("completed".to_string()),
            error_message: Some("late".to_string()),
            completed_at: Some(Utc::now()),
            tokens_input: Some(7),
            ..Default::default()
        }
    }

    /// The SQL the service sent, one statement per entry.
    fn statements(db: DatabaseConnection) -> Vec<String> {
        db.into_transaction_log()
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(|statement| statement.sql.clone())
            .collect()
    }

    #[tokio::test]
    async fn a_late_finish_keeps_the_cancelled_outcome_and_records_the_spend() {
        let cancelled = make_run_with_status(1, 42, "cancelled");
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![cancelled.clone()]]) // get_run
                .append_query_results(vec![vec![cancelled]]) // UPDATE
                .into_connection(),
        );
        let svc = AgentRunService::new(db.clone());

        let run = svc
            .update_status(1, finished_fields())
            .await
            .expect("a late finish is not an error");
        drop(svc);

        assert_eq!(run.status, "cancelled");
        let db = Arc::into_inner(db).expect("only reference");
        let log = statements(db);
        let update = log.last().expect("an UPDATE was sent");
        assert!(update.starts_with("UPDATE"), "{update}");
        assert!(update.contains("\"tokens_input\" ="), "{update}");
        for outcome in ["status", "phase", "error_message", "completed_at"] {
            assert!(
                !update.contains(&format!("\"{outcome}\" =")),
                "a late finish wrote {outcome}: {update}"
            );
        }
    }

    #[tokio::test]
    async fn a_cancel_landing_during_a_finish_is_not_overwritten() {
        let cancelled = make_run_with_status(1, 42, "cancelled");
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![make_run_with_status(1, 42, "fixing")]]) // get_run
                // The guarded write matches nothing: the row is cancelled now.
                .append_query_results(vec![Vec::<agent_runs::Model>::new()])
                .append_query_results(vec![vec![cancelled]]) // the outcome-free write
                .into_connection(),
        );
        let svc = AgentRunService::new(db.clone());

        let run = svc
            .update_status(1, finished_fields())
            .await
            .expect("a late finish is not an error");
        drop(svc);

        assert_eq!(run.status, "cancelled");
        let db = Arc::into_inner(db).expect("only reference");
        let log = statements(db);
        assert!(
            log[1].contains("\"status\" <> $"),
            "the finishing write must be conditional on the status: {}",
            log[1]
        );
        assert!(!log[2].contains("\"status\" ="), "{}", log[2]);
    }

    #[tokio::test]
    async fn a_cancelled_run_cannot_move_to_another_active_status() {
        for status in ["analyzing", "pushing", "fix_ready"] {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![make_run_with_status(3, 42, "cancelled")]])
                .into_connection();
            let svc = AgentRunService::new(Arc::new(db));

            let result = svc
                .update_status(
                    3,
                    UpdateRunFields {
                        status: Some(status.to_string()),
                        ..Default::default()
                    },
                )
                .await;

            assert!(
                matches!(result, Err(AgentError::RunCancelled { run_id: 3 })),
                "{status}: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_step_that_loses_the_race_with_a_cancel_stops_the_run() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![make_run_with_status(3, 42, "cloning")]])
            .append_query_results(vec![Vec::<agent_runs::Model>::new()])
            .into_connection();
        let svc = AgentRunService::new(Arc::new(db));

        let result = svc
            .update_status(
                3,
                UpdateRunFields {
                    status: Some("analyzing".to_string()),
                    ..Default::default()
                },
            )
            .await;

        assert!(matches!(
            result,
            Err(AgentError::RunCancelled { run_id: 3 })
        ));
    }

    #[tokio::test]
    async fn cancel_keeps_the_outcome_of_a_run_that_finished_first() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![make_run_with_status(4, 42, "fixing")]])
            .append_query_results(vec![Vec::<agent_runs::Model>::new()]) // guarded write
            .append_query_results(vec![vec![make_run_with_status(4, 42, "completed")]])
            .into_connection();
        let svc = AgentRunService::new(Arc::new(db));

        let error = svc.cancel_run(4).await.expect_err("already finished");

        assert!(
            matches!(&error, AgentError::Validation { message } if message.contains("completed")),
            "{error}"
        );
    }

    #[tokio::test]
    async fn cancel_refuses_a_run_that_already_finished() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![make_run_with_status(5, 42, "failed")]])
            .into_connection();
        let svc = AgentRunService::new(Arc::new(db));

        let error = svc.cancel_run(5).await.expect_err("already finished");

        assert!(
            matches!(&error, AgentError::Validation { message } if message.contains("failed")),
            "{error}"
        );
    }

    /// The same guard against PostgreSQL: the mock tests above cannot run the
    /// `WHERE` clause they assert on.
    #[tokio::test]
    async fn a_cancelled_run_stays_cancelled_in_the_database() {
        use sea_orm::ActiveModelTrait as _;
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

        let test_db = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Docker not available, skipping: {error}");
                return;
            }
            Err(error) => panic!("failed to start the test database: {error}"),
        };
        let project = temps_entities::projects::ActiveModel {
            name: Set("cancel-guard".to_string()),
            slug: Set("cancel-guard".to_string()),
            repo_name: Set("cancel-guard".to_string()),
            repo_owner: Set("owner".to_string()),
            directory: Set(".".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(test_db.connection())
        .await
        .expect("insert project");
        let run = agent_runs::ActiveModel {
            project_id: Set(project.id),
            trigger_type: Set("manual".to_string()),
            status: Set("fixing".to_string()),
            source: Set("committed".to_string()),
            ..Default::default()
        }
        .insert(test_db.connection())
        .await
        .expect("insert run");
        let svc = AgentRunService::new(test_db.connection_arc());

        let cancelled = svc.cancel_run(run.id).await.expect("cancel");
        assert_eq!(cancelled.status, "cancelled");

        let after_finish = svc
            .update_status(run.id, finished_fields())
            .await
            .expect("a late finish is not an error");
        assert_eq!(after_finish.status, "cancelled");
        assert_eq!(
            after_finish.error_message.as_deref(),
            Some("Cancelled by user")
        );
        assert_eq!(after_finish.completed_at, cancelled.completed_at);
        assert_eq!(after_finish.phase, None);
        assert_eq!(after_finish.tokens_input, 7);

        svc.record_run_failure(run.id, "late failure".to_string(), "late failure")
            .await;
        let after_failure = svc.get_run(run.id).await.expect("load");
        assert_eq!(after_failure.status, "cancelled");
        assert_eq!(
            after_failure.error_message.as_deref(),
            Some("Cancelled by user")
        );

        let error = svc.cancel_run(run.id).await.expect_err("already cancelled");
        assert!(matches!(error, AgentError::Validation { .. }), "{error}");
    }

    #[tokio::test]
    async fn test_get_run_not_found() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<agent_runs::Model>::new()])
            .into_connection();
        let svc = AgentRunService::new(Arc::new(db));

        let result = svc.get_run(999).await;
        assert!(matches!(
            result.unwrap_err(),
            AgentError::RunNotFound { run_id: 999 }
        ));
    }

    #[tokio::test]
    async fn test_get_run_success() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![make_run(1, 42)]])
            .into_connection();
        let svc = AgentRunService::new(Arc::new(db));

        let result = svc.get_run(1).await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap().project_id, 42);
    }

    #[tokio::test]
    async fn test_list_runs_success() {
        // Sea-ORM paginator: num_items (COUNT) first, then fetch_page (SELECT)
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![count_row(2)]])
            .append_query_results(vec![vec![make_run(1, 10), make_run(2, 10)]])
            .into_connection();
        let svc = AgentRunService::new(Arc::new(db));

        let result = svc.list_runs(10, None, None).await;
        assert!(result.is_ok());
        let (runs, total) = result.unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!(total, 2);
    }

    #[tokio::test]
    async fn test_list_runs_serve_a_zero_page_size_without_panicking() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![count_row(0)]])
            .append_query_results(vec![Vec::<agent_runs::Model>::new()])
            .append_query_results(vec![vec![count_row(0)]])
            .append_query_results(vec![Vec::<agent_runs::Model>::new()])
            .into_connection();
        let svc = AgentRunService::new(Arc::new(db));

        let (runs, total) = svc.list_runs(10, Some(0), Some(0)).await.unwrap();
        assert_eq!((runs.len(), total), (0, 0));
        let (runs, total) = svc.list_runs_for_agent(3, Some(0), Some(0)).await.unwrap();
        assert_eq!((runs.len(), total), (0, 0));
    }

    #[tokio::test]
    async fn test_check_cooldown_no_recent_runs() {
        // count_row(0) → count = 0 → not on cooldown
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![count_row(0)]])
            .into_connection();
        let svc = AgentRunService::new(Arc::new(db));

        let result = svc
            .check_cooldown(42, Some("error_group"), Some(7), 60)
            .await;
        assert!(result.is_ok());
        assert!(
            !result.unwrap(),
            "cooldown should not be active when count is 0"
        );
    }

    #[tokio::test]
    async fn test_check_cooldown_recent_run_exists() {
        // count_row(1) → count = 1 → on cooldown
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![count_row(1)]])
            .into_connection();
        let svc = AgentRunService::new(Arc::new(db));

        let result = svc
            .check_cooldown(42, Some("error_group"), Some(7), 60)
            .await;
        assert!(result.is_ok());
        assert!(result.unwrap(), "cooldown should be active when count > 0");
    }

    #[tokio::test]
    async fn test_count_active_runs() {
        // count_row(3) → 3 active runs
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![count_row(3)]])
            .into_connection();
        let svc = AgentRunService::new(Arc::new(db));

        let result = svc.count_active_runs(42).await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), 3);
    }

    #[tokio::test]
    async fn test_count_active_runs_zero() {
        // count_row(0) → 0 active runs
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![count_row(0)]])
            .into_connection();
        let svc = AgentRunService::new(Arc::new(db));

        let result = svc.count_active_runs(42).await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), 0);
    }

    #[tokio::test]
    async fn test_get_daily_spend_zero() {
        // sum_row(None) → SUM returned NULL → 0 cents
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![sum_row(None)]])
            .into_connection();
        let svc = AgentRunService::new(Arc::new(db));

        let result = svc.get_daily_spend(42).await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), 0);
    }

    #[tokio::test]
    async fn test_get_daily_spend_with_data() {
        // sum_row(Some(350)) → 350 cents spent today
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![sum_row(Some(350))]])
            .into_connection();
        let svc = AgentRunService::new(Arc::new(db));

        let result = svc.get_daily_spend(42).await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), 350);
    }

    #[tokio::test]
    async fn test_count_active_runs_at_limit() {
        // count_row(5) → 5 active runs (at the concurrent limit)
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![count_row(5)]])
            .into_connection();
        let svc = AgentRunService::new(Arc::new(db));

        let result = svc.count_active_runs(10).await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), 5);
    }

    #[tokio::test]
    async fn test_ensure_run_in_project_matches() {
        // Run belongs to project 42 — same project presented by caller.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![make_run(10, 42)]])
            .into_connection();
        let svc = AgentRunService::new(Arc::new(db));

        let result = svc.ensure_run_in_project(10, 42).await;
        assert!(
            result.is_ok(),
            "should succeed when project_id matches run.project_id"
        );
    }

    #[tokio::test]
    async fn test_ensure_run_in_project_mismatch_returns_run_not_found() {
        // Run belongs to project 42, but caller claims project 99.
        // The helper must return RunNotFound (not Forbidden) to avoid
        // leaking that the run exists in another project.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![make_run(10, 42)]])
            .into_connection();
        let svc = AgentRunService::new(Arc::new(db));

        let result = svc.ensure_run_in_project(10, 99).await;
        assert!(
            matches!(result.unwrap_err(), AgentError::RunNotFound { run_id: 10 }),
            "cross-project access must return RunNotFound, not Forbidden"
        );
    }

    // Verify that all expected active statuses are logically present.
    // This test documents the contract and catches accidental omissions.
    #[test]
    fn test_active_run_statuses_are_well_known() {
        let expected = [
            "pending",
            "cloning",
            "analyzing",
            "fixing",
            "pushing",
            "creating_pr",
            "deploying",
        ];
        // Terminal statuses that must NOT be in the active list
        let terminal = ["completed", "failed", "no_fix"];

        // The test doubles as documentation: none of the terminal statuses
        // should accidentally appear in the active list.
        for status in &terminal {
            assert!(
                !expected.contains(status),
                "Terminal status '{}' must not be in the active-runs filter",
                status
            );
        }
        assert_eq!(expected.len(), 7, "Expected exactly 7 active statuses");
    }

    #[test]
    fn active_and_terminal_status_sets_are_disjoint_and_complete() {
        // Every status a run can hold is either active or terminal —
        // consumers (recover_stuck_runs, count_active_runs, and the
        // sandbox plugin's orphan cleanup) rely on these two sets
        // partitioning the lifecycle with no overlap.
        for s in ACTIVE_RUN_STATUSES {
            assert!(
                !TERMINAL_RUN_STATUSES.contains(s),
                "status '{}' cannot be both active and terminal",
                s
            );
        }
        assert_eq!(ACTIVE_RUN_STATUSES.len(), 7);
        assert_eq!(TERMINAL_RUN_STATUSES.len(), 4);
        assert!(TERMINAL_RUN_STATUSES.contains(&"failed"));
        assert!(TERMINAL_RUN_STATUSES.contains(&"cancelled"));
    }

    #[tokio::test]
    async fn test_make_run_with_status_helper() {
        // Sanity-check the test helper used in other tests
        let run = make_run_with_status(1, 42, "fixing");
        assert_eq!(run.status, "fixing");
        assert_eq!(run.project_id, 42);
        assert_eq!(run.id, 1);
    }

    fn log_row(run_id: i32) -> agent_run_logs::Model {
        agent_run_logs::Model {
            id: 1,
            run_id,
            level: "ai_event".to_string(),
            message: String::new(),
            metadata: None,
            created_at: Utc::now(),
        }
    }

    /// F1: an agent that prints its environment must not persist the secret
    /// values into run logs the project's members can read back.
    #[tokio::test]
    async fn append_log_redacts_registered_secret_values_by_value() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![log_row(5)]])
                .into_connection(),
        );
        let svc = AgentRunService::new(db.clone());
        // No recognisable token prefix: a prefix scrubber would let it through.
        svc.register_secret_values(5, ["plain-db-password-42".to_string()]);

        svc.append_log(
            5,
            "ai_event",
            "export DB_PASSWORD='plain-db-password-42'",
            Some(serde_json::json!({ "tool_output": ["x", "plain-db-password-42"] })),
        )
        .await
        .unwrap();
        drop(svc);

        let statements = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .expect("service dropped")
                .into_transaction_log()
        );
        assert!(!statements.contains("plain-db-password-42"), "{statements}");
        assert!(statements.contains(REDACTED_SECRET), "{statements}");
    }

    #[test]
    fn redaction_is_scoped_to_the_run_and_dropped_when_forgotten() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let svc = AgentRunService::new(Arc::new(db));
        svc.register_secret_values(1, ["run-one-secret".to_string()]);

        assert_eq!(svc.redact(1, "v=run-one-secret"), "v=[redacted]");
        assert_eq!(svc.redact(2, "v=run-one-secret"), "v=run-one-secret");

        svc.forget_secret_values(1);
        assert_eq!(svc.redact(1, "v=run-one-secret"), "v=run-one-secret");
    }

    #[test]
    fn redaction_handles_overlapping_multiline_and_short_values() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let svc = AgentRunService::new(Arc::new(db));
        svc.register_secret_values(
            3,
            [
                "abc".to_string(),
                "token-123".to_string(),
                "token-123-extended".to_string(),
                "-----BEGIN KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n-----END KEY-----"
                    .to_string(),
            ],
        );

        // Too short to redact without shredding unrelated text.
        assert_eq!(svc.redact(3, "abc"), "abc");
        // The longer value is replaced whole, not left as "[redacted]-extended".
        assert_eq!(svc.redact(3, "token-123-extended"), "[redacted]");
        // A single printed line of a file secret is still caught.
        assert_eq!(
            svc.redact(3, "line: MIIEvQIBADANBgkqhkiG9w0BAQEFAASC"),
            "line: [redacted]"
        );
    }

    #[test]
    fn redaction_catches_json_escaped_values() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let svc = AgentRunService::new(Arc::new(db));
        let pem = "-----BEGIN KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n-----END KEY-----";
        svc.register_secret_values(4, [pem.to_string(), r#"pa"ss\word"#.to_string()]);

        // The agent's JSON stream carries both values escaped.
        let line = serde_json::json!({ "type": "tool_result", "content": format!("{pem} / pa\"ss\\word") })
            .to_string();
        let redacted = svc.redact(4, &line);
        assert!(
            !redacted.contains("MIIEvQIBADANBgkqhkiG9w0BAQEFAASC"),
            "{redacted}"
        );
        assert!(!redacted.contains(r#"pa\"ss"#), "{redacted}");
        assert!(
            redacted.contains(r#""[redacted] / [redacted]""#),
            "{redacted}"
        );
    }

    /// A failed run's error is persisted redacted, and its secret values are
    /// dropped afterwards rather than held until the registry cap evicts them.
    #[tokio::test]
    async fn record_run_failure_redacts_then_forgets_secret_values() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![make_run(6, 10)]])
                .append_query_results([vec![make_run(6, 10)]])
                .append_query_results([vec![log_row(6)]])
                .into_connection(),
        );
        let svc = AgentRunService::new(db.clone());
        svc.register_secret_values(6, ["failing-run-secret".to_string()]);

        svc.record_run_failure(
            6,
            "clone failed: token failing-run-secret rejected".to_string(),
            "Analysis failed: token failing-run-secret rejected",
        )
        .await;

        assert!(svc.secret_values_for(6).is_none());
        assert!(svc.redactions.read().unwrap().order.is_empty());
        drop(svc);
        let statements = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .expect("service dropped")
                .into_transaction_log()
        );
        assert!(!statements.contains("failing-run-secret"), "{statements}");
        assert!(statements.contains(REDACTED_SECRET), "{statements}");
    }

    /// A run registered again (an autofixer phase resuming in its sandbox)
    /// keeps its earlier values, gains the new ones, and becomes the most
    /// recent entry, so the cap evicts idle runs before it.
    #[test]
    fn re_registering_a_run_merges_values_and_refreshes_it() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let svc = AgentRunService::new(Arc::new(db));
        svc.register_secret_values(1, ["first-secret".to_string()]);
        for run_id in 2..(MAX_REDACTED_RUNS as i32) {
            svc.register_secret_values(run_id, [format!("secret-for-{run_id}")]);
        }
        svc.register_secret_values(1, ["second-secret".to_string()]);
        // Two more runs overflow the cap: run 2, not the refreshed run 1, goes.
        svc.register_secret_values(1000, ["secret-for-1000".to_string()]);
        svc.register_secret_values(1001, ["secret-for-1001".to_string()]);

        assert_eq!(
            svc.redact(1, "first-secret second-secret"),
            "[redacted] [redacted]"
        );
        assert_eq!(svc.redact(2, "secret-for-2"), "secret-for-2");
        let redactions = svc.redactions.read().unwrap();
        assert_eq!(redactions.order.len(), MAX_REDACTED_RUNS);
        assert_eq!(redactions.order.iter().filter(|id| **id == 1).count(), 1);
    }

    #[test]
    fn redaction_registry_is_bounded() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let svc = AgentRunService::new(Arc::new(db));
        for run_id in 0..(MAX_REDACTED_RUNS as i32 + 10) {
            svc.register_secret_values(run_id, [format!("secret-for-{run_id}")]);
        }
        let redactions = svc.redactions.read().unwrap();
        assert_eq!(redactions.by_run.len(), MAX_REDACTED_RUNS);
        assert_eq!(redactions.order.len(), MAX_REDACTED_RUNS);
        assert!(!redactions.by_run.contains_key(&0));
    }
}
