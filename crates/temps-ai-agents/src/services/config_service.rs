// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use sea_orm::sea_query::{Expr, LockType};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, DatabaseConnection, EntityTrait, QueryFilter,
    QueryOrder, QuerySelect, Set,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use utoipa::ToSchema;

use temps_core::AgentYamlConfig;
use temps_entities::{project_agents, projects, settings};

use super::legacy_encryption::{
    self, check_key, count_row, is_sealed_without_marker, report_unreadable,
    LegacyEncryptionSummary, Unreadable,
};
use crate::error::AgentError;

const ENCRYPTED_AGENT_CONFIG_PREFIX: &str = "temps-encrypted-agent-config-v1:";
/// Named in the log when a stored value does not open.
const TABLE: &str = "project_agents";

/// Result of a YAML sync operation.
pub struct SyncResult {
    pub created: usize,
    pub updated: usize,
    pub deleted: usize,
}

#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct UpsertAgentRequest {
    pub slug: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub enabled: Option<bool>,
    pub ai_provider: Option<String>,
    /// Preferred model identifier for the CLI. `Some("")` clears the stored value.
    pub ai_model: Option<String>,
    /// Plain-text API key — will be encrypted before storage
    pub api_key: Option<String>,
    pub ai_provider_key_id: Option<i32>,
    pub daily_budget_cents: Option<i32>,
    pub max_turns: Option<i32>,
    pub cooldown_minutes: Option<i32>,
    /// Trigger configuration JSON: { "error": { "new_issue": true, "regression": true }, "manual": true }
    pub trigger_config: Option<serde_json::Value>,
    pub prompt: Option<String>,
    pub timeout_seconds: Option<i32>,
    pub deliverable: Option<String>,
    pub branch_prefix: Option<String>,
    pub sandbox_enabled: Option<bool>,
    /// Private config repo containing .claude/ directory (skills, MCP, plugins).
    pub config_repo_url: Option<String>,
    /// Branch of the config repo to use (default: "main").
    pub config_repo_branch: Option<String>,
    /// MCP servers config (Claude Code settings.json mcpServers format).
    /// Credential-bearing legacy inline objects are write-only: normal reads
    /// mask them, and updates must omit this field to preserve existing values.
    pub mcp_servers_config: Option<serde_json::Value>,
    /// Skills config as JSON array.
    pub skills_config: Option<serde_json::Value>,
    /// Tools config as JSON array. Custom-tool webhook URLs and headers are
    /// write-only; omit this field on update to preserve them.
    pub tools_config: Option<serde_json::Value>,
}

/// Generate a short non-secret webhook ID (8 bytes = 16 hex chars) for the URL path.
fn generate_webhook_id() -> String {
    use rand::RngExt;
    let mut bytes = [0u8; 8];
    rand::rng().fill(&mut bytes);
    hex::encode(bytes)
}

/// Generate a cryptographically random webhook token (32 bytes = 64 hex chars) for header auth.
fn generate_webhook_token() -> String {
    use rand::RngExt;
    let mut bytes = [0u8; 32];
    rand::rng().fill(&mut bytes);
    hex::encode(bytes)
}

/// The value `project_agents.webhook_token` holds for `presented`.
///
/// The token is a bearer credential that fires an agent run, and it used to
/// be stored verbatim: anything able to read the column — a database dump, a
/// backup, a read-only replica — could trigger every project's agents. The
/// row keeps a SHA-256 digest instead, the same at-rest form API keys,
/// deployment tokens and node tokens already use, and
/// `handlers::trigger::webhook_trigger` hashes what the caller presented
/// before comparing.
pub(crate) fn stored_webhook_token(presented: &str) -> String {
    temps_core::crypto::sha256_hex(presented)
}

/// A persisted agent, plus the webhook token this call minted, if any.
///
/// The plaintext exists only on the response that creates it — the row holds
/// its digest — which is how every other credential Temps mints is handed
/// over. Whoever loses it turns the webhook trigger off and on again to mint
/// a new one.
#[derive(Debug)]
pub struct MintedAgent {
    pub agent: project_agents::Model,
    pub minted_webhook_token: Option<String>,
}

/// Check if webhook trigger is enabled in a trigger_config JSON value.
fn is_webhook_enabled(trigger_config: &serde_json::Value) -> bool {
    trigger_config
        .get("webhook")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// A part of an agent's configuration that is stored sealed.
#[derive(Debug, Clone, Copy)]
enum AgentConfigField {
    McpServers,
    Tools,
}

impl AgentConfigField {
    /// Where its values are stored, which they are sealed for.
    fn place(self) -> &'static str {
        match self {
            Self::McpServers => "project_agents.mcp_servers_config",
            Self::Tools => "project_agents.tools_config",
        }
    }

    fn column(self) -> &'static str {
        match self {
            Self::McpServers => "mcp_servers_config",
            Self::Tools => "tools_config",
        }
    }
}

impl std::fmt::Display for AgentConfigField {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::McpServers => "MCP configuration",
            Self::Tools => "tools configuration",
        })
    }
}

pub struct AgentConfigService {
    db: Arc<DatabaseConnection>,
    encryption_service: Arc<temps_core::EncryptionService>,
}

impl AgentConfigService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        encryption_service: Arc<temps_core::EncryptionService>,
    ) -> Self {
        Self {
            db,
            encryption_service,
        }
    }

    fn encrypt_agent_config(
        &self,
        value: Option<serde_json::Value>,
        field: AgentConfigField,
    ) -> Result<Option<serde_json::Value>, AgentError> {
        let place = field.place();
        value
            .map(|value| {
                let serialized =
                    serde_json::to_string(&value).map_err(|error| AgentError::Validation {
                        message: format!("Failed to serialize agent {field}: {error}"),
                    })?;
                self.encryption_service
                    .encrypt_string_in(place, &serialized)
                    .map(|encrypted| {
                        serde_json::Value::String(format!(
                            "{ENCRYPTED_AGENT_CONFIG_PREFIX}{encrypted}"
                        ))
                    })
                    .map_err(|error| AgentError::EncryptionError {
                        message: format!("Failed to encrypt agent {field}: {error}"),
                    })
            })
            .transpose()
    }

    /// Why the start-up run leaves a stored value alone although it is not
    /// usable. `None` for one that opens and for plain text.
    fn unreadable_agent_config(
        &self,
        value: &serde_json::Value,
        field: AgentConfigField,
    ) -> Option<Unreadable> {
        let raw = value.as_str()?;
        if raw.starts_with(ENCRYPTED_AGENT_CONFIG_PREFIX) {
            return self
                .decrypt_agent_config(Some(value.clone()), field)
                .is_err()
                .then_some(Unreadable::DoesNotOpen);
        }
        is_sealed_without_marker(&self.encryption_service, raw).then_some(Unreadable::NoMarker)
    }

    fn is_plain_agent_config(&self, value: &serde_json::Value) -> bool {
        !value.as_str().is_some_and(|raw| {
            raw.starts_with(ENCRYPTED_AGENT_CONFIG_PREFIX)
                || is_sealed_without_marker(&self.encryption_service, raw)
        })
    }

    fn reject_masked_agent_config(
        value: &serde_json::Value,
        field: AgentConfigField,
    ) -> Result<(), AgentError> {
        fn contains_masked_sentinel(value: &serde_json::Value) -> bool {
            match value {
                serde_json::Value::String(value) => value == "***",
                serde_json::Value::Array(values) => values.iter().any(contains_masked_sentinel),
                serde_json::Value::Object(values) => values.values().any(contains_masked_sentinel),
                _ => false,
            }
        }

        if contains_masked_sentinel(value) {
            return Err(AgentError::Validation {
                message: format!(
                    "Agent {field} contains the masked sentinel '***'; omit the field to preserve write-only credentials"
                ),
            });
        }
        Ok(())
    }

    fn decrypt_agent_config(
        &self,
        value: Option<serde_json::Value>,
        field: AgentConfigField,
    ) -> Result<Option<serde_json::Value>, AgentError> {
        value
            .map(|value| {
                let Some(encrypted) = value
                    .as_str()
                    .and_then(|raw| raw.strip_prefix(ENCRYPTED_AGENT_CONFIG_PREFIX))
                else {
                    return Ok(value);
                };
                let serialized =
                    self.encryption_service
                        .decrypt_string(encrypted)
                        .map_err(|error| AgentError::EncryptionError {
                            message: format!("Failed to decrypt agent {field}: {error}"),
                        })?;
                serde_json::from_str(&serialized).map_err(|error| AgentError::Validation {
                    message: format!("Failed to deserialize decrypted agent {field}: {error}"),
                })
            })
            .transpose()
    }

    fn decrypt_agent_model(
        &self,
        mut model: project_agents::Model,
    ) -> Result<project_agents::Model, AgentError> {
        model.mcp_servers_config =
            self.decrypt_agent_config(model.mcp_servers_config, AgentConfigField::McpServers)?;
        model.tools_config =
            self.decrypt_agent_config(model.tools_config, AgentConfigField::Tools)?;
        Ok(model)
    }

    fn decrypt_agent_models(
        &self,
        models: Vec<project_agents::Model>,
    ) -> Result<Vec<project_agents::Model>, AgentError> {
        models
            .into_iter()
            .map(|model| self.decrypt_agent_model(model))
            .collect()
    }

    /// Encrypt the inline configurations an earlier release saved as plain
    /// text, one row at a time. What is already encrypted is never replaced:
    /// a value that does not open is reported and stays as it is.
    pub async fn encrypt_legacy_inline_configs(
        &self,
    ) -> Result<LegacyEncryptionSummary, AgentError> {
        let agents = project_agents::Entity::find()
            .order_by_asc(project_agents::Column::Id)
            .all(self.db.as_ref())
            .await?;
        let mut summary = LegacyEncryptionSummary::default();
        let mut plain = Vec::new();
        for agent in agents {
            let mut has_plain = false;
            for (field, value) in [
                (AgentConfigField::McpServers, &agent.mcp_servers_config),
                (AgentConfigField::Tools, &agent.tools_config),
            ] {
                let Some(value) = value else { continue };
                if let Some(reason) = self.unreadable_agent_config(value, field) {
                    summary.unreadable += 1;
                    report_unreadable(TABLE, agent.id, field.column(), reason);
                }
                has_plain |= self.is_plain_agent_config(value);
            }
            if has_plain {
                plain.push(agent.id);
            }
        }
        if plain.is_empty() {
            return Ok(summary);
        }
        check_key(
            self.db.as_ref(),
            &self.encryption_service,
            "Agent configuration",
        )
        .await?;
        for id in plain {
            count_row(
                &mut summary,
                TABLE,
                id,
                self.encrypt_plain_agent_configs(id).await,
            )?;
        }
        Ok(summary)
    }

    /// Encrypt what is plain text in one agent. `false` when nothing is any
    /// more. The row is read under its lock, so an edit made meanwhile wins.
    async fn encrypt_plain_agent_configs(&self, id: i32) -> Result<bool, AgentError> {
        let txn = legacy_encryption::begin(self.db.as_ref()).await?;
        let Some(agent) = project_agents::Entity::find_by_id(id)
            .lock(LockType::NoKeyUpdate)
            .one(&txn)
            .await?
        else {
            return Ok(false);
        };
        let mut update = project_agents::Entity::update_many();
        let mut changed = false;
        for (column, field, value) in [
            (
                project_agents::Column::McpServersConfig,
                AgentConfigField::McpServers,
                agent.mcp_servers_config,
            ),
            (
                project_agents::Column::ToolsConfig,
                AgentConfigField::Tools,
                agent.tools_config,
            ),
        ] {
            let Some(value) = value.filter(|value| self.is_plain_agent_config(value)) else {
                continue;
            };
            let encrypted = self.encrypt_agent_config(Some(value.clone()), field)?;
            if self.decrypt_agent_config(encrypted.clone(), field)? != Some(value) {
                return Err(AgentError::EncryptionError {
                    message: format!("The encrypted {field} does not read back as the original"),
                });
            }
            update = update.col_expr(column, Expr::value(encrypted));
            changed = true;
        }
        if !changed {
            return Ok(false);
        }
        // Not through the active model: the agent itself does not change.
        update
            .filter(project_agents::Column::Id.eq(id))
            .exec(&txn)
            .await?;
        txn.commit().await?;
        Ok(true)
    }

    /// Read the platform's configured default AI provider from agent_sandbox settings.
    /// Falls back to `"claude_cli"` when no settings exist yet.
    async fn platform_default_provider(&self) -> String {
        let record = settings::Entity::find_by_id(1)
            .one(self.db.as_ref())
            .await
            .ok()
            .flatten();

        record
            .as_ref()
            .and_then(|r| r.data.get("agent_sandbox"))
            .and_then(|v| v.get("default_provider"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("claude_cli")
            .to_string()
    }

    /// Get the first agent for a project (backward compat — prefer list_agents or get_agent_by_id)
    pub async fn get_config(
        &self,
        project_id: i32,
    ) -> Result<Option<project_agents::Model>, AgentError> {
        let config = project_agents::Entity::find()
            .filter(project_agents::Column::ProjectId.eq(project_id))
            .one(self.db.as_ref())
            .await
            .map_err(AgentError::Database)?;

        config
            .map(|model| self.decrypt_agent_model(model))
            .transpose()
    }

    /// Get a specific agent by ID
    pub async fn get_agent_by_id(
        &self,
        agent_id: i32,
    ) -> Result<Option<project_agents::Model>, AgentError> {
        project_agents::Entity::find_by_id(agent_id)
            .one(self.db.as_ref())
            .await
            .map_err(AgentError::Database)?
            .map(|model| self.decrypt_agent_model(model))
            .transpose()
    }

    /// List all agents for a project
    pub async fn list_agents(
        &self,
        project_id: i32,
    ) -> Result<Vec<project_agents::Model>, AgentError> {
        let models = project_agents::Entity::find()
            .filter(project_agents::Column::ProjectId.eq(project_id))
            .all(self.db.as_ref())
            .await
            .map_err(AgentError::Database)?;
        self.decrypt_agent_models(models)
    }

    /// List the enabled, cron-scheduled agents that are due at `now`.
    ///
    /// The cron scheduler used to load *every* enabled agent once a minute
    /// (`list_all_enabled_agents`, removed with this query), decrypt every
    /// agent's provider credentials, and then discard
    /// all but the handful with a `schedule.cron` entry — 1,440 full table
    /// scans a day on an instance where nothing may be scheduled at all.
    ///
    /// Two predicates narrow it at the database:
    /// - the JSONB test excludes agents with no cron schedule outright, so
    ///   they never come back and never need a due time;
    /// - `cron_next_run_at IS NULL OR <= now` selects only the agents whose
    ///   turn it is. NULL means "not computed yet" (new agent, or a schedule
    ///   edit that reset it) and is seeded by the scheduler on that tick.
    ///
    /// Deliberately does **not** decrypt: the scheduler only reads
    /// `trigger_config` and identifiers, and the executor re-loads the agent
    /// with credentials when a run actually starts. Decrypting here would
    /// mean touching every scheduled agent's secrets once a minute for no
    /// reason.
    pub async fn list_due_cron_agents(
        &self,
        now: temps_core::UtcDateTime,
    ) -> Result<Vec<project_agents::Model>, AgentError> {
        Self::due_cron_agents_query(now)
            .all(self.db.as_ref())
            .await
            .map_err(AgentError::Database)
    }

    /// The due-selection predicate behind [`Self::list_due_cron_agents`],
    /// split out so it can be asserted in a unit test without a database.
    fn due_cron_agents_query(
        now: temps_core::UtcDateTime,
    ) -> sea_orm::Select<project_agents::Entity> {
        project_agents::Entity::find()
            .filter(project_agents::Column::Enabled.eq(true))
            .filter(Expr::cust(
                "(trigger_config -> 'schedule' ->> 'cron') IS NOT NULL",
            ))
            .filter(
                Condition::any()
                    .add(project_agents::Column::CronNextRunAt.is_null())
                    .add(project_agents::Column::CronNextRunAt.lte(now)),
            )
    }

    /// Record when a cron-scheduled agent is next due.
    ///
    /// Written with `update_many` + `col_expr` so the scheduler only ever
    /// touches its own column: an ActiveModel save would round-trip (and
    /// could re-encrypt or clobber) the agent's credentials and config.
    pub async fn set_cron_next_run_at(
        &self,
        agent_id: i32,
        next_run_at: temps_core::UtcDateTime,
    ) -> Result<(), AgentError> {
        project_agents::Entity::update_many()
            .col_expr(
                project_agents::Column::CronNextRunAt,
                Expr::value(next_run_at),
            )
            .filter(project_agents::Column::Id.eq(agent_id))
            .exec(self.db.as_ref())
            .await
            .map_err(AgentError::Database)?;
        Ok(())
    }

    /// List enabled agents that match a trigger type for a project.
    /// Checks the `trigger_config` JSONB for matching trigger types.
    pub async fn list_agents_for_trigger(
        &self,
        project_id: i32,
        trigger_type: &str,
    ) -> Result<Vec<project_agents::Model>, AgentError> {
        let all_agents = self.list_agents(project_id).await?;
        Ok(all_agents
            .into_iter()
            .filter(|a| {
                if !a.enabled {
                    return false;
                }
                match trigger_type {
                    "new_issue" => a
                        .trigger_config
                        .get("error")
                        .and_then(|e| e.get("new_issue"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    "regression" => a
                        .trigger_config
                        .get("error")
                        .and_then(|e| e.get("regression"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    "monitoring_downtime" => a
                        .trigger_config
                        .get("monitoring")
                        .and_then(|m| m.get("downtime"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    "monitoring_latency_spike" => a
                        .trigger_config
                        .get("monitoring")
                        .and_then(|m| m.get("latency_spike"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    "deploy_production" => a
                        .trigger_config
                        .get("deploy")
                        .and_then(|d| d.get("production"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    "deploy_preview" => a
                        .trigger_config
                        .get("deploy")
                        .and_then(|d| d.get("preview"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    "manual" => a
                        .trigger_config
                        .get("manual")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true),
                    "schedule" => a
                        .trigger_config
                        .get("schedule")
                        .and_then(|s| s.get("cron"))
                        .and_then(|v| v.as_str())
                        .is_some(),
                    "webhook" => a
                        .trigger_config
                        .get("webhook")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    _ => false,
                }
            })
            .collect())
    }

    pub async fn upsert_config(
        &self,
        project_id: i32,
        request: UpsertAgentRequest,
    ) -> Result<project_agents::Model, AgentError> {
        validate_agent_request(&request)?;

        // Validate: project must have a git provider connection with write access.
        // Autopilot pushes branches and creates PRs — it cannot work with public repos
        // or read-only connections.
        if request.enabled.unwrap_or(false) {
            let project = projects::Entity::find_by_id(project_id)
                .one(self.db.as_ref())
                .await
                .map_err(AgentError::Database)?
                .ok_or(AgentError::ProjectNotFound { project_id })?;

            if project.git_provider_connection_id.is_none() {
                return Err(AgentError::Validation {
                    message: format!(
                        "Autopilot requires a git provider connection with write access (GitHub App or PAT). \
                         Project {} has no git provider connected.",
                        project_id
                    ),
                });
            }
        }

        // Encrypt the API key if provided
        let encrypted_key = if let Some(ref raw_key) = request.api_key {
            if raw_key.is_empty() {
                return Err(AgentError::Validation {
                    message: "API key cannot be empty".to_string(),
                });
            }
            let encrypted = self
                .encryption_service
                .encrypt_string_in("project_agents.api_key_encrypted", raw_key)
                .map_err(|e| AgentError::EncryptionError {
                    message: format!(
                        "Failed to encrypt API key for project {}: {}",
                        project_id, e
                    ),
                })?;
            Some(encrypted)
        } else {
            None
        };

        let existing = self.get_config(project_id).await?;

        if let Some(existing_config) = existing {
            // Update existing config
            let mut active: project_agents::ActiveModel = existing_config.into();

            if let Some(enabled) = request.enabled {
                active.enabled = Set(enabled);
            }
            if let Some(provider) = request.ai_provider {
                if provider.is_empty() {
                    return Err(AgentError::Validation {
                        message: "AI provider cannot be empty".to_string(),
                    });
                }
                active.ai_provider = Set(provider);
            }
            if let Some(model) = request.ai_model {
                // Empty string is the convention for "clear the stored model"
                active.ai_model = Set(if model.is_empty() { None } else { Some(model) });
            }
            if let Some(encrypted) = encrypted_key {
                active.api_key_encrypted = Set(Some(encrypted));
            }
            if let Some(key_id) = request.ai_provider_key_id {
                active.ai_provider_key_id = Set(Some(key_id));
            }
            if let Some(budget) = request.daily_budget_cents {
                if budget < 0 {
                    return Err(AgentError::Validation {
                        message: "Daily budget cannot be negative".to_string(),
                    });
                }
                active.daily_budget_cents = Set(budget);
            }
            if let Some(max_turns) = request.max_turns {
                if max_turns < 1 {
                    return Err(AgentError::Validation {
                        message: "max_turns must be at least 1".to_string(),
                    });
                }
                active.max_turns = Set(max_turns);
            }
            if let Some(cooldown) = request.cooldown_minutes {
                if cooldown < 0 {
                    return Err(AgentError::Validation {
                        message: "Cooldown minutes cannot be negative".to_string(),
                    });
                }
                active.cooldown_minutes = Set(cooldown);
            }
            if let Some(trigger_config) = request.trigger_config {
                active.trigger_config = Set(trigger_config);
                // A schedule edit must not keep firing on the old schedule:
                // clearing the due time has the cron scheduler recompute it from
                // the new `trigger_config` on its next tick.
                active.cron_next_run_at = Set(None);
            }
            if let Some(prompt) = request.prompt {
                active.prompt = Set(Some(prompt));
            }
            if let Some(timeout_seconds) = request.timeout_seconds {
                active.timeout_seconds = Set(timeout_seconds);
            }
            if let Some(deliverable) = request.deliverable {
                active.deliverable = Set(deliverable);
            }
            if let Some(slug) = request.slug {
                active.slug = Set(slug);
            }
            if let Some(name) = request.name {
                active.name = Set(name);
            }
            if let Some(description) = request.description {
                active.description = Set(Some(description));
            }
            if let Some(prefix) = request.branch_prefix {
                active.branch_prefix = Set(prefix);
            }
            if let Some(sandbox_enabled) = request.sandbox_enabled {
                active.sandbox_enabled = Set(Some(sandbox_enabled));
            }
            if let Some(ref config_repo_url) = request.config_repo_url {
                active.config_repo_url = Set(Some(config_repo_url.clone()));
            }
            if let Some(ref config_repo_branch) = request.config_repo_branch {
                active.config_repo_branch = Set(Some(config_repo_branch.clone()));
            }

            let model = active
                .update(self.db.as_ref())
                .await
                .map_err(AgentError::Database)?;

            Ok(model)
        } else {
            // Insert new config with defaults
            let default_trigger_config = serde_json::json!({
                "error": { "new_issue": true, "regression": true },
                "manual": true
            });
            let trigger_config = request.trigger_config.unwrap_or(default_trigger_config);
            // This path returns no token to anyone (the response masked it
            // before this change too), so only the digest is kept.
            let (webhook_id, webhook_token) = if is_webhook_enabled(&trigger_config) {
                (
                    Some(generate_webhook_id()),
                    Some(stored_webhook_token(&generate_webhook_token())),
                )
            } else {
                (None, None)
            };
            let default_provider = self.platform_default_provider().await;
            let active = project_agents::ActiveModel {
                project_id: Set(project_id),
                slug: Set(request
                    .slug
                    .unwrap_or_else(|| format!("agent-{}", project_id))),
                name: Set(request.name.unwrap_or_else(|| "Default Agent".to_string())),
                description: Set(request.description),
                source: Set("dashboard".to_string()),
                enabled: Set(request.enabled.unwrap_or(false)),
                trigger_config: Set(trigger_config),
                prompt: Set(request.prompt),
                ai_provider: Set(request.ai_provider.unwrap_or(default_provider)),
                ai_model: Set(request.ai_model.filter(|m| !m.is_empty())),
                api_key_encrypted: Set(encrypted_key),
                ai_provider_key_id: Set(request.ai_provider_key_id),
                max_turns: Set(request.max_turns.unwrap_or(10)),
                timeout_seconds: Set(request.timeout_seconds.unwrap_or(600)),
                daily_budget_cents: Set(request.daily_budget_cents.unwrap_or(500)),
                cooldown_minutes: Set(request.cooldown_minutes.unwrap_or(60)),
                branch_prefix: Set(request.branch_prefix.unwrap_or_default()),
                deliverable: Set(request
                    .deliverable
                    .unwrap_or_else(|| "pull_request".to_string())),
                sandbox_enabled: Set(request.sandbox_enabled),
                config_repo_url: Set(request.config_repo_url),
                config_repo_branch: Set(request.config_repo_branch),
                webhook_id: Set(webhook_id),
                webhook_token: Set(webhook_token),
                ..Default::default()
            };

            let model = active
                .insert(self.db.as_ref())
                .await
                .map_err(AgentError::Database)?;

            Ok(model)
        }
    }

    pub async fn delete_config(&self, project_id: i32) -> Result<(), AgentError> {
        let config = self
            .get_config(project_id)
            .await?
            .ok_or(AgentError::ConfigNotFound { project_id })?;

        let active: project_agents::ActiveModel = config.into();
        active
            .delete(self.db.as_ref())
            .await
            .map_err(AgentError::Database)?;

        Ok(())
    }

    /// Find an agent by its webhook ID (non-secret, used in URL path).
    /// Used by the public webhook trigger endpoint.
    pub async fn get_agent_by_webhook_id(
        &self,
        webhook_id: &str,
    ) -> Result<Option<project_agents::Model>, AgentError> {
        project_agents::Entity::find()
            .filter(project_agents::Column::WebhookId.eq(webhook_id))
            .one(self.db.as_ref())
            .await
            .map_err(AgentError::Database)?
            .map(|model| self.decrypt_agent_model(model))
            .transpose()
    }

    /// Get a specific agent by slug for a project.
    pub async fn get_agent_by_slug(
        &self,
        project_id: i32,
        slug: &str,
    ) -> Result<Option<project_agents::Model>, AgentError> {
        project_agents::Entity::find()
            .filter(project_agents::Column::ProjectId.eq(project_id))
            .filter(project_agents::Column::Slug.eq(slug))
            .one(self.db.as_ref())
            .await
            .map_err(AgentError::Database)?
            .map(|model| self.decrypt_agent_model(model))
            .transpose()
    }

    /// Create a new agent for a project (dashboard source).
    ///
    /// Returns the webhook token alongside the agent when this call minted
    /// one: that response is the only place its plaintext exists (see
    /// [`MintedAgent`]).
    pub async fn create_agent(
        &self,
        project_id: i32,
        request: UpsertAgentRequest,
    ) -> Result<MintedAgent, AgentError> {
        validate_agent_request(&request)?;

        let slug = match &request.slug {
            Some(s) if !s.is_empty() => s.clone(),
            _ => {
                return Err(AgentError::Validation {
                    message: "Agent slug is required".to_string(),
                })
            }
        };
        let name = match &request.name {
            Some(n) if !n.is_empty() => n.clone(),
            _ => {
                return Err(AgentError::Validation {
                    message: "Agent name is required".to_string(),
                })
            }
        };

        // Validate git connection if enabled
        if request.enabled.unwrap_or(false) {
            let project = projects::Entity::find_by_id(project_id)
                .one(self.db.as_ref())
                .await
                .map_err(AgentError::Database)?
                .ok_or(AgentError::ProjectNotFound { project_id })?;

            if project.git_provider_connection_id.is_none() {
                return Err(AgentError::Validation {
                    message: format!(
                        "Autopilot requires a git provider connection with write access (GitHub App or PAT). \
                         Project {} has no git provider connected.",
                        project_id
                    ),
                });
            }
        }

        // Encrypt the API key if provided
        let encrypted_key = if let Some(ref raw_key) = request.api_key {
            if raw_key.is_empty() {
                return Err(AgentError::Validation {
                    message: "API key cannot be empty".to_string(),
                });
            }
            let encrypted = self
                .encryption_service
                .encrypt_string_in("project_agents.api_key_encrypted", raw_key)
                .map_err(|e| AgentError::EncryptionError {
                    message: format!(
                        "Failed to encrypt API key for project {}: {}",
                        project_id, e
                    ),
                })?;
            Some(encrypted)
        } else {
            None
        };

        let default_trigger_config = serde_json::json!({
            "error": { "new_issue": true, "regression": true },
            "manual": true
        });

        let trigger_config = request.trigger_config.unwrap_or(default_trigger_config);

        // Auto-generate webhook token if webhook trigger is enabled. The
        // plaintext goes back on this one response; the row keeps its digest.
        let (webhook_id, minted_webhook_token) = if is_webhook_enabled(&trigger_config) {
            (Some(generate_webhook_id()), Some(generate_webhook_token()))
        } else {
            (None, None)
        };
        let webhook_token = minted_webhook_token.as_deref().map(stored_webhook_token);
        if let Some(value) = request.mcp_servers_config.as_ref() {
            Self::reject_masked_agent_config(value, AgentConfigField::McpServers)?;
        }
        if let Some(value) = request.tools_config.as_ref() {
            Self::reject_masked_agent_config(value, AgentConfigField::Tools)?;
        }
        let mcp_servers_config =
            self.encrypt_agent_config(request.mcp_servers_config, AgentConfigField::McpServers)?;
        let tools_config =
            self.encrypt_agent_config(request.tools_config, AgentConfigField::Tools)?;

        let default_provider = self.platform_default_provider().await;
        let active = project_agents::ActiveModel {
            project_id: Set(project_id),
            slug: Set(slug),
            name: Set(name),
            description: Set(request.description),
            source: Set("dashboard".to_string()),
            enabled: Set(request.enabled.unwrap_or(false)),
            trigger_config: Set(trigger_config),
            prompt: Set(request.prompt),
            ai_provider: Set(request.ai_provider.unwrap_or(default_provider)),
            ai_model: Set(request.ai_model.filter(|m| !m.is_empty())),
            api_key_encrypted: Set(encrypted_key),
            ai_provider_key_id: Set(request.ai_provider_key_id),
            max_turns: Set(request.max_turns.unwrap_or(25)),
            timeout_seconds: Set(request.timeout_seconds.unwrap_or(600)),
            daily_budget_cents: Set(request.daily_budget_cents.unwrap_or(500)),
            cooldown_minutes: Set(request.cooldown_minutes.unwrap_or(30)),
            branch_prefix: Set(request
                .branch_prefix
                .unwrap_or_else(|| "agents/".to_string())),
            deliverable: Set(request
                .deliverable
                .unwrap_or_else(|| "pull_request".to_string())),
            sandbox_enabled: Set(request.sandbox_enabled),
            config_repo_url: Set(request.config_repo_url),
            config_repo_branch: Set(request.config_repo_branch),
            mcp_servers_config: Set(mcp_servers_config),
            skills_config: Set(request.skills_config),
            tools_config: Set(tools_config),
            webhook_id: Set(webhook_id),
            webhook_token: Set(webhook_token),
            ..Default::default()
        };

        let model = active
            .insert(self.db.as_ref())
            .await
            .map_err(AgentError::Database)?;

        Ok(MintedAgent {
            agent: self.decrypt_agent_model(model)?,
            minted_webhook_token,
        })
    }

    /// Update an agent identified by slug for a project.
    ///
    /// Turning the webhook trigger on mints a token; like
    /// [`Self::create_agent`], this response is the only place its plaintext
    /// exists (see [`MintedAgent`]).
    pub async fn update_agent(
        &self,
        project_id: i32,
        slug: &str,
        request: UpsertAgentRequest,
    ) -> Result<MintedAgent, AgentError> {
        validate_agent_request(&request)?;
        let mut minted_webhook_token = None;

        let existing = self
            .get_agent_by_slug(project_id, slug)
            .await?
            .ok_or_else(|| AgentError::AgentNotFound {
                project_id,
                slug: slug.to_string(),
            })?;

        let existing_has_webhook = existing.webhook_id.is_some();

        // Validate git connection if being enabled
        if request.enabled.unwrap_or(false) && !existing.enabled {
            let project = projects::Entity::find_by_id(project_id)
                .one(self.db.as_ref())
                .await
                .map_err(AgentError::Database)?
                .ok_or(AgentError::ProjectNotFound { project_id })?;

            if project.git_provider_connection_id.is_none() {
                return Err(AgentError::Validation {
                    message: format!(
                        "Autopilot requires a git provider connection with write access (GitHub App or PAT). \
                         Project {} has no git provider connected.",
                        project_id
                    ),
                });
            }
        }

        // Encrypt the API key if provided
        let encrypted_key = if let Some(ref raw_key) = request.api_key {
            if raw_key.is_empty() {
                return Err(AgentError::Validation {
                    message: "API key cannot be empty".to_string(),
                });
            }
            let encrypted = self
                .encryption_service
                .encrypt_string_in("project_agents.api_key_encrypted", raw_key)
                .map_err(|e| AgentError::EncryptionError {
                    message: format!(
                        "Failed to encrypt API key for project {}: {}",
                        project_id, e
                    ),
                })?;
            Some(encrypted)
        } else {
            None
        };

        let mut active: project_agents::ActiveModel = existing.into();

        if let Some(enabled) = request.enabled {
            active.enabled = Set(enabled);
        }
        if let Some(provider) = request.ai_provider {
            if provider.is_empty() {
                return Err(AgentError::Validation {
                    message: "AI provider cannot be empty".to_string(),
                });
            }
            active.ai_provider = Set(provider);
        }
        if let Some(model) = request.ai_model {
            active.ai_model = Set(if model.is_empty() { None } else { Some(model) });
        }
        if let Some(encrypted) = encrypted_key {
            active.api_key_encrypted = Set(Some(encrypted));
        }
        if let Some(key_id) = request.ai_provider_key_id {
            active.ai_provider_key_id = Set(Some(key_id));
        }
        if let Some(budget) = request.daily_budget_cents {
            if budget < 0 {
                return Err(AgentError::Validation {
                    message: "Daily budget cannot be negative".to_string(),
                });
            }
            active.daily_budget_cents = Set(budget);
        }
        if let Some(max_turns) = request.max_turns {
            if max_turns < 1 {
                return Err(AgentError::Validation {
                    message: "max_turns must be at least 1".to_string(),
                });
            }
            active.max_turns = Set(max_turns);
        }
        if let Some(cooldown) = request.cooldown_minutes {
            if cooldown < 0 {
                return Err(AgentError::Validation {
                    message: "Cooldown minutes cannot be negative".to_string(),
                });
            }
            active.cooldown_minutes = Set(cooldown);
        }
        if let Some(trigger_config) = request.trigger_config {
            // Auto-manage webhook ID + token when trigger_config changes
            if is_webhook_enabled(&trigger_config) {
                if !existing_has_webhook {
                    // Turning the trigger on mints a token: hand the
                    // plaintext back on this response, keep its digest.
                    let token = generate_webhook_token();
                    active.webhook_id = Set(Some(generate_webhook_id()));
                    active.webhook_token = Set(Some(stored_webhook_token(&token)));
                    minted_webhook_token = Some(token);
                }
            } else {
                active.webhook_id = Set(None);
                active.webhook_token = Set(None);
            }
            active.trigger_config = Set(trigger_config);
            // A schedule edit must not keep firing on the old schedule:
            // clearing the due time has the cron scheduler recompute it from
            // the new `trigger_config` on its next tick.
            active.cron_next_run_at = Set(None);
        }
        if let Some(prompt) = request.prompt {
            active.prompt = Set(Some(prompt));
        }
        if let Some(timeout_seconds) = request.timeout_seconds {
            active.timeout_seconds = Set(timeout_seconds);
        }
        if let Some(deliverable) = request.deliverable {
            active.deliverable = Set(deliverable);
        }
        if let Some(new_slug) = request.slug {
            active.slug = Set(new_slug);
        }
        if let Some(name) = request.name {
            active.name = Set(name);
        }
        if let Some(description) = request.description {
            active.description = Set(Some(description));
        }
        if let Some(prefix) = request.branch_prefix {
            active.branch_prefix = Set(prefix);
        }
        if let Some(sandbox_enabled) = request.sandbox_enabled {
            active.sandbox_enabled = Set(Some(sandbox_enabled));
        }
        if let Some(ref config_repo_url) = request.config_repo_url {
            active.config_repo_url = Set(Some(config_repo_url.clone()));
        }
        if let Some(ref config_repo_branch) = request.config_repo_branch {
            active.config_repo_branch = Set(Some(config_repo_branch.clone()));
        }
        if let Some(mcp) = request.mcp_servers_config {
            Self::reject_masked_agent_config(&mcp, AgentConfigField::McpServers)?;
            active.mcp_servers_config =
                Set(self.encrypt_agent_config(Some(mcp), AgentConfigField::McpServers)?);
        }
        if let Some(skills) = request.skills_config {
            active.skills_config = Set(Some(skills));
        }
        if let Some(tools) = request.tools_config {
            Self::reject_masked_agent_config(&tools, AgentConfigField::Tools)?;
            active.tools_config =
                Set(self.encrypt_agent_config(Some(tools), AgentConfigField::Tools)?);
        }

        let model = active
            .update(self.db.as_ref())
            .await
            .map_err(AgentError::Database)?;

        Ok(MintedAgent {
            agent: self.decrypt_agent_model(model)?,
            minted_webhook_token,
        })
    }

    /// Delete an agent identified by slug for a project.
    pub async fn delete_agent(&self, project_id: i32, slug: &str) -> Result<(), AgentError> {
        let agent = self
            .get_agent_by_slug(project_id, slug)
            .await?
            .ok_or_else(|| AgentError::AgentNotFound {
                project_id,
                slug: slug.to_string(),
            })?;

        let active: project_agents::ActiveModel = agent.into();
        active
            .delete(self.db.as_ref())
            .await
            .map_err(AgentError::Database)?;

        Ok(())
    }

    /// Sync agents from parsed YAML configuration.
    /// YAML is the source of truth:
    /// - Upserts all agents present in `yaml_agents` (creates or updates, regardless of source)
    /// - Deletes ALL agents not present in the YAML (including dashboard-created ones)
    pub async fn sync_agents_from_yaml(
        &self,
        project_id: i32,
        yaml_agents: Vec<AgentYamlConfig>,
    ) -> Result<SyncResult, AgentError> {
        // Sandbox is mandatory. Reject any YAML that tries to opt out so the
        // author gets a clear error instead of a silently-ignored toggle.
        for a in &yaml_agents {
            if a.sandbox == Some(false) {
                return Err(AgentError::Validation {
                    message: format!(
                        "Agent '{}' sets `sandbox: false`. Sandbox execution is mandatory — remove the field or set `sandbox: true`.",
                        a.slug()
                    ),
                });
            }
        }

        // A config repository other than the project's own, and not on the
        // administrator's list, is kept on the agent but never used. Say so
        // now, where the YAML was just read, as well as in each run's log.
        // The project and the allow-list are read once, and only when some
        // agent names a config repository.
        let named_repos: Vec<(&AgentYamlConfig, &str)> = yaml_agents
            .iter()
            .filter_map(|a| {
                a.config_repo
                    .as_deref()
                    .filter(|r| !r.is_empty())
                    .map(|r| (a, r))
            })
            .collect();
        if !named_repos.is_empty() {
            match crate::services::config_repo_policy::ProjectConfigRepoPolicy::load(
                self.db.as_ref(),
                project_id,
            )
            .await
            {
                Ok(policy) => {
                    for (a, repo) in named_repos {
                        if let Err(error) = policy.check(repo) {
                            tracing::warn!(
                                project_id,
                                agent = %a.slug(),
                                "Agent config repo will not be used: {error}"
                            );
                        }
                    }
                }
                Err(error) => tracing::warn!(
                    project_id,
                    "Could not check the agents' config repositories while syncing: {error}"
                ),
            }
        }

        // 1. Load ALL existing agents for this project (not just yaml-sourced)
        let existing = project_agents::Entity::find()
            .filter(project_agents::Column::ProjectId.eq(project_id))
            .all(self.db.as_ref())
            .await
            .map_err(AgentError::Database)?;

        let mut created = 0usize;
        let mut updated = 0usize;
        let mut deleted = 0usize;

        // Read platform default once — used when YAML doesn't specify a provider
        let platform_provider = self.platform_default_provider().await;

        let yaml_slugs: Vec<String> = yaml_agents.iter().map(|a| a.slug()).collect();

        // 2. Upsert each YAML agent
        for yaml_agent in &yaml_agents {
            let slug = yaml_agent.slug();
            if let Some(existing_agent) = existing.iter().find(|e| e.slug == slug) {
                // Update (also converts dashboard agents to yaml-sourced)
                let mut active: project_agents::ActiveModel = existing_agent.clone().into();
                active.source = Set("yaml".to_string());
                active.name = Set(yaml_agent.name.clone());
                active.description = Set(yaml_agent.description.clone());
                active.trigger_config = Set(yaml_agent.trigger_config_json());
                // A schedule edit must not keep firing on the old schedule:
                // clearing the due time has the cron scheduler recompute it from
                // the new `trigger_config` on its next tick.
                active.cron_next_run_at = Set(None);
                active.prompt = Set(yaml_agent.resolved_prompt().map(|s| s.to_string()));
                active.ai_provider = Set(yaml_agent
                    .resolved_provider()
                    .unwrap_or(&platform_provider)
                    .to_string());
                active.ai_model = Set(yaml_agent.resolved_model().map(|s| s.to_string()));
                active.max_turns = Set(yaml_agent.max_turns);
                active.timeout_seconds = Set(yaml_agent.timeout_seconds);
                active.daily_budget_cents = Set(yaml_agent.daily_budget_cents);
                active.cooldown_minutes = Set(yaml_agent.cooldown_minutes);
                active.branch_prefix = Set(yaml_agent.branch_prefix.clone());
                active.deliverable = Set(yaml_agent.deliverable.clone());
                active.sandbox_enabled = Set(yaml_agent.sandbox);
                active.mcp_servers_config = Set(self.encrypt_agent_config(
                    yaml_agent.mcp_servers_json(),
                    AgentConfigField::McpServers,
                )?);
                active.skills_config = Set(yaml_agent.skills_config_json());
                active.tools_config = Set(self.encrypt_agent_config(
                    yaml_agent.tools_config_json(),
                    AgentConfigField::Tools,
                )?);
                active.config_repo_url = Set(yaml_agent.config_repo.clone());
                active.config_repo_branch = Set(yaml_agent.config_repo_branch.clone());
                active.enabled = Set(yaml_agent.enabled);
                // Auto-manage webhook ID + token
                if yaml_agent.on.webhook {
                    if existing_agent.webhook_id.is_none() {
                        active.webhook_id = Set(Some(generate_webhook_id()));
                        active.webhook_token =
                            Set(Some(stored_webhook_token(&generate_webhook_token())));
                    }
                } else {
                    active.webhook_id = Set(None);
                    active.webhook_token = Set(None);
                }
                active
                    .update(self.db.as_ref())
                    .await
                    .map_err(AgentError::Database)?;
                updated += 1;
            } else {
                // Insert
                let (webhook_id, webhook_token) = if yaml_agent.on.webhook {
                    (
                        Some(generate_webhook_id()),
                        Some(stored_webhook_token(&generate_webhook_token())),
                    )
                } else {
                    (None, None)
                };
                let active = project_agents::ActiveModel {
                    project_id: Set(project_id),
                    slug: Set(slug),
                    name: Set(yaml_agent.name.clone()),
                    description: Set(yaml_agent.description.clone()),
                    source: Set("yaml".to_string()),
                    enabled: Set(yaml_agent.enabled),
                    trigger_config: Set(yaml_agent.trigger_config_json()),
                    prompt: Set(yaml_agent.resolved_prompt().map(|s| s.to_string())),
                    ai_provider: Set(yaml_agent
                        .resolved_provider()
                        .unwrap_or(&platform_provider)
                        .to_string()),
                    ai_model: Set(yaml_agent.resolved_model().map(|s| s.to_string())),
                    max_turns: Set(yaml_agent.max_turns),
                    timeout_seconds: Set(yaml_agent.timeout_seconds),
                    daily_budget_cents: Set(yaml_agent.daily_budget_cents),
                    cooldown_minutes: Set(yaml_agent.cooldown_minutes),
                    branch_prefix: Set(yaml_agent.branch_prefix.clone()),
                    deliverable: Set(yaml_agent.deliverable.clone()),
                    sandbox_enabled: Set(yaml_agent.sandbox),
                    mcp_servers_config: Set(self.encrypt_agent_config(
                        yaml_agent.mcp_servers_json(),
                        AgentConfigField::McpServers,
                    )?),
                    skills_config: Set(yaml_agent.skills_config_json()),
                    tools_config: Set(self.encrypt_agent_config(
                        yaml_agent.tools_config_json(),
                        AgentConfigField::Tools,
                    )?),
                    config_repo_url: Set(yaml_agent.config_repo.clone()),
                    config_repo_branch: Set(yaml_agent.config_repo_branch.clone()),
                    webhook_id: Set(webhook_id),
                    webhook_token: Set(webhook_token),
                    ..Default::default()
                };
                active
                    .insert(self.db.as_ref())
                    .await
                    .map_err(AgentError::Database)?;
                created += 1;
            }
        }

        // 3. Delete agents not present in the YAML (YAML is source of truth)
        for existing_agent in &existing {
            if !yaml_slugs.contains(&existing_agent.slug) {
                let active: project_agents::ActiveModel = existing_agent.clone().into();
                active
                    .delete(self.db.as_ref())
                    .await
                    .map_err(AgentError::Database)?;
                deleted += 1;
            }
        }

        Ok(SyncResult {
            created,
            updated,
            deleted,
        })
    }
}

/// Refuses a timeout or schedule that would only fail later, away from the request
/// that set it: a schedule the scheduler can't read never fires.
fn validate_agent_request(request: &UpsertAgentRequest) -> Result<(), AgentError> {
    if let Some(timeout_seconds) = request.timeout_seconds {
        if timeout_seconds <= 0 {
            return Err(AgentError::Validation {
                message: format!("timeout_seconds must be positive, got {timeout_seconds}"),
            });
        }
    }
    let schedule = request
        .trigger_config
        .as_ref()
        .and_then(|trigger| trigger.get("schedule"));
    if let Some(schedule) = schedule.filter(|schedule| !schedule.is_null() && !schedule.is_object())
    {
        return Err(AgentError::Validation {
            message: format!("schedule must be an object with a cron field, got {schedule}"),
        });
    }
    let cron = schedule.and_then(|schedule| schedule.get("cron"));
    // No cron, or an empty one, is an agent with no schedule.
    match cron {
        None | Some(serde_json::Value::Null) => Ok(()),
        Some(serde_json::Value::String(cron)) if cron.is_empty() => Ok(()),
        Some(serde_json::Value::String(cron))
            if super::cron_scheduler::cron_expression_can_fire(cron) =>
        {
            Ok(())
        }
        Some(cron) => Err(AgentError::Validation {
            message: format!("schedule.cron must be a five-field cron expression, got {cron}"),
        }),
    }
}

#[cfg(test)]
mod plain_config_tests;

#[cfg(test)]
mod agent_request_validation_tests {
    use super::*;

    fn request(timeout_seconds: Option<i32>, cron: serde_json::Value) -> UpsertAgentRequest {
        serde_json::from_value(serde_json::json!({
            "timeout_seconds": timeout_seconds,
            "trigger_config": {"schedule": {"cron": cron}},
        }))
        .unwrap()
    }

    #[test]
    fn a_negative_or_zero_timeout_is_refused() {
        for timeout in [-1, 0, i32::MIN] {
            let error = validate_agent_request(&request(Some(timeout), "".into())).unwrap_err();
            assert!(error.to_string().contains(&timeout.to_string()), "{error}");
        }
        assert!(validate_agent_request(&request(Some(1), "".into())).is_ok());
        assert!(validate_agent_request(&request(None, "".into())).is_ok());
    }

    #[test]
    fn a_schedule_the_scheduler_cannot_read_is_refused() {
        for cron in [serde_json::json!("not a cron"), serde_json::json!(5)] {
            let error = validate_agent_request(&request(None, cron)).unwrap_err();
            assert!(matches!(error, AgentError::Validation { .. }));
        }
        assert!(validate_agent_request(&request(None, "*/5 * * * *".into())).is_ok());
    }

    /// A cron written directly as `schedule` has no `schedule.cron` for the scheduler
    /// to read, so the agent would save and then never run.
    #[test]
    fn a_schedule_that_is_not_an_object_is_refused() {
        let with_schedule = |schedule: serde_json::Value| -> UpsertAgentRequest {
            serde_json::from_value(serde_json::json!({
                "trigger_config": {"schedule": schedule},
            }))
            .unwrap()
        };
        for schedule in [serde_json::json!("0 9 * * *"), serde_json::json!(5)] {
            let error = validate_agent_request(&with_schedule(schedule)).unwrap_err();
            assert!(matches!(error, AgentError::Validation { .. }), "{error}");
        }
        assert!(validate_agent_request(&with_schedule(serde_json::Value::Null)).is_ok());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};

    /// The cron scheduler must ask the database for the agents whose turn it
    /// is. It used to load every enabled agent — and decrypt every one of
    /// their credentials — once a minute, then throw almost all of them away.
    #[test]
    fn due_cron_agents_query_narrows_to_scheduled_agents_that_are_due() {
        use sea_orm::QueryTrait;

        let sql = AgentConfigService::due_cron_agents_query(chrono::Utc::now())
            .build(DatabaseBackend::Postgres)
            .to_string();

        assert!(
            sql.contains("\"enabled\" = TRUE"),
            "disabled agents must not be fetched: {sql}"
        );
        assert!(
            sql.contains("(trigger_config -> 'schedule' ->> 'cron') IS NOT NULL"),
            "agents with no cron schedule must be excluded in SQL, not in Rust: {sql}"
        );
        assert!(
            sql.contains("\"cron_next_run_at\" IS NULL"),
            "a never-scheduled agent must still be selected so it can be seeded: {sql}"
        );
        assert!(
            sql.contains("\"cron_next_run_at\" <="),
            "due selection must happen in SQL: {sql}"
        );
    }

    fn make_config(project_id: i32) -> project_agents::Model {
        project_agents::Model {
            id: 1,
            project_id,
            slug: "default-agent".to_string(),
            name: "Default Agent".to_string(),
            description: None,
            source: "dashboard".to_string(),
            enabled: true,
            trigger_config: serde_json::json!({
                "error": { "new_issue": true, "regression": true },
                "manual": true
            }),
            prompt: None,
            ai_provider: "claude_cli".to_string(),
            ai_model: None,
            api_key_encrypted: None,
            ai_provider_key_id: None,
            max_turns: 10,
            timeout_seconds: 600,
            daily_budget_cents: 500,
            cooldown_minutes: 60,
            branch_prefix: String::new(),
            deliverable: "pull_request".to_string(),
            sandbox_enabled: None,
            config_repo_url: None,
            config_repo_branch: None,
            mcp_servers_config: None,
            skills_config: None,
            tools_config: None,
            webhook_id: None,
            webhook_token: None,
            cron_next_run_at: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn make_encryption_service() -> Arc<temps_core::EncryptionService> {
        Arc::new(
            temps_core::EncryptionService::new(
                "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20",
            )
            .expect("valid test key"),
        )
    }

    #[test]
    fn agent_inline_configs_are_encrypted_at_rest_and_decrypted_for_runtime() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let svc = AgentConfigService::new(Arc::new(db), make_encryption_service());
        let plaintext = serde_json::json!([{
            "type": "custom",
            "webhook_url": "https://hooks.example.test/secret",
            "headers": {"Authorization": "Bearer secret"}
        }]);

        let protected = svc
            .encrypt_agent_config(Some(plaintext.clone()), AgentConfigField::Tools)
            .expect("agent tools should encrypt")
            .expect("agent tools should be present");

        let stored = protected
            .as_str()
            .expect("encrypted JSONB value should be a string wrapper");
        assert!(stored.starts_with(ENCRYPTED_AGENT_CONFIG_PREFIX));
        assert!(!stored.contains("hooks.example.test"));
        assert!(!stored.contains("Bearer secret"));
        assert_eq!(
            svc.decrypt_agent_config(Some(protected), AgentConfigField::Tools)
                .expect("agent tools should decrypt"),
            Some(plaintext)
        );
    }

    #[test]
    fn prefix_looking_user_config_is_encrypted_as_plaintext() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let svc = AgentConfigService::new(Arc::new(db), make_encryption_service());
        let plaintext = serde_json::Value::String(format!(
            "{ENCRYPTED_AGENT_CONFIG_PREFIX}not-valid-ciphertext"
        ));

        let protected = svc
            .encrypt_agent_config(Some(plaintext.clone()), AgentConfigField::McpServers)
            .expect("prefix-looking input should be encrypted")
            .expect("encrypted input should be present");

        assert_ne!(protected, plaintext);
        assert_eq!(
            svc.decrypt_agent_config(Some(protected), AgentConfigField::McpServers)
                .expect("encrypted input should decrypt"),
            Some(plaintext)
        );
    }

    #[tokio::test]
    async fn test_get_config_returns_some_when_exists() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![make_config(42)]])
            .into_connection();
        let svc = AgentConfigService::new(Arc::new(db), make_encryption_service());

        let result = svc.get_config(42).await;
        assert!(result.is_ok());
        assert!(result.unwrap().is_some());
    }

    #[tokio::test]
    async fn test_get_config_returns_none_when_missing() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<project_agents::Model>::new()])
            .into_connection();
        let svc = AgentConfigService::new(Arc::new(db), make_encryption_service());

        let result = svc.get_config(99).await;
        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_delete_config_not_found() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<project_agents::Model>::new()])
            .into_connection();
        let svc = AgentConfigService::new(Arc::new(db), make_encryption_service());

        let result = svc.delete_config(99).await;
        assert!(matches!(
            result.unwrap_err(),
            AgentError::ConfigNotFound { project_id: 99 }
        ));
    }

    fn make_project(id: i32, has_git: bool) -> projects::Model {
        projects::Model {
            id,
            image_retention_hours: None,
            log_ingest_lines_per_sec: None,
            log_ingest_kib_per_sec: None,
            cloud_telemetry_fidelity:
                temps_entities::cloud_telemetry_fidelity::CloudTelemetryFidelity::Metered,
            cloud_telemetry_write_mode:
                temps_entities::cloud_telemetry_write_mode::CloudTelemetryWriteMode::Local,
            cloud_analytics_write_mode:
                temps_entities::cloud_analytics_write_mode::CloudAnalyticsWriteMode::Local,
            analytics_identity_mode: Default::default(),
            instantiation_token: None,
            cloud_telemetry_attribute_allowlist: Vec::new(),
            name: "test".into(),
            repo_name: "repo".into(),
            repo_owner: "owner".into(),
            directory: ".".into(),
            pull_only_root_directory: false,
            main_branch: "main".into(),
            preset: temps_entities::preset::Preset::NextJs,
            preset_config: None,
            deployment_config: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            slug: "test".into(),
            template_slug: None,
            is_deleted: false,
            deleted_at: None,
            last_deployment: None,
            is_public_repo: false,
            git_url: None,
            git_provider_connection_id: if has_git { Some(1) } else { None },
            gitlab_webhook_id: None,
            gitlab_webhook_signing_token: None,
            gitea_webhook_signing_token: None,
            github_webhook_id: None,
            github_webhook_signing_token: None,
            bitbucket_webhook_token: None,
            bitbucket_webhook_hook_id: None,
            generic_webhook_token: None,
            attack_mode: false,
            shield_mode: "log".to_string(),
            ai_alert_summaries_enabled: None,
            ai_debug_chat_enabled: None,
            ai_api_traffic_summary_enabled: None,
            allow_alternate_sources: None,
            hosting: Default::default(),
            ai_write_actions_enabled: false,
            error_source_context_enabled: false,
            vulnerability_scanning_enabled: false,
            error_source_root: None,
            enable_preview_environments: false,
            preview_envs_on_demand: false,
            preview_envs_idle_timeout_seconds: 300,
            preview_envs_wake_timeout_seconds: 30,
            source_type: temps_entities::source_type::SourceType::Git,
            project_type: temps_entities::types::ProjectType::Server,
            service_template: None,
            cross_project_trace_sharing: true,
            serves_own_temps_api: false,
            allowed_capabilities: Vec::new(),
            read_only_root_paths: None,
            refuse_root_images: false,
            identical_build_mode: Default::default(),
            identical_build_scope: Default::default(),
        }
    }

    #[tokio::test]
    async fn test_upsert_validation_empty_api_key() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // project lookup (enabled=true triggers git check)
            .append_query_results(vec![vec![make_project(1, true)]])
            // existing config lookup
            .append_query_results(vec![Vec::<project_agents::Model>::new()])
            .into_connection();
        let svc = AgentConfigService::new(Arc::new(db), make_encryption_service());

        let request = UpsertAgentRequest {
            enabled: Some(true),
            ai_provider: None,
            ai_model: None,
            api_key: Some(String::new()),
            ai_provider_key_id: None,
            daily_budget_cents: None,
            max_turns: None,
            cooldown_minutes: None,
            trigger_config: None,
            prompt: None,
            timeout_seconds: None,
            deliverable: None,
            slug: None,
            name: None,
            description: None,
            branch_prefix: None,
            sandbox_enabled: None,
            config_repo_url: None,
            config_repo_branch: None,
            mcp_servers_config: None,
            skills_config: None,
            tools_config: None,
        };

        let result = svc.upsert_config(1, request).await;
        assert!(matches!(result.unwrap_err(), AgentError::Validation { .. }));
    }

    #[tokio::test]
    async fn test_upsert_rejects_project_without_git_connection() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // project lookup — no git connection
            .append_query_results(vec![vec![make_project(1, false)]])
            .into_connection();
        let svc = AgentConfigService::new(Arc::new(db), make_encryption_service());

        let request = UpsertAgentRequest {
            enabled: Some(true),
            ai_provider: None,
            ai_model: None,
            api_key: None,
            ai_provider_key_id: None,
            daily_budget_cents: None,
            max_turns: None,
            cooldown_minutes: None,
            trigger_config: None,
            prompt: None,
            timeout_seconds: None,
            deliverable: None,
            slug: None,
            name: None,
            description: None,
            branch_prefix: None,
            sandbox_enabled: None,
            config_repo_url: None,
            config_repo_branch: None,
            mcp_servers_config: None,
            skills_config: None,
            tools_config: None,
        };

        let result = svc.upsert_config(1, request).await;
        let err = result.unwrap_err();
        assert!(matches!(err, AgentError::Validation { .. }));
        assert!(
            err.to_string().contains("git provider connection"),
            "error should mention git provider: {}",
            err
        );
    }

    #[tokio::test]
    async fn test_upsert_allows_disabled_config_without_git() {
        // When enabled=false, the git check is skipped
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // platform_default_provider() → settings lookup
            .append_query_results(vec![Vec::<settings::Model>::new()])
            // No existing config found
            .append_query_results(vec![Vec::<project_agents::Model>::new()])
            // insert returns model
            .append_query_results(vec![vec![make_config(1)]])
            .into_connection();
        let svc = AgentConfigService::new(Arc::new(db), make_encryption_service());

        let request = UpsertAgentRequest {
            enabled: Some(false),
            ai_provider: None,
            ai_model: None,
            api_key: None,
            ai_provider_key_id: None,
            daily_budget_cents: None,
            max_turns: None,
            cooldown_minutes: None,
            trigger_config: None,
            prompt: None,
            timeout_seconds: None,
            deliverable: None,
            slug: None,
            name: None,
            description: None,
            branch_prefix: None,
            sandbox_enabled: None,
            config_repo_url: None,
            config_repo_branch: None,
            mcp_servers_config: None,
            skills_config: None,
            tools_config: None,
        };

        let result = svc.upsert_config(1, request).await;
        assert!(result.is_ok());
    }

    fn empty_update_request() -> UpsertAgentRequest {
        UpsertAgentRequest {
            slug: None,
            name: None,
            description: None,
            enabled: None,
            ai_provider: None,
            ai_model: None,
            api_key: None,
            ai_provider_key_id: None,
            daily_budget_cents: None,
            max_turns: None,
            cooldown_minutes: None,
            trigger_config: None,
            prompt: None,
            timeout_seconds: None,
            deliverable: None,
            branch_prefix: None,
            sandbox_enabled: None,
            config_repo_url: None,
            config_repo_branch: None,
            mcp_servers_config: None,
            skills_config: None,
            tools_config: None,
        }
    }

    #[test]
    fn masked_legacy_inline_credentials_are_rejected_at_any_depth() {
        for (field, value) in [
            (
                AgentConfigField::McpServers,
                serde_json::json!({
                    "remote": {
                        "url": "***",
                        "headers": {"Authorization": "***"}
                    }
                }),
            ),
            (
                AgentConfigField::Tools,
                serde_json::json!([{
                    "type": "custom",
                    "webhook_url": "***",
                    "headers": {"X-Api-Key": "***"}
                }]),
            ),
        ] {
            let error = AgentConfigService::reject_masked_agent_config(&value, field)
                .expect_err("masked read responses must never be persisted");
            assert!(matches!(error, AgentError::Validation { .. }));
            assert!(error.to_string().contains("omit the field"));
        }
    }

    #[tokio::test]
    async fn update_agent_rejects_masked_round_trip_before_writing() {
        let mut existing = make_config(42);
        existing.mcp_servers_config = Some(serde_json::json!({
            "remote": {
                "url": "https://mcp.example.test?token=stored-secret"
            }
        }));
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![existing]])
            .into_connection();
        let svc = AgentConfigService::new(Arc::new(db), make_encryption_service());
        let mut request = empty_update_request();
        request.mcp_servers_config = Some(serde_json::json!({
            "remote": {"url": "***"}
        }));

        let error = svc
            .update_agent(42, "default-agent", request)
            .await
            .expect_err("a masked GET response must not overwrite stored credentials");

        assert!(matches!(error, AgentError::Validation { .. }));
        assert!(error.to_string().contains("omit the field"));
    }

    // ---------------------------------------------------------------------------
    // Feature: sandbox_enabled as Option<bool> in config service
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn test_upsert_sandbox_enabled_none_stored_correctly() {
        // sandbox_enabled: None means "use global default" — must be stored as NULL
        let mut expected = make_config(1);
        expected.sandbox_enabled = None; // model returned by mock DB reflects what was stored

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<settings::Model>::new()]) // platform_default_provider
            .append_query_results(vec![Vec::<project_agents::Model>::new()]) // no existing config
            .append_query_results(vec![vec![expected.clone()]]) // insert returns model
            .into_connection();
        let svc = AgentConfigService::new(Arc::new(db), make_encryption_service());

        let request = UpsertAgentRequest {
            enabled: Some(false),
            sandbox_enabled: None, // explicit None
            ai_provider: None,
            ai_model: None,
            api_key: None,
            ai_provider_key_id: None,
            daily_budget_cents: None,
            max_turns: None,
            cooldown_minutes: None,
            trigger_config: None,
            prompt: None,
            timeout_seconds: None,
            deliverable: None,
            slug: None,
            name: None,
            description: None,
            branch_prefix: None,
            config_repo_url: None,
            config_repo_branch: None,
            mcp_servers_config: None,
            skills_config: None,
            tools_config: None,
        };

        let result = svc.upsert_config(1, request).await;
        assert!(
            result.is_ok(),
            "upsert with sandbox_enabled=None should succeed"
        );
        let model = result.unwrap();
        assert!(
            model.sandbox_enabled.is_none(),
            "sandbox_enabled should be None in the returned model"
        );
    }

    #[tokio::test]
    async fn test_upsert_sandbox_enabled_some_true_stored_correctly() {
        let mut expected = make_config(1);
        expected.sandbox_enabled = Some(true);

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<settings::Model>::new()]) // platform_default_provider
            .append_query_results(vec![Vec::<project_agents::Model>::new()]) // no existing config
            .append_query_results(vec![vec![expected.clone()]]) // insert returns model
            .into_connection();
        let svc = AgentConfigService::new(Arc::new(db), make_encryption_service());

        let request = UpsertAgentRequest {
            enabled: Some(false),
            sandbox_enabled: Some(true),
            ai_provider: None,
            ai_model: None,
            api_key: None,
            ai_provider_key_id: None,
            daily_budget_cents: None,
            max_turns: None,
            cooldown_minutes: None,
            trigger_config: None,
            prompt: None,
            timeout_seconds: None,
            deliverable: None,
            slug: None,
            name: None,
            description: None,
            branch_prefix: None,
            config_repo_url: None,
            config_repo_branch: None,
            mcp_servers_config: None,
            skills_config: None,
            tools_config: None,
        };

        let result = svc.upsert_config(1, request).await;
        assert!(
            result.is_ok(),
            "upsert with sandbox_enabled=Some(true) should succeed"
        );
        let model = result.unwrap();
        assert_eq!(
            model.sandbox_enabled,
            Some(true),
            "sandbox_enabled should be Some(true) in the returned model"
        );
    }

    #[tokio::test]
    async fn test_upsert_sandbox_enabled_some_false_stored_correctly() {
        let mut expected = make_config(1);
        expected.sandbox_enabled = Some(false);

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<settings::Model>::new()]) // platform_default_provider
            .append_query_results(vec![Vec::<project_agents::Model>::new()]) // no existing config
            .append_query_results(vec![vec![expected.clone()]]) // insert returns model
            .into_connection();
        let svc = AgentConfigService::new(Arc::new(db), make_encryption_service());

        let request = UpsertAgentRequest {
            enabled: Some(false),
            sandbox_enabled: Some(false),
            ai_provider: None,
            ai_model: None,
            api_key: None,
            ai_provider_key_id: None,
            daily_budget_cents: None,
            max_turns: None,
            cooldown_minutes: None,
            trigger_config: None,
            prompt: None,
            timeout_seconds: None,
            deliverable: None,
            slug: None,
            name: None,
            description: None,
            branch_prefix: None,
            config_repo_url: None,
            config_repo_branch: None,
            mcp_servers_config: None,
            skills_config: None,
            tools_config: None,
        };

        let result = svc.upsert_config(1, request).await;
        assert!(
            result.is_ok(),
            "upsert with sandbox_enabled=Some(false) should succeed"
        );
        let model = result.unwrap();
        assert_eq!(
            model.sandbox_enabled,
            Some(false),
            "sandbox_enabled should be Some(false) in the returned model"
        );
    }

    /// Verify the sandbox override logic in isolation:
    /// `config.sandbox_enabled.unwrap_or(global_sandbox.enabled)`
    #[test]
    fn test_sandbox_enabled_option_logic_all_combinations() {
        fn resolve(agent: Option<bool>, global: bool) -> bool {
            agent.unwrap_or(global)
        }
        // None + global=false → false
        assert!(!resolve(None, false));
        // None + global=true → true
        assert!(resolve(None, true));
        // Some(true) + global=false → true (per-agent overrides global)
        assert!(resolve(Some(true), false));
        // Some(true) + global=true → true
        assert!(resolve(Some(true), true));
        // Some(false) + global=false → false
        assert!(!resolve(Some(false), false));
        // Some(false) + global=true → false (per-agent overrides global)
        assert!(!resolve(Some(false), true));
    }
}

/// The webhook token is a bearer credential, so the row keeps its digest and
/// the plaintext goes back exactly once.
#[cfg(test)]
mod webhook_token_at_rest {
    use super::*;
    use sea_orm::{ActiveModelTrait, Set};
    use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

    async fn test_database() -> Option<TestDatabase> {
        match TestDatabase::with_migrations().await {
            Ok(database) => Some(database),
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Docker not available, skipping webhook token test: {error}");
                None
            }
            Err(error) => panic!("failed to start the webhook token test database: {error}"),
        }
    }

    fn service(test_db: &TestDatabase) -> AgentConfigService {
        AgentConfigService::new(
            test_db.connection_arc(),
            Arc::new(
                temps_core::EncryptionService::new(
                    "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20",
                )
                .expect("valid test key"),
            ),
        )
    }

    async fn project(test_db: &TestDatabase, slug: &str) -> i32 {
        projects::ActiveModel {
            name: Set(slug.to_string()),
            slug: Set(slug.to_string()),
            repo_name: Set(slug.to_string()),
            repo_owner: Set("owner".to_string()),
            directory: Set(".".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            git_provider_connection_id: Set(None),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(test_db.connection())
        .await
        .expect("insert project")
        .id
    }

    /// `UpsertAgentRequest` has no `Default`, and every field is optional,
    /// so build one from JSON the way the other tests here do.
    fn request(value: serde_json::Value) -> UpsertAgentRequest {
        serde_json::from_value(value).expect("the request shape is valid")
    }

    fn webhook_request(slug: &str) -> UpsertAgentRequest {
        request(serde_json::json!({
            "slug": slug,
            "name": slug,
            "trigger_config": { "webhook": true },
        }))
    }

    #[tokio::test]
    async fn creation_returns_the_token_once_and_stores_only_its_digest() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let service = service(&test_db);
        let project_id = project(&test_db, "webhook-create").await;

        let minted = service
            .create_agent(project_id, webhook_request("hooked"))
            .await
            .expect("create the agent");
        let token = minted
            .minted_webhook_token
            .clone()
            .expect("enabling the webhook trigger mints a token");
        let stored = minted
            .agent
            .webhook_token
            .clone()
            .expect("the row records the token");

        // What is on disk is not what the caller was handed, and hashing
        // what the caller was handed is what the row holds -- which is what
        // makes `webhook_trigger` able to accept it.
        assert_ne!(stored, token);
        assert!(!stored.contains(&token));
        assert_eq!(stored, stored_webhook_token(&token));

        // Reading the agent again never produces the token.
        let reread = service
            .get_agent_by_slug(project_id, "hooked")
            .await
            .expect("read the agent")
            .expect("the agent exists");
        assert_eq!(reread.webhook_token.as_deref(), Some(stored.as_str()));
    }

    #[tokio::test]
    async fn turning_the_trigger_off_and_on_mints_a_replacement() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let service = service(&test_db);
        let project_id = project(&test_db, "webhook-rotate").await;

        let first = service
            .create_agent(project_id, webhook_request("hooked"))
            .await
            .expect("create the agent")
            .minted_webhook_token
            .expect("a token is minted");

        // Off: the credential is gone, not merely hidden.
        let disabled = service
            .update_agent(
                project_id,
                "hooked",
                request(serde_json::json!({ "trigger_config": { "webhook": false } })),
            )
            .await
            .expect("disable the webhook trigger");
        assert_eq!(disabled.agent.webhook_token, None);
        assert_eq!(disabled.minted_webhook_token, None);

        // On again: a new token, handed over once. This is how an operator
        // who lost the first one gets a working token without the console
        // ever being able to show a stored one.
        let rotated = service
            .update_agent(
                project_id,
                "hooked",
                request(serde_json::json!({ "trigger_config": { "webhook": true } })),
            )
            .await
            .expect("re-enable the webhook trigger");
        let second = rotated
            .minted_webhook_token
            .expect("re-enabling mints a token");
        assert_ne!(second, first);
        assert_eq!(
            rotated.agent.webhook_token.as_deref(),
            Some(stored_webhook_token(&second).as_str())
        );
    }

    #[tokio::test]
    async fn an_unchanged_update_neither_mints_nor_disturbs_the_token() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let service = service(&test_db);
        let project_id = project(&test_db, "webhook-keep").await;

        let created = service
            .create_agent(project_id, webhook_request("hooked"))
            .await
            .expect("create the agent");
        let stored = created.agent.webhook_token.clone().expect("a token");

        let renamed = service
            .update_agent(
                project_id,
                "hooked",
                request(serde_json::json!({ "name": "Renamed" })),
            )
            .await
            .expect("rename the agent");

        assert_eq!(renamed.minted_webhook_token, None);
        assert_eq!(
            renamed.agent.webhook_token.as_deref(),
            Some(stored.as_str())
        );
    }
}
