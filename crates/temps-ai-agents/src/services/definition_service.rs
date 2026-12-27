// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use sea_orm::sea_query::{Expr, LockType};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, EntityTrait,
    QueryFilter, QueryOrder, QuerySelect, Set, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use utoipa::ToSchema;

use temps_entities::{project_mcp_definitions, project_skill_definitions};

use super::legacy_encryption::{
    self, check_key, count_row, is_sealed_without_marker, report_unreadable,
    LegacyEncryptionSummary, Unreadable,
};
use crate::error::AgentError;

const ENCRYPTED_VALUE_PREFIX: &str = "temps-encrypted-v1:";
/// Named in the log when a stored value does not open.
const TABLE: &str = "project_mcp_definitions";
const MASKED_VALUE: &str = "***";

/// Validate a slug used as a URL segment AND as a filesystem path component
/// (skills are extracted to `/home/temps/.claude/skills/<slug>/`, MCP archives
/// will land in `/home/temps/.mcp/<slug>/`). Must reject `..`, `/`, and
/// other characters that could escape the intended directory.
fn validate_slug(slug: &str, kind: &str) -> Result<(), AgentError> {
    if slug.is_empty() {
        return Err(AgentError::Validation {
            message: format!("{kind} slug cannot be empty"),
        });
    }
    if slug.len() > 63 {
        return Err(AgentError::Validation {
            message: format!("{kind} slug must be 63 characters or fewer"),
        });
    }
    let first = slug.as_bytes()[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return Err(AgentError::Validation {
            message: format!("{kind} slug must start with a lowercase letter or digit"),
        });
    }
    if !slug
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(AgentError::Validation {
            message: format!(
                "{kind} slug must contain only lowercase letters, digits, and hyphens"
            ),
        });
    }
    Ok(())
}

// ── Skill Definitions ──

#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct CreateSkillDefinitionRequest {
    pub slug: String,
    pub name: String,
    pub description: Option<String>,
    pub content: String,
    /// Tar.gz archive of the skill directory (SKILL.md + supporting files).
    #[serde(skip)]
    #[schema(value_type = Option<String>, format = "binary")]
    pub archive: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct UpdateSkillDefinitionRequest {
    pub name: Option<String>,
    pub description: Option<String>,
    pub content: Option<String>,
    /// Tar.gz archive of the skill directory.
    #[serde(skip)]
    #[schema(value_type = Option<String>, format = "binary")]
    pub archive: Option<Vec<u8>>,
}

// ── MCP Definitions ──

#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct CreateMcpDefinitionRequest {
    pub slug: String,
    pub name: String,
    pub description: Option<String>,
    /// MCP server config in Claude Code settings.json format.
    /// e.g. { "command": "npx", "args": ["-y", "@agentbrowser/mcp"] }
    pub config: serde_json::Value,
}

#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct UpdateMcpDefinitionRequest {
    pub name: Option<String>,
    pub description: Option<String>,
    pub config: Option<serde_json::Value>,
}

/// Normalise a definition description for storage: an empty or
/// whitespace-only string means "no description" and is stored as `NULL`, so
/// clients can clear the field by sending `""` and read it back as `null`.
pub(crate) fn normalize_description(description: Option<String>) -> Option<String> {
    description.filter(|d| !d.trim().is_empty())
}

/// The MCP servers a run asked for.
#[derive(Debug, Default)]
pub struct AvailableMcps {
    pub ready: Vec<project_mcp_definitions::Model>,
    pub unavailable: Vec<UnavailableMcp>,
}

/// An MCP server a run has to do without: what is stored for it cannot be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnavailableMcp {
    pub slug: String,
    /// Which stored value it is and why, without the value.
    pub reason: String,
}

pub struct DefinitionService {
    db: Arc<DatabaseConnection>,
    encryption_service: Arc<temps_core::EncryptionService>,
}

impl DefinitionService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        encryption_service: Arc<temps_core::EncryptionService>,
    ) -> Self {
        Self {
            db,
            encryption_service,
        }
    }

    /// `transform` gets the path of each sensitive value (`url`, `env.NAME`,
    /// `headers.NAME`) and the value.
    fn transform_sensitive_config_values<F>(
        config: &mut serde_json::Value,
        mut transform: F,
    ) -> Result<(), AgentError>
    where
        F: FnMut(&str, &str) -> Result<String, AgentError>,
    {
        let config = config
            .as_object_mut()
            .ok_or_else(|| AgentError::Validation {
                message: "MCP config must be an object".to_string(),
            })?;

        if let Some(url_value) = config.get_mut("url") {
            let url = url_value.as_str().ok_or_else(|| AgentError::Validation {
                message: "MCP config 'url' must be a string".to_string(),
            })?;
            *url_value = serde_json::Value::String(transform("url", url)?);
        }

        for section_name in ["env", "headers"] {
            let Some(section_value) = config.get_mut(section_name) else {
                continue;
            };
            let section = section_value
                .as_object_mut()
                .ok_or_else(|| AgentError::Validation {
                    message: format!(
                        "MCP config '{}' must be an object of string values",
                        section_name
                    ),
                })?;
            for (name, value) in section {
                let raw = value.as_str().ok_or_else(|| AgentError::Validation {
                    message: format!("MCP config '{}.{}' must be a string", section_name, name),
                })?;
                *value =
                    serde_json::Value::String(transform(&format!("{section_name}.{name}"), raw)?);
            }
        }
        Ok(())
    }

    /// Encrypt every sensitive value of a configuration somebody entered.
    fn encrypt_sensitive_config(
        &self,
        config: &serde_json::Value,
    ) -> Result<serde_json::Value, AgentError> {
        self.encrypt_changed_config(config, &serde_json::Value::Null, true)
    }

    /// The same for a change of the configuration `stored`: a value it already
    /// holds encrypted stays exactly as it is, whether or not it opens. Any
    /// other encrypted value is refused, because encrypting it again would
    /// hide what is wrong until something uses it. One it holds as plain text
    /// stays that until `key_is_recorded`: it can be read now, and could not
    /// once the right key is back.
    fn encrypt_changed_config(
        &self,
        config: &serde_json::Value,
        stored: &serde_json::Value,
        key_is_recorded: bool,
    ) -> Result<serde_json::Value, AgentError> {
        let mut protected = config.clone();
        Self::transform_sensitive_config_values(&mut protected, |path, value| {
            let sealed = value.starts_with(ENCRYPTED_VALUE_PREFIX)
                || is_sealed_without_marker(&self.encryption_service, value);
            if (sealed || !key_is_recorded) && stored_value(stored, path) == Some(value) {
                return Ok(value.to_string());
            }
            if sealed {
                return Err(AgentError::Validation {
                    message: format!(
                        "MCP config value '{path}' is an encrypted one. Enter the value itself, \
                         or '{MASKED_VALUE}' to keep the stored one"
                    ),
                });
            }
            self.seal(path, value)
        })?;
        Ok(protected)
    }

    /// What to store for the configuration `entered` in place of `stored`.
    ///
    /// Values entered next to one that is kept but does not open are refused
    /// unless the key is recorded as the installation's own. No single key might
    /// open the whole definition again.
    async fn changed_config(
        &self,
        db: &impl ConnectionTrait,
        mut entered: serde_json::Value,
        stored: &serde_json::Value,
    ) -> Result<serde_json::Value, AgentError> {
        Self::merge_masked_config(stored, &mut entered, "")?;
        let key_is_recorded =
            temps_config::installation_key_is_recorded(db, &self.encryption_service).await?;
        let protected = self.encrypt_changed_config(&entered, stored, key_is_recorded)?;
        let mut kept = Vec::new();
        let mut entered_any = false;
        Self::transform_sensitive_config_values(&mut entered, |path, value| {
            if stored_value(&protected, path) != Some(value) {
                entered_any = true;
            } else if self.open(value).is_err() {
                kept.push(path.to_string());
            }
            Ok(value.to_string())
        })?;
        if entered_any && !kept.is_empty() && !key_is_recorded {
            return Err(AgentError::StoredValueUnreadable {
                message: format!(
                    "Nothing was saved: the server's encryption key was not seen to open what \
                     is stored in the database. Start the server with the key the values were encrypted \
                     with, or enter '{}' again too",
                    kept.join("', '")
                ),
            });
        }
        Ok(protected)
    }

    fn seal(&self, path: &str, value: &str) -> Result<String, AgentError> {
        let section = path.split_once('.').map_or(path, |(section, _)| section);
        self.encryption_service
            .encrypt_string_in(&format!("project_mcp_definitions.config/{section}"), value)
            .map(|encrypted| format!("{ENCRYPTED_VALUE_PREFIX}{encrypted}"))
            .map_err(|error| AgentError::EncryptionError {
                message: format!("Failed to encrypt MCP config value '{path}': {error}"),
            })
    }

    /// What a stored value stands for. Plain text, which a definition from
    /// before the encryption may hold until the next start, is returned as it
    /// is. An encrypted value never is.
    fn open(&self, value: &str) -> Result<String, Unreadable> {
        let Some(encrypted) = value.strip_prefix(ENCRYPTED_VALUE_PREFIX) else {
            return if is_sealed_without_marker(&self.encryption_service, value) {
                Err(Unreadable::NoMarker)
            } else {
                Ok(value.to_string())
            };
        };
        match self.encryption_service.decrypt_string(encrypted) {
            Ok(opened) if opened.starts_with(ENCRYPTED_VALUE_PREFIX) => {
                Err(Unreadable::EncryptedTwice)
            }
            Ok(opened) => Ok(opened),
            Err(_) => Err(Unreadable::DoesNotOpen),
        }
    }

    /// The configuration with every value opened, and the path of each value
    /// that cannot be. Those are masked, so nothing takes them for the value.
    fn open_config(
        &self,
        config: &serde_json::Value,
    ) -> Result<(serde_json::Value, Vec<(String, Unreadable)>), AgentError> {
        let mut opened = config.clone();
        let mut unreadable = Vec::new();
        Self::transform_sensitive_config_values(&mut opened, |path, value| {
            Ok(self.open(value).unwrap_or_else(|reason| {
                unreadable.push((path.to_string(), reason));
                MASKED_VALUE.to_string()
            }))
        })?;
        Ok((opened, unreadable))
    }

    fn decrypt_sensitive_config(
        &self,
        config: &serde_json::Value,
    ) -> Result<serde_json::Value, AgentError> {
        let (opened, unreadable) = self.open_config(config)?;
        if unreadable.is_empty() {
            return Ok(opened);
        }
        let problems = unreadable
            .iter()
            .map(|(path, reason)| format!("the stored value '{path}' {reason}"))
            .collect::<Vec<_>>();
        Err(AgentError::EncryptionError {
            message: format!(
                "{}. Enter it again, or start the server with the key it was encrypted with",
                problems.join("; ")
            ),
        })
    }

    pub fn mask_sensitive_config(config: &mut serde_json::Value) {
        let Some(config_object) = config.as_object_mut() else {
            *config = serde_json::Value::String(MASKED_VALUE.to_string());
            return;
        };
        if let Some(url) = config_object.get_mut("url") {
            if url.as_str().is_some_and(str::is_empty) {
                *url = serde_json::Value::String(String::new());
            } else {
                *url = serde_json::Value::String(MASKED_VALUE.to_string());
            }
        }
        for section_name in ["env", "headers"] {
            let Some(section_value) = config_object.get_mut(section_name) else {
                continue;
            };
            let Some(section) = section_value.as_object_mut() else {
                *section_value = serde_json::Value::String(MASKED_VALUE.to_string());
                continue;
            };
            for value in section.values_mut() {
                if value.as_str().is_some_and(str::is_empty) {
                    *value = serde_json::Value::String(String::new());
                } else {
                    *value = serde_json::Value::String(MASKED_VALUE.to_string());
                }
            }
        }
    }

    fn merge_masked_config(
        existing: &serde_json::Value,
        replacement: &mut serde_json::Value,
        path: &str,
    ) -> Result<(), AgentError> {
        match (existing, replacement) {
            (serde_json::Value::Object(existing), serde_json::Value::Object(replacement)) => {
                for (key, replacement_value) in replacement {
                    let child_path = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    if let Some(existing_value) = existing.get(key) {
                        Self::merge_masked_config(existing_value, replacement_value, &child_path)?;
                    } else if Self::contains_masked_config_value(replacement_value) {
                        return Err(AgentError::Validation {
                            message: format!(
                                "Masked MCP config value at '{}' has no existing value to preserve",
                                child_path
                            ),
                        });
                    }
                }
            }
            (existing, serde_json::Value::String(value)) if value == MASKED_VALUE => {
                *value = existing
                    .as_str()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| existing.to_string());
            }
            _ => {}
        }
        Ok(())
    }

    fn contains_masked_config_value(value: &serde_json::Value) -> bool {
        match value {
            serde_json::Value::String(value) => value == MASKED_VALUE,
            serde_json::Value::Object(values) => {
                values.values().any(Self::contains_masked_config_value)
            }
            serde_json::Value::Array(values) => {
                values.iter().any(Self::contains_masked_config_value)
            }
            _ => false,
        }
    }

    fn decrypt_mcp_model(
        &self,
        mut model: project_mcp_definitions::Model,
    ) -> Result<project_mcp_definitions::Model, AgentError> {
        model.config = self.decrypt_sensitive_config(&model.config)?;
        Ok(model)
    }

    /// The definition for showing and editing, where one value that cannot be
    /// read must not hide the rest: it is masked. A configuration of another
    /// shape than expected is masked as a whole.
    fn shown_mcp_model(
        &self,
        mut model: project_mcp_definitions::Model,
    ) -> project_mcp_definitions::Model {
        match self.open_config(&model.config) {
            Ok((opened, _)) => model.config = opened,
            Err(_) => Self::mask_sensitive_config(&mut model.config),
        }
        model
    }

    // ── Skills (project-scoped) ──

    pub async fn list_skills(
        &self,
        project_id: i32,
    ) -> Result<Vec<project_skill_definitions::Model>, AgentError> {
        let items = project_skill_definitions::Entity::find()
            .filter(project_skill_definitions::Column::ProjectId.eq(project_id))
            .order_by_asc(project_skill_definitions::Column::Name)
            .all(self.db.as_ref())
            .await?;
        Ok(items)
    }

    pub async fn get_skill(
        &self,
        project_id: i32,
        slug: &str,
    ) -> Result<project_skill_definitions::Model, AgentError> {
        project_skill_definitions::Entity::find()
            .filter(project_skill_definitions::Column::ProjectId.eq(project_id))
            .filter(project_skill_definitions::Column::Slug.eq(slug))
            .one(self.db.as_ref())
            .await?
            .ok_or(AgentError::SkillDefinitionNotFound {
                project_id,
                slug: slug.to_string(),
            })
    }

    pub async fn get_skills_by_slugs(
        &self,
        project_id: i32,
        slugs: &[String],
    ) -> Result<Vec<project_skill_definitions::Model>, AgentError> {
        if slugs.is_empty() {
            return Ok(vec![]);
        }
        let items = project_skill_definitions::Entity::find()
            .filter(project_skill_definitions::Column::ProjectId.eq(project_id))
            .filter(project_skill_definitions::Column::Slug.is_in(slugs.iter().map(|s| s.as_str())))
            .all(self.db.as_ref())
            .await?;
        Ok(items)
    }

    pub async fn create_skill(
        &self,
        project_id: i32,
        request: CreateSkillDefinitionRequest,
    ) -> Result<project_skill_definitions::Model, AgentError> {
        validate_slug(&request.slug, "Skill")?;
        if request.content.is_empty() {
            return Err(AgentError::Validation {
                message: "Skill content cannot be empty".into(),
            });
        }

        // Pre-check existence so we return a typed 409 instead of a 500 that
        // leaks the PG unique-constraint name. The `From<DbErr>` fallback
        // still catches the race where two inserts arrive concurrently.
        if project_skill_definitions::Entity::find()
            .filter(project_skill_definitions::Column::ProjectId.eq(project_id))
            .filter(project_skill_definitions::Column::Slug.eq(&request.slug))
            .one(self.db.as_ref())
            .await?
            .is_some()
        {
            return Err(AgentError::SkillDefinitionAlreadyExists {
                project_id: Some(project_id),
                slug: request.slug,
            });
        }

        let active = project_skill_definitions::ActiveModel {
            project_id: Set(Some(project_id)),
            slug: Set(request.slug.clone()),
            name: Set(request.name),
            description: Set(normalize_description(request.description)),
            content: Set(request.content),
            archive: Set(request.archive),
            ..Default::default()
        };
        let model = active
            .insert(self.db.as_ref())
            .await
            .map_err(|e| fold_skill_dup(e, Some(project_id), &request.slug))?;
        Ok(model)
    }

    pub async fn update_skill(
        &self,
        project_id: i32,
        slug: &str,
        request: UpdateSkillDefinitionRequest,
    ) -> Result<project_skill_definitions::Model, AgentError> {
        let existing = self.get_skill(project_id, slug).await?;
        let mut active: project_skill_definitions::ActiveModel = existing.into();

        if let Some(name) = request.name {
            active.name = Set(name);
        }
        if let Some(description) = request.description {
            active.description = Set(normalize_description(Some(description)));
        }
        if let Some(content) = request.content {
            active.content = Set(content);
        }
        if request.archive.is_some() {
            active.archive = Set(request.archive);
        }

        let model = active.update(self.db.as_ref()).await?;
        Ok(model)
    }

    pub async fn delete_skill(&self, project_id: i32, slug: &str) -> Result<(), AgentError> {
        let existing = self.get_skill(project_id, slug).await?;
        let active: project_skill_definitions::ActiveModel = existing.into();
        active.delete(self.db.as_ref()).await?;
        Ok(())
    }

    // ── Skills (global — project_id IS NULL) ──

    pub async fn list_global_skills(
        &self,
    ) -> Result<Vec<project_skill_definitions::Model>, AgentError> {
        let items = project_skill_definitions::Entity::find()
            .filter(project_skill_definitions::Column::ProjectId.is_null())
            .order_by_asc(project_skill_definitions::Column::Name)
            .all(self.db.as_ref())
            .await?;
        Ok(items)
    }

    pub async fn get_global_skill(
        &self,
        slug: &str,
    ) -> Result<project_skill_definitions::Model, AgentError> {
        project_skill_definitions::Entity::find()
            .filter(project_skill_definitions::Column::ProjectId.is_null())
            .filter(project_skill_definitions::Column::Slug.eq(slug))
            .one(self.db.as_ref())
            .await?
            .ok_or(AgentError::SkillDefinitionNotFound {
                project_id: 0,
                slug: slug.to_string(),
            })
    }

    pub async fn create_global_skill(
        &self,
        request: CreateSkillDefinitionRequest,
    ) -> Result<project_skill_definitions::Model, AgentError> {
        validate_slug(&request.slug, "Skill")?;
        if request.content.is_empty() {
            return Err(AgentError::Validation {
                message: "Skill content cannot be empty".into(),
            });
        }

        if project_skill_definitions::Entity::find()
            .filter(project_skill_definitions::Column::ProjectId.is_null())
            .filter(project_skill_definitions::Column::Slug.eq(&request.slug))
            .one(self.db.as_ref())
            .await?
            .is_some()
        {
            return Err(AgentError::SkillDefinitionAlreadyExists {
                project_id: None,
                slug: request.slug,
            });
        }

        let active = project_skill_definitions::ActiveModel {
            project_id: Set(None),
            slug: Set(request.slug.clone()),
            name: Set(request.name),
            description: Set(normalize_description(request.description)),
            content: Set(request.content),
            archive: Set(request.archive),
            ..Default::default()
        };
        let model = active
            .insert(self.db.as_ref())
            .await
            .map_err(|e| fold_skill_dup(e, None, &request.slug))?;
        Ok(model)
    }

    pub async fn update_global_skill(
        &self,
        slug: &str,
        request: UpdateSkillDefinitionRequest,
    ) -> Result<project_skill_definitions::Model, AgentError> {
        let existing = self.get_global_skill(slug).await?;
        let mut active: project_skill_definitions::ActiveModel = existing.into();

        if let Some(name) = request.name {
            active.name = Set(name);
        }
        if let Some(description) = request.description {
            active.description = Set(normalize_description(Some(description)));
        }
        if let Some(content) = request.content {
            active.content = Set(content);
        }
        if request.archive.is_some() {
            active.archive = Set(request.archive);
        }

        let model = active.update(self.db.as_ref()).await?;
        Ok(model)
    }

    pub async fn delete_global_skill(&self, slug: &str) -> Result<(), AgentError> {
        let existing = self.get_global_skill(slug).await?;
        let active: project_skill_definitions::ActiveModel = existing.into();
        active.delete(self.db.as_ref()).await?;
        Ok(())
    }

    /// Get all skills available to a project: project-scoped + global definitions.
    pub async fn get_all_available_skills(
        &self,
        project_id: i32,
        slugs: &[String],
    ) -> Result<Vec<project_skill_definitions::Model>, AgentError> {
        if slugs.is_empty() {
            return Ok(vec![]);
        }
        let items = project_skill_definitions::Entity::find()
            .filter(
                Condition::any()
                    .add(project_skill_definitions::Column::ProjectId.eq(project_id))
                    .add(project_skill_definitions::Column::ProjectId.is_null()),
            )
            .filter(project_skill_definitions::Column::Slug.is_in(slugs.iter().map(|s| s.as_str())))
            .all(self.db.as_ref())
            .await?;
        Ok(items)
    }

    // ── MCP Servers (project-scoped) ──

    pub async fn list_mcps(
        &self,
        project_id: i32,
    ) -> Result<Vec<project_mcp_definitions::Model>, AgentError> {
        let items = project_mcp_definitions::Entity::find()
            .filter(project_mcp_definitions::Column::ProjectId.eq(project_id))
            .order_by_asc(project_mcp_definitions::Column::Name)
            .all(self.db.as_ref())
            .await?;
        Ok(items
            .into_iter()
            .map(|item| self.shown_mcp_model(item))
            .collect())
    }

    pub async fn get_mcp(
        &self,
        project_id: i32,
        slug: &str,
    ) -> Result<project_mcp_definitions::Model, AgentError> {
        Ok(self.shown_mcp_model(Self::stored_mcp(self.db.as_ref(), project_id, slug, None).await?))
    }

    /// The definition as it is in the database, its values still encrypted.
    async fn stored_mcp(
        db: &impl ConnectionTrait,
        project_id: i32,
        slug: &str,
        lock: Option<LockType>,
    ) -> Result<project_mcp_definitions::Model, AgentError> {
        let mut query = project_mcp_definitions::Entity::find()
            .filter(project_mcp_definitions::Column::ProjectId.eq(project_id))
            .filter(project_mcp_definitions::Column::Slug.eq(slug));
        if let Some(lock) = lock {
            query = query.lock(lock);
        }
        query
            .one(db)
            .await?
            .ok_or(AgentError::McpDefinitionNotFound {
                project_id,
                slug: slug.to_string(),
            })
    }

    pub async fn get_mcps_by_slugs(
        &self,
        project_id: i32,
        slugs: &[String],
    ) -> Result<Vec<project_mcp_definitions::Model>, AgentError> {
        if slugs.is_empty() {
            return Ok(vec![]);
        }
        let items = project_mcp_definitions::Entity::find()
            .filter(project_mcp_definitions::Column::ProjectId.eq(project_id))
            .filter(project_mcp_definitions::Column::Slug.is_in(slugs.iter().map(|s| s.as_str())))
            .all(self.db.as_ref())
            .await?;
        items
            .into_iter()
            .map(|item| self.decrypt_mcp_model(item))
            .collect()
    }

    pub async fn create_mcp(
        &self,
        project_id: i32,
        request: CreateMcpDefinitionRequest,
    ) -> Result<project_mcp_definitions::Model, AgentError> {
        validate_slug(&request.slug, "MCP server")?;

        if project_mcp_definitions::Entity::find()
            .filter(project_mcp_definitions::Column::ProjectId.eq(project_id))
            .filter(project_mcp_definitions::Column::Slug.eq(&request.slug))
            .one(self.db.as_ref())
            .await?
            .is_some()
        {
            return Err(AgentError::McpDefinitionAlreadyExists {
                project_id: Some(project_id),
                slug: request.slug,
            });
        }

        let protected_config = self.encrypt_sensitive_config(&request.config)?;
        let active = project_mcp_definitions::ActiveModel {
            project_id: Set(Some(project_id)),
            slug: Set(request.slug.clone()),
            name: Set(request.name),
            description: Set(normalize_description(request.description)),
            config: Set(protected_config),
            ..Default::default()
        };
        let model = active
            .insert(self.db.as_ref())
            .await
            .map_err(|e| fold_mcp_dup(e, Some(project_id), &request.slug))?;
        Ok(self.shown_mcp_model(model))
    }

    pub async fn update_mcp(
        &self,
        project_id: i32,
        slug: &str,
        request: UpdateMcpDefinitionRequest,
    ) -> Result<project_mcp_definitions::Model, AgentError> {
        // Under its lock: a value kept as it is must be the one stored now, not
        // one somebody replaced since.
        let txn = self.db.begin().await?;
        let existing =
            Self::stored_mcp(&txn, project_id, slug, Some(LockType::NoKeyUpdate)).await?;
        let existing_config = existing.config.clone();
        let mut active: project_mcp_definitions::ActiveModel = existing.into();

        if let Some(name) = request.name {
            active.name = Set(name);
        }
        if let Some(description) = request.description {
            active.description = Set(normalize_description(Some(description)));
        }
        if let Some(config) = request.config {
            active.config = Set(self.changed_config(&txn, config, &existing_config).await?);
        }

        let model = active.update(&txn).await?;
        txn.commit().await?;
        Ok(self.shown_mcp_model(model))
    }

    pub async fn delete_mcp(&self, project_id: i32, slug: &str) -> Result<(), AgentError> {
        let existing = Self::stored_mcp(self.db.as_ref(), project_id, slug, None).await?;
        let active: project_mcp_definitions::ActiveModel = existing.into();
        active.delete(self.db.as_ref()).await?;
        Ok(())
    }

    // ── MCP Servers (global — project_id IS NULL) ──

    pub async fn list_global_mcps(
        &self,
    ) -> Result<Vec<project_mcp_definitions::Model>, AgentError> {
        let items = project_mcp_definitions::Entity::find()
            .filter(project_mcp_definitions::Column::ProjectId.is_null())
            .order_by_asc(project_mcp_definitions::Column::Name)
            .all(self.db.as_ref())
            .await?;
        Ok(items
            .into_iter()
            .map(|item| self.shown_mcp_model(item))
            .collect())
    }

    pub async fn get_global_mcp(
        &self,
        slug: &str,
    ) -> Result<project_mcp_definitions::Model, AgentError> {
        Ok(self.shown_mcp_model(Self::stored_global_mcp(self.db.as_ref(), slug, None).await?))
    }

    /// The definition as it is in the database, its values still encrypted.
    async fn stored_global_mcp(
        db: &impl ConnectionTrait,
        slug: &str,
        lock: Option<LockType>,
    ) -> Result<project_mcp_definitions::Model, AgentError> {
        let mut query = project_mcp_definitions::Entity::find()
            .filter(project_mcp_definitions::Column::ProjectId.is_null())
            .filter(project_mcp_definitions::Column::Slug.eq(slug));
        if let Some(lock) = lock {
            query = query.lock(lock);
        }
        query
            .one(db)
            .await?
            .ok_or(AgentError::McpDefinitionNotFound {
                project_id: 0,
                slug: slug.to_string(),
            })
    }

    pub async fn create_global_mcp(
        &self,
        request: CreateMcpDefinitionRequest,
    ) -> Result<project_mcp_definitions::Model, AgentError> {
        validate_slug(&request.slug, "MCP server")?;

        if project_mcp_definitions::Entity::find()
            .filter(project_mcp_definitions::Column::ProjectId.is_null())
            .filter(project_mcp_definitions::Column::Slug.eq(&request.slug))
            .one(self.db.as_ref())
            .await?
            .is_some()
        {
            return Err(AgentError::McpDefinitionAlreadyExists {
                project_id: None,
                slug: request.slug,
            });
        }

        let protected_config = self.encrypt_sensitive_config(&request.config)?;
        let active = project_mcp_definitions::ActiveModel {
            project_id: Set(None),
            slug: Set(request.slug.clone()),
            name: Set(request.name),
            description: Set(normalize_description(request.description)),
            config: Set(protected_config),
            ..Default::default()
        };
        let model = active
            .insert(self.db.as_ref())
            .await
            .map_err(|e| fold_mcp_dup(e, None, &request.slug))?;
        Ok(self.shown_mcp_model(model))
    }

    pub async fn update_global_mcp(
        &self,
        slug: &str,
        request: UpdateMcpDefinitionRequest,
    ) -> Result<project_mcp_definitions::Model, AgentError> {
        // Under its lock: a value kept as it is must be the one stored now, not
        // one somebody replaced since.
        let txn = self.db.begin().await?;
        let existing = Self::stored_global_mcp(&txn, slug, Some(LockType::NoKeyUpdate)).await?;
        let existing_config = existing.config.clone();
        let mut active: project_mcp_definitions::ActiveModel = existing.into();

        if let Some(name) = request.name {
            active.name = Set(name);
        }
        if let Some(description) = request.description {
            active.description = Set(normalize_description(Some(description)));
        }
        if let Some(config) = request.config {
            active.config = Set(self.changed_config(&txn, config, &existing_config).await?);
        }

        let model = active.update(&txn).await?;
        txn.commit().await?;
        Ok(self.shown_mcp_model(model))
    }

    pub async fn delete_global_mcp(&self, slug: &str) -> Result<(), AgentError> {
        let existing = Self::stored_global_mcp(self.db.as_ref(), slug, None).await?;
        let active: project_mcp_definitions::ActiveModel = existing.into();
        active.delete(self.db.as_ref()).await?;
        Ok(())
    }

    /// The MCP servers of a run: project-scoped and global definitions. One
    /// whose stored values cannot be read is left out and named, so that a run
    /// goes on with the others and never hands on an encrypted value.
    ///
    /// Where both have a definition of one slug, the project's is the one
    /// meant. The global one does not stand in for it when it cannot be read.
    pub async fn get_all_available_mcps(
        &self,
        project_id: i32,
        slugs: &[String],
    ) -> Result<AvailableMcps, AgentError> {
        if slugs.is_empty() {
            return Ok(AvailableMcps::default());
        }
        let mut items = project_mcp_definitions::Entity::find()
            .filter(
                Condition::any()
                    .add(project_mcp_definitions::Column::ProjectId.eq(project_id))
                    .add(project_mcp_definitions::Column::ProjectId.is_null()),
            )
            .filter(project_mcp_definitions::Column::Slug.is_in(slugs.iter().map(|s| s.as_str())))
            .all(self.db.as_ref())
            .await?;
        items.sort_by_key(|item| item.project_id.is_none());
        let mut available = AvailableMcps::default();
        let mut seen = std::collections::HashSet::new();
        for item in items {
            let slug = item.slug.clone();
            if !seen.insert(slug.clone()) {
                continue;
            }
            match self.decrypt_mcp_model(item) {
                Ok(model) => available.ready.push(model),
                Err(error) => available.unavailable.push(UnavailableMcp {
                    slug,
                    reason: error.to_string(),
                }),
            }
        }
        Ok(available)
    }

    pub async fn reveal_mcp_config_value(
        &self,
        project_id: Option<i32>,
        slug: &str,
        field_path: &str,
    ) -> Result<String, AgentError> {
        if field_path != "url"
            && !matches!(field_path.split_once('.'), Some(("env" | "headers", name)) if !name.is_empty())
        {
            return Err(AgentError::Validation {
                message: format!(
                    "MCP config field '{field_path}' must identify url or one env or headers value"
                ),
            });
        }
        let model = match project_id {
            Some(project_id) => Self::stored_mcp(self.db.as_ref(), project_id, slug, None).await?,
            None => Self::stored_global_mcp(self.db.as_ref(), slug, None).await?,
        };
        let stored = stored_value(&model.config, field_path).ok_or_else(|| {
            AgentError::McpConfigFieldNotFound {
                slug: slug.to_string(),
                field: field_path.to_string(),
            }
        })?;
        self.open(stored)
            .map_err(|reason| AgentError::StoredValueUnreadable {
                message: format!(
                    "The stored value '{field_path}' of MCP server '{slug}' {reason}. Enter it \
                     again, or start the server with the key it was encrypted with"
                ),
            })
    }

    /// Encrypt the values an earlier release saved as plain text, one
    /// definition at a time. What is already encrypted is never replaced: a
    /// value that does not open is reported and stays as it is, because the
    /// key that opens it may come back.
    pub async fn encrypt_legacy_mcp_configs(&self) -> Result<LegacyEncryptionSummary, AgentError> {
        let models = project_mcp_definitions::Entity::find()
            .order_by_asc(project_mcp_definitions::Column::Id)
            .all(self.db.as_ref())
            .await?;
        let mut summary = LegacyEncryptionSummary::default();
        let mut plain = Vec::new();
        for model in models {
            match self.open_config(&model.config) {
                Ok((_, unreadable)) => {
                    summary.unreadable += unreadable.len() as u64;
                    for (field, reason) in unreadable {
                        report_unreadable(TABLE, model.id, &format!("config.{field}"), reason);
                    }
                    if self.encrypt_plain_values(&model.config)? != model.config {
                        plain.push(model.id);
                    }
                }
                Err(error) => count_row(&mut summary, TABLE, model.id, Err(error))?,
            }
        }
        if plain.is_empty() {
            return Ok(summary);
        }
        check_key(
            self.db.as_ref(),
            &self.encryption_service,
            "MCP server configuration",
        )
        .await?;
        for id in plain {
            count_row(
                &mut summary,
                TABLE,
                id,
                self.encrypt_plain_definition(id).await,
            )?;
        }
        Ok(summary)
    }

    /// Encrypt what is plain text in one definition. `false` when nothing is
    /// any more. The row is read under its lock, so an edit made meanwhile
    /// wins.
    async fn encrypt_plain_definition(&self, id: i32) -> Result<bool, AgentError> {
        let txn = legacy_encryption::begin(self.db.as_ref()).await?;
        let Some(model) = project_mcp_definitions::Entity::find_by_id(id)
            .lock(LockType::NoKeyUpdate)
            .one(&txn)
            .await?
        else {
            return Ok(false);
        };
        let protected = self.encrypt_plain_values(&model.config)?;
        if protected == model.config {
            return Ok(false);
        }
        // Not through the active model: the definition itself does not change.
        project_mcp_definitions::Entity::update_many()
            .col_expr(
                project_mcp_definitions::Column::Config,
                Expr::value(protected),
            )
            .filter(project_mcp_definitions::Column::Id.eq(id))
            .exec(&txn)
            .await?;
        txn.commit().await?;
        Ok(true)
    }

    /// `config` with its plain text encrypted, each new value opened again and
    /// compared, and everything else as it is.
    fn encrypt_plain_values(
        &self,
        config: &serde_json::Value,
    ) -> Result<serde_json::Value, AgentError> {
        let mut protected = config.clone();
        Self::transform_sensitive_config_values(&mut protected, |path, value| {
            if value.starts_with(ENCRYPTED_VALUE_PREFIX)
                || is_sealed_without_marker(&self.encryption_service, value)
            {
                return Ok(value.to_string());
            }
            let encrypted = self.seal(path, value)?;
            if self.open(&encrypted).as_deref() != Ok(value) {
                return Err(AgentError::EncryptionError {
                    message: format!(
                        "The encrypted MCP config value '{path}' does not read back as the original"
                    ),
                });
            }
            Ok(encrypted)
        })?;
        Ok(protected)
    }
}

/// The sensitive value at `path` (`url`, `env.NAME` or `headers.NAME`).
fn stored_value<'a>(config: &'a serde_json::Value, path: &str) -> Option<&'a str> {
    match path.split_once('.') {
        None => config.get(path),
        Some((section, name)) => config.get(section)?.get(name),
    }?
    .as_str()
}

/// Map a Sea-ORM insert error to a typed `AlreadyExists` variant when the
/// underlying cause is a Postgres unique-constraint violation. The generic
/// `From<DbErr>` impl already detects this but can't attach the authoritative
/// project_id/slug — do that here at the call site and fall through to the
/// default conversion for anything else.
fn fold_skill_dup(err: sea_orm::DbErr, project_id: Option<i32>, slug: &str) -> AgentError {
    if err
        .to_string()
        .contains("duplicate key value violates unique constraint")
    {
        return AgentError::SkillDefinitionAlreadyExists {
            project_id,
            slug: slug.to_string(),
        };
    }
    AgentError::from(err)
}

fn fold_mcp_dup(err: sea_orm::DbErr, project_id: Option<i32>, slug: &str) -> AgentError {
    if err
        .to_string()
        .contains("duplicate key value violates unique constraint")
    {
        return AgentError::McpDefinitionAlreadyExists {
            project_id,
            slug: slug.to_string(),
        };
    }
    AgentError::from(err)
}

#[cfg(test)]
mod sealed_values_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use serde_json::json;

    fn service() -> DefinitionService {
        DefinitionService::new(
            Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection()),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "mcp-definition-test",
            )),
        )
    }

    fn skill_model(description: Option<&str>) -> project_skill_definitions::Model {
        project_skill_definitions::Model {
            id: 3,
            project_id: None,
            slug: "notes".to_string(),
            name: "Notes".to_string(),
            description: description.map(str::to_string),
            content: "# Notes".to_string(),
            archive: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    /// `SET "description" = $n` in the debug form of a recorded statement.
    const DESCRIPTION_SET: &str = r#"\"description\" = $"#;

    /// The UPDATE statement a mock connection recorded, as its debug form.
    fn recorded_update(db: Arc<DatabaseConnection>) -> String {
        let db = Arc::try_unwrap(db).expect("service dropped, so the test owns the connection");
        db.into_transaction_log()
            .into_iter()
            .map(|txn| format!("{txn:?}"))
            .find(|txn| txn.contains("UPDATE"))
            .expect("the update should have issued an UPDATE statement")
    }

    #[test]
    fn empty_description_normalizes_to_none() {
        assert_eq!(normalize_description(Some(String::new())), None);
        assert_eq!(normalize_description(Some("   ".to_string())), None);
        assert_eq!(normalize_description(None), None);
        assert_eq!(
            normalize_description(Some("Team notes".to_string())),
            Some("Team notes".to_string())
        );
    }

    #[tokio::test]
    async fn empty_description_on_skill_update_clears_it() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![skill_model(Some("old text"))]])
                .append_query_results([vec![skill_model(None)]])
                .into_connection(),
        );
        let service = DefinitionService::new(
            db.clone(),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "skill-description-test",
            )),
        );

        let updated = service
            .update_global_skill(
                "notes",
                UpdateSkillDefinitionRequest {
                    name: None,
                    description: Some(String::new()),
                    content: None,
                    archive: None,
                },
            )
            .await
            .expect("clearing the description should succeed");
        drop(service);

        assert_eq!(updated.description, None);
        let update = recorded_update(db);
        assert!(
            update.contains(DESCRIPTION_SET),
            "the UPDATE must write the description column: {update}"
        );
        assert!(
            update.contains("String(None)"),
            "an empty description must be stored as NULL, not \"\": {update}"
        );
    }

    #[tokio::test]
    async fn omitted_description_on_mcp_update_keeps_it() {
        let existing = project_mcp_definitions::Model {
            id: 9,
            project_id: Some(4),
            slug: "docs".to_string(),
            name: "Docs".to_string(),
            description: Some("Search the docs".to_string()),
            config: json!({"command": "docs-mcp"}),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let renamed = project_mcp_definitions::Model {
            name: "Docs search".to_string(),
            ..existing.clone()
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![existing]])
                .append_query_results([vec![renamed]])
                .into_connection(),
        );
        let service = DefinitionService::new(
            db.clone(),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "mcp-description-test",
            )),
        );

        let updated = service
            .update_mcp(
                4,
                "docs",
                UpdateMcpDefinitionRequest {
                    name: Some("Docs search".to_string()),
                    description: None,
                    config: None,
                },
            )
            .await
            .expect("renaming should succeed");
        drop(service);

        assert_eq!(updated.description.as_deref(), Some("Search the docs"));
        let update = recorded_update(db);
        assert!(
            !update.contains(DESCRIPTION_SET),
            "an omitted description must not be written: {update}"
        );
    }

    #[test]
    fn sensitive_mcp_values_are_encrypted_decrypted_and_masked() {
        let service = service();
        let original = json!({
            "url": "https://user:password@mcp.example.test/rpc?token=secret",
            "env": {"API_TOKEN": "secret-token", "EMPTY": ""},
            "headers": {"Authorization": "Bearer secret"}
        });

        let encrypted = service.encrypt_sensitive_config(&original).unwrap();
        assert_ne!(encrypted["url"], original["url"]);
        assert!(encrypted["url"]
            .as_str()
            .unwrap()
            .starts_with(ENCRYPTED_VALUE_PREFIX));
        assert_ne!(encrypted["env"]["API_TOKEN"], "secret-token");
        assert!(encrypted["env"]["API_TOKEN"]
            .as_str()
            .unwrap()
            .starts_with(ENCRYPTED_VALUE_PREFIX));
        assert_eq!(
            service.decrypt_sensitive_config(&encrypted).unwrap(),
            original
        );

        let mut masked = original;
        DefinitionService::mask_sensitive_config(&mut masked);
        assert_eq!(masked["url"], MASKED_VALUE);
        assert_eq!(masked["env"]["API_TOKEN"], MASKED_VALUE);
        assert_eq!(masked["env"]["EMPTY"], "");
        assert_eq!(masked["headers"]["Authorization"], MASKED_VALUE);
    }

    #[test]
    fn masked_mcp_update_preserves_existing_credentials() {
        let existing = json!({
            "url": "https://user:old-secret@mcp.example.test/rpc",
            "env": {"API_TOKEN": "old-secret"},
            "headers": {"Authorization": "Bearer old"}
        });
        let mut replacement = json!({
            "url": "***",
            "env": {"API_TOKEN": "***", "REGION": "eu-west-1"},
            "headers": {"Authorization": "***"}
        });

        DefinitionService::merge_masked_config(&existing, &mut replacement, "")
            .expect("matching masked paths should preserve existing credentials");

        assert_eq!(
            replacement["url"],
            "https://user:old-secret@mcp.example.test/rpc"
        );
        assert_eq!(replacement["env"]["API_TOKEN"], "old-secret");
        assert_eq!(replacement["env"]["REGION"], "eu-west-1");
        assert_eq!(replacement["headers"]["Authorization"], "Bearer old");
    }

    #[test]
    fn masked_mcp_update_rejects_renamed_credential() {
        let existing = json!({
            "env": {"API_TOKEN": "old-secret"},
            "headers": {"Authorization": "Bearer old"}
        });
        let mut replacement = json!({
            "env": {"RENAMED_TOKEN": "***"},
            "headers": {"X-Authorization": "***"}
        });

        let error = DefinitionService::merge_masked_config(&existing, &mut replacement, "")
            .expect_err("a masked value cannot be moved to a new MCP config path");

        assert!(matches!(error, AgentError::Validation { .. }));
        assert!(error.to_string().contains("env.RENAMED_TOKEN"));
    }

    #[test]
    fn masked_mcp_update_rejects_credential_in_new_section() {
        let existing = json!({
            "env": {"API_TOKEN": "old-secret"}
        });
        let mut replacement = json!({
            "env": {"API_TOKEN": "***"},
            "headers": {"Authorization": "***"}
        });

        let error = DefinitionService::merge_masked_config(&existing, &mut replacement, "")
            .expect_err("a masked value cannot be added beneath a new parent path");

        assert!(matches!(error, AgentError::Validation { .. }));
        assert!(error.to_string().contains("headers"));
    }

    #[test]
    fn malformed_sensitive_mcp_values_are_rejected_and_fail_safe_masked() {
        let service = service();
        for malformed in [
            json!("API_TOKEN=plaintext"),
            json!(["Authorization", "Bearer plaintext"]),
            json!({"env": "API_TOKEN=plaintext"}),
            json!({"env": {"API_TOKEN": 12345}}),
            json!({"headers": ["Authorization", "Bearer plaintext"]}),
            json!({"url": 12345}),
        ] {
            assert!(matches!(
                service.encrypt_sensitive_config(&malformed),
                Err(AgentError::Validation { .. })
            ));

            let mut masked = malformed;
            DefinitionService::mask_sensitive_config(&mut masked);
            assert!(!masked.to_string().contains("plaintext"));
            assert!(!masked.to_string().contains("12345"));
        }
    }

    fn mcp_model(config: serde_json::Value) -> project_mcp_definitions::Model {
        project_mcp_definitions::Model {
            id: 7,
            project_id: Some(42),
            slug: "remote-docs".to_string(),
            name: "Remote docs".to_string(),
            description: None,
            config,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    #[tokio::test]
    async fn reveal_mcp_config_value_returns_only_the_requested_secret() {
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "mcp-definition-test",
        ));
        let plaintext = json!({
            "url": "https://user:password@mcp.example.test/rpc?token=secret",
            "env": {"API_TOKEN": "env-secret"},
            "headers": {"Authorization": "Bearer header-secret"}
        });
        let encryptor = DefinitionService::new(
            Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection()),
            encryption_service.clone(),
        );
        let protected = encryptor.encrypt_sensitive_config(&plaintext).unwrap();
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([
                vec![mcp_model(protected.clone())],
                vec![mcp_model(protected)],
            ])
            .into_connection();
        let service = DefinitionService::new(Arc::new(db), encryption_service);

        let url = service
            .reveal_mcp_config_value(Some(42), "remote-docs", "url")
            .await
            .unwrap();
        let header = service
            .reveal_mcp_config_value(Some(42), "remote-docs", "headers.Authorization")
            .await
            .unwrap();

        assert_eq!(url, plaintext["url"]);
        assert_eq!(header, "Bearer header-secret");
    }

    #[tokio::test]
    async fn reveal_mcp_config_value_rejects_non_sensitive_fields() {
        let config = json!({"command": "npx", "args": ["server-package"]});
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![mcp_model(config)]])
            .into_connection();
        let service = DefinitionService::new(
            Arc::new(db),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "mcp-definition-test",
            )),
        );

        let error = service
            .reveal_mcp_config_value(Some(42), "remote-docs", "command")
            .await
            .unwrap_err();

        assert!(matches!(error, AgentError::Validation { .. }));
    }
}
