// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, ModelTrait, QueryFilter,
    QueryOrder, Set, TransactionTrait,
};
use temps_entities::{ai_gateway_config, ai_provider_keys, ai_provider_models};

use crate::error::AiGatewayError;
use crate::services::{GatewayService, ProviderKeyService};
use crate::types::DiscoveredModel;

pub const MODEL_SOURCE_DISCOVERED: &str = "discovered";
pub const MODEL_SOURCE_MANUAL: &str = "manual";
pub const MODEL_SOURCE_BOOTSTRAP: &str = "bootstrap";

/// Persistent provider-key-scoped model inventory. Keys can have different
/// entitlements or base URLs, so a global provider model list is insufficient.
pub struct ProviderModelService {
    db: Arc<DatabaseConnection>,
    keys: Arc<ProviderKeyService>,
    gateway: Arc<GatewayService>,
}

impl ProviderModelService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        keys: Arc<ProviderKeyService>,
        gateway: Arc<GatewayService>,
    ) -> Self {
        Self { db, keys, gateway }
    }

    pub async fn list_for_key(
        &self,
        provider_key_id: i32,
    ) -> Result<Vec<ai_provider_models::Model>, AiGatewayError> {
        let _ = self.keys.get_by_id(provider_key_id).await?;
        Ok(ai_provider_models::Entity::find()
            .filter(ai_provider_models::Column::ProviderKeyId.eq(provider_key_id))
            .order_by_desc(ai_provider_models::Column::IsAvailable)
            .order_by_desc(ai_provider_models::Column::IsEnabled)
            .order_by_asc(ai_provider_models::Column::ModelId)
            .all(self.db.as_ref())
            .await?)
    }

    pub async fn list_active_catalog(
        &self,
    ) -> Result<Vec<crate::types::ModelInfo>, AiGatewayError> {
        let active_key_ids: Vec<i32> = self
            .keys
            .list_active()
            .await?
            .into_iter()
            .map(|key| key.id)
            .collect();
        if active_key_ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = ai_provider_models::Entity::find()
            .filter(ai_provider_models::Column::ProviderKeyId.is_in(active_key_ids))
            .filter(ai_provider_models::Column::IsEnabled.eq(true))
            .filter(ai_provider_models::Column::IsAvailable.eq(true))
            .order_by_asc(ai_provider_models::Column::ModelId)
            .all(self.db.as_ref())
            .await?;
        let mut models: Vec<crate::types::ModelInfo> = rows
            .into_iter()
            .map(|row| crate::types::ModelInfo {
                id: row.model_id,
                object: "model".to_string(),
                owned_by: row.owned_by.unwrap_or_else(|| "custom".to_string()),
            })
            .collect();
        models.dedup_by(|left, right| left.id == right.id);
        Ok(models)
    }

    /// The active catalog narrowed to the models `project_id` may use: the
    /// `allowed_models` of its `project:{id}` config, else of the `instance`
    /// config. A NULL `allowed_models` sets no policy at that scope (the row
    /// may only carry limits), so the next scope's applies; with no policy
    /// anywhere the whole catalog is usable. An empty or malformed list
    /// allows nothing, as it does when a model is resolved for a call.
    pub async fn list_catalog_for_project(
        &self,
        project_id: Option<i32>,
    ) -> Result<Vec<crate::types::ModelInfo>, AiGatewayError> {
        let Some((_, allowed)) = self.allowed_models_for(project_id).await? else {
            return self.list_active_catalog().await;
        };
        if allowed.is_empty() {
            return Ok(Vec::new());
        }
        let mut models = self.list_active_catalog().await?;
        models.retain(|model| allowed.contains(&model.id));
        Ok(models)
    }

    /// Refuse `model` when the policy that applies to `project_id` does not
    /// allow it, by the same rules as [`Self::list_catalog_for_project`]: a
    /// model the listing leaves out cannot be called either.
    pub async fn ensure_model_allowed(
        &self,
        project_id: Option<i32>,
        model: &str,
    ) -> Result<(), AiGatewayError> {
        match self.allowed_models_for(project_id).await? {
            Some((scope, allowed)) if !allowed.contains(model) => {
                Err(AiGatewayError::ModelNotAllowed {
                    model: model.to_string(),
                    scope,
                })
            }
            _ => Ok(()),
        }
    }

    /// [`Self::ensure_model_allowed`] for every model one request runs, read
    /// with one lookup of the policy. `unnamed` says why the request may also
    /// run a model it does not name: with a policy in force that is refused,
    /// since the policy cannot be checked against a model nobody named.
    pub async fn ensure_models_allowed(
        &self,
        project_id: Option<i32>,
        models: &[String],
        unnamed: Option<&str>,
    ) -> Result<(), AiGatewayError> {
        let Some((scope, allowed)) = self.allowed_models_for(project_id).await? else {
            return Ok(());
        };
        if let Some(model) = models.iter().find(|model| !allowed.contains(*model)) {
            return Err(AiGatewayError::ModelNotAllowed {
                model: model.clone(),
                scope,
            });
        }
        match unnamed {
            Some(reason) => Err(AiGatewayError::Validation {
                message: format!(
                    "The request uses {reason}, which the allowed models of scope '{scope}' \
                     cannot be checked against. Name every model instead."
                ),
            }),
            None => Ok(()),
        }
    }

    /// The model policy that applies to `project_id`: `None` when no scope
    /// sets one, else the scope that does (the most specific) and the model
    /// ids it allows.
    async fn allowed_models_for(
        &self,
        project_id: Option<i32>,
    ) -> Result<Option<(String, HashSet<String>)>, AiGatewayError> {
        let mut scopes: Vec<String> = Vec::with_capacity(2);
        if let Some(project_id) = project_id {
            scopes.push(format!("project:{project_id}"));
        }
        scopes.push("instance".to_string());
        let rows = ai_gateway_config::Entity::find()
            .filter(ai_gateway_config::Column::Scope.is_in(scopes.clone()))
            .all(self.db.as_ref())
            .await?;
        for scope in &scopes {
            let policy = rows
                .iter()
                .find(|row| &row.scope == scope)
                .and_then(|row| row.allowed_models.as_ref());
            if let Some(policy) = policy {
                let allowed = policy
                    .as_array()
                    .map(|models| {
                        models
                            .iter()
                            .filter_map(|model| model.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                return Ok(Some((scope.clone(), allowed)));
            }
        }
        Ok(None)
    }

    pub async fn seed_bootstrap(
        &self,
        key: &ai_provider_keys::Model,
    ) -> Result<(), AiGatewayError> {
        let models = self.gateway.available_models_for_provider(&key.provider);
        if models.is_empty() {
            return Ok(());
        }
        // A key whose catalog was ever discovered has a real inventory: the
        // bootstrap list is only a guess at what an unknown key serves, and
        // inserting it would offer, and pick as defaults, models that key may
        // not be entitled to until the next refresh succeeds.
        let discovered = ai_provider_models::Entity::find()
            .filter(ai_provider_models::Column::ProviderKeyId.eq(key.id))
            .filter(ai_provider_models::Column::Source.eq(MODEL_SOURCE_DISCOVERED))
            .one(self.db.as_ref())
            .await?;
        if discovered.is_some() {
            return Ok(());
        }
        let rows = models
            .into_iter()
            .map(|model| ai_provider_models::ActiveModel {
                provider_key_id: Set(key.id),
                display_name: Set(model.id.clone()),
                model_id: Set(model.id),
                source: Set(MODEL_SOURCE_BOOTSTRAP.to_string()),
                is_available: Set(true),
                is_enabled: Set(true),
                owned_by: Set(Some(model.owned_by)),
                ..Default::default()
            });
        ai_provider_models::Entity::insert_many(rows)
            .on_conflict(
                OnConflict::columns([
                    ai_provider_models::Column::ProviderKeyId,
                    ai_provider_models::Column::ModelId,
                ])
                .do_nothing()
                .to_owned(),
            )
            .exec_without_returning(self.db.as_ref())
            .await?;
        Ok(())
    }

    pub async fn refresh(
        &self,
        provider_key_id: i32,
    ) -> Result<Vec<ai_provider_models::Model>, AiGatewayError> {
        let discovered = self
            .gateway
            .discover_model_catalog_for_key(provider_key_id)
            .await?;
        self.apply_discovered(provider_key_id, discovered).await
    }

    /// Replace a key's discovered catalog with `discovered`: listed models
    /// become available (new ones enabled), previously discovered models the
    /// listing no longer contains become unavailable, and manual rows and
    /// the administrator's enable/disable choices are kept.
    pub async fn apply_discovered(
        &self,
        provider_key_id: i32,
        discovered: Vec<DiscoveredModel>,
    ) -> Result<Vec<ai_provider_models::Model>, AiGatewayError> {
        let existing = self.list_for_key(provider_key_id).await?;
        let manual_ids: HashSet<&str> = existing
            .iter()
            .filter(|model| model.source == MODEL_SOURCE_MANUAL)
            .map(|model| model.model_id.as_str())
            .collect();
        let existing_by_id: HashMap<&str, &ai_provider_models::Model> = existing
            .iter()
            .map(|model| (model.model_id.as_str(), model))
            .collect();
        let now = chrono::Utc::now();
        let transaction = self.db.begin().await?;

        ai_provider_models::Entity::update_many()
            .col_expr(
                ai_provider_models::Column::IsAvailable,
                sea_orm::sea_query::Expr::value(false),
            )
            .filter(ai_provider_models::Column::ProviderKeyId.eq(provider_key_id))
            .filter(ai_provider_models::Column::Source.ne(MODEL_SOURCE_MANUAL))
            .exec(&transaction)
            .await?;

        for discovered_model in discovered {
            let DiscoveredModel {
                info: model,
                details,
            } = discovered_model;
            let metadata = details
                .as_ref()
                .and_then(|details| serde_json::to_value(details).ok());
            // The catalogue's own name when it gives one, else the id.
            let display_name = details
                .as_ref()
                .and_then(|details| details.name.clone())
                .unwrap_or_else(|| model.id.clone());
            if manual_ids.contains(model.id.as_str()) {
                continue;
            }
            if let Some(existing) = existing_by_id.get(model.id.as_str()) {
                let mut active: ai_provider_models::ActiveModel = (*existing).clone().into();
                active.display_name = Set(display_name);
                active.source = Set(MODEL_SOURCE_DISCOVERED.to_string());
                active.is_available = Set(true);
                active.owned_by = Set(Some(model.owned_by));
                active.metadata = Set(metadata);
                active.last_seen_at = Set(Some(now));
                active.update(&transaction).await?;
            } else {
                ai_provider_models::ActiveModel {
                    provider_key_id: Set(provider_key_id),
                    model_id: Set(model.id),
                    display_name: Set(display_name),
                    source: Set(MODEL_SOURCE_DISCOVERED.to_string()),
                    is_available: Set(true),
                    is_enabled: Set(true),
                    owned_by: Set(Some(model.owned_by)),
                    metadata: Set(metadata),
                    last_seen_at: Set(Some(now)),
                    ..Default::default()
                }
                .insert(&transaction)
                .await?;
            }
        }
        transaction.commit().await?;
        self.list_for_key(provider_key_id).await
    }

    pub async fn add_manual(
        &self,
        provider_key_id: i32,
        model_id: &str,
        display_name: Option<&str>,
    ) -> Result<ai_provider_models::Model, AiGatewayError> {
        let model_id = validate_model_id(model_id)?;
        let display_name = display_name.map(validate_display_name).transpose()?;
        let _ = self.keys.get_by_id(provider_key_id).await?;
        let existing = ai_provider_models::Entity::find()
            .filter(ai_provider_models::Column::ProviderKeyId.eq(provider_key_id))
            .filter(ai_provider_models::Column::ModelId.eq(model_id))
            .one(self.db.as_ref())
            .await?;
        if let Some(model) = existing {
            if model.is_enabled && model.is_available {
                return Err(AiGatewayError::Validation {
                    message: format!(
                        "Model '{model_id}' already exists for provider key {provider_key_id}"
                    ),
                });
            }
            // Row already exists but was disabled/unavailable (e.g. left over
            // from a refresh, or manually disabled): re-enable it instead of
            // erroring, since the row is otherwise indistinguishable to the
            // caller from "model not yet added". Mark it manual so the next
            // refresh() doesn't zero out is_available again if the provider's
            // discovery response happens to omit this model that time --
            // that's the same reason the fresh-insert branch below is manual.
            let mut active: ai_provider_models::ActiveModel = model.into();
            active.is_enabled = Set(true);
            active.is_available = Set(true);
            active.source = Set(MODEL_SOURCE_MANUAL.to_string());
            if let Some(name) = display_name {
                active.display_name = Set(name.to_string());
            }
            return Ok(active.update(self.db.as_ref()).await?);
        }
        Ok(ai_provider_models::ActiveModel {
            provider_key_id: Set(provider_key_id),
            model_id: Set(model_id.to_string()),
            display_name: Set(display_name.unwrap_or(model_id).to_string()),
            source: Set(MODEL_SOURCE_MANUAL.to_string()),
            is_available: Set(true),
            is_enabled: Set(true),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await?)
    }

    pub async fn set_enabled(
        &self,
        provider_key_id: i32,
        model_row_id: i32,
        enabled: bool,
    ) -> Result<ai_provider_models::Model, AiGatewayError> {
        let key = self.keys.get_by_id(provider_key_id).await?;
        let model = ai_provider_models::Entity::find()
            .filter(ai_provider_models::Column::ProviderKeyId.eq(provider_key_id))
            .filter(ai_provider_models::Column::Id.eq(model_row_id))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| AiGatewayError::ModelNotFound {
                model: model_row_id.to_string(),
            })?;
        if !enabled && key.default_model.as_deref() == Some(model.model_id.as_str()) {
            return Err(AiGatewayError::Validation {
                message: format!(
                    "Model '{}' is the default for provider key {provider_key_id}; select another default before disabling it",
                    model.model_id
                ),
            });
        }
        let mut active: ai_provider_models::ActiveModel = model.into();
        active.is_enabled = Set(enabled);
        Ok(active.update(self.db.as_ref()).await?)
    }

    pub async fn ensure_selectable(
        &self,
        provider_key_id: i32,
        model_id: &str,
    ) -> Result<(), AiGatewayError> {
        let selectable = ai_provider_models::Entity::find()
            .filter(ai_provider_models::Column::ProviderKeyId.eq(provider_key_id))
            .filter(ai_provider_models::Column::ModelId.eq(model_id))
            .filter(ai_provider_models::Column::IsEnabled.eq(true))
            .filter(ai_provider_models::Column::IsAvailable.eq(true))
            .one(self.db.as_ref())
            .await?;
        if selectable.is_none() {
            return Err(AiGatewayError::Validation {
                message: format!(
                    "Default model '{model_id}' must be available and enabled for provider key {provider_key_id}"
                ),
            });
        }
        Ok(())
    }

    pub async fn delete_manual(
        &self,
        provider_key_id: i32,
        model_row_id: i32,
    ) -> Result<(), AiGatewayError> {
        let key = self.keys.get_by_id(provider_key_id).await?;
        let model = ai_provider_models::Entity::find()
            .filter(ai_provider_models::Column::ProviderKeyId.eq(provider_key_id))
            .filter(ai_provider_models::Column::Id.eq(model_row_id))
            .filter(ai_provider_models::Column::Source.eq(MODEL_SOURCE_MANUAL))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| AiGatewayError::Validation {
                message: format!("Manual model row {model_row_id} was not found for provider key {provider_key_id}"),
            })?;
        if key.default_model.as_deref() == Some(model.model_id.as_str()) {
            return Err(AiGatewayError::Validation {
                message: format!(
                    "Model '{}' is the default for provider key {provider_key_id}; select another default before deleting it",
                    model.model_id
                ),
            });
        }
        model.delete(self.db.as_ref()).await?;
        Ok(())
    }
}

fn validate_model_id(model_id: &str) -> Result<&str, AiGatewayError> {
    let model_id = model_id.trim();
    if model_id.is_empty() || model_id.len() > 255 || model_id.chars().any(char::is_control) {
        return Err(AiGatewayError::Validation {
            message: "Model ID must contain 1-255 non-control characters".to_string(),
        });
    }
    Ok(model_id)
}

fn validate_display_name(display_name: &str) -> Result<&str, AiGatewayError> {
    let display_name = display_name.trim();
    if display_name.is_empty()
        || display_name.len() > 255
        || display_name.chars().any(char::is_control)
    {
        return Err(AiGatewayError::Validation {
            message: "Display name must contain 1-255 non-control characters".to_string(),
        });
    }
    Ok(display_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};

    fn model(model_id: &str, enabled: bool, available: bool) -> ai_provider_models::Model {
        let now = chrono::Utc::now();
        ai_provider_models::Model {
            id: 11,
            provider_key_id: 7,
            model_id: model_id.to_string(),
            display_name: model_id.to_string(),
            source: MODEL_SOURCE_DISCOVERED.to_string(),
            is_available: available,
            is_enabled: enabled,
            owned_by: Some("openai".to_string()),
            metadata: None,
            last_seen_at: Some(now),
            created_at: now,
            updated_at: now,
        }
    }

    fn service_with_results(
        results: impl IntoIterator<Item = Vec<ai_provider_models::Model>>,
    ) -> ProviderModelService {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(results)
                .into_connection(),
        );
        let encryption = Arc::new(
            temps_core::EncryptionService::new("01234567890123456789012345678901").unwrap(),
        );
        let keys = Arc::new(ProviderKeyService::new(db.clone(), encryption));
        let gateway = Arc::new(GatewayService::new(keys.clone()));
        ProviderModelService::new(db, keys, gateway)
    }

    fn config(scope: &str, allowed_models: Option<serde_json::Value>) -> ai_gateway_config::Model {
        let now = chrono::Utc::now();
        ai_gateway_config::Model {
            id: 1,
            scope: scope.to_string(),
            allowed_models,
            max_requests_per_minute: None,
            max_cost_per_month_microcents: None,
            created_at: now,
            updated_at: now,
            provider_type: "gateway".to_string(),
            agent_cli_provider_id: None,
            interactive_bridge_enabled: false,
            summary_provider_id: None,
            summary_model: None,
            summary_thinking_level: None,
        }
    }

    /// A service whose database answers, in order: the model-policy rows,
    /// the active provider keys, then their enabled and available models.
    fn catalog_service(
        policy: Vec<ai_gateway_config::Model>,
        models: Vec<ai_provider_models::Model>,
    ) -> (ProviderModelService, Arc<DatabaseConnection>) {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([policy])
                .append_query_results([vec![provider_key(1)]])
                .append_query_results([models])
                .into_connection(),
        );
        let encryption = Arc::new(
            temps_core::EncryptionService::new("01234567890123456789012345678901").unwrap(),
        );
        let keys = Arc::new(ProviderKeyService::new(db.clone(), encryption));
        let gateway = Arc::new(GatewayService::new(keys.clone()));
        (ProviderModelService::new(db.clone(), keys, gateway), db)
    }

    fn ids(models: &[crate::types::ModelInfo]) -> Vec<&str> {
        models.iter().map(|model| model.id.as_str()).collect()
    }

    #[tokio::test]
    async fn a_project_without_a_model_policy_may_use_the_whole_catalog() {
        let (service, _) = catalog_service(
            vec![config("project:7", None)],
            vec![model("model-a", true, true), model("model-b", true, true)],
        );
        let models = service.list_catalog_for_project(Some(7)).await.unwrap();
        assert_eq!(ids(&models), ["model-a", "model-b"]);
    }

    #[tokio::test]
    async fn the_projects_policy_narrows_the_catalog_and_names_only_that_project() {
        let (service, db) = catalog_service(
            vec![
                config("project:7", Some(serde_json::json!(["model-b"]))),
                config("instance", Some(serde_json::json!(["model-a"]))),
            ],
            vec![model("model-a", true, true), model("model-b", true, true)],
        );
        let models = service.list_catalog_for_project(Some(7)).await.unwrap();
        assert_eq!(ids(&models), ["model-b"], "the project's scope wins");
        drop(service);
        let log = format!("{:?}", Arc::try_unwrap(db).unwrap().into_transaction_log());
        assert!(log.contains("project:7"), "{log}");
        assert!(!log.contains("project:8"), "{log}");
    }

    #[tokio::test]
    async fn the_instance_policy_applies_when_the_project_sets_none() {
        let (service, _) = catalog_service(
            vec![
                config("project:7", None),
                config("instance", Some(serde_json::json!(["model-a"]))),
            ],
            vec![model("model-a", true, true), model("model-b", true, true)],
        );
        let models = service.list_catalog_for_project(Some(7)).await.unwrap();
        assert_eq!(ids(&models), ["model-a"]);
    }

    #[tokio::test]
    async fn an_empty_or_malformed_policy_allows_nothing() {
        for policy in [serde_json::json!([]), serde_json::json!("model-a")] {
            let (service, _) = catalog_service(
                vec![config("project:7", Some(policy.clone()))],
                vec![model("model-a", true, true)],
            );
            let models = service.list_catalog_for_project(Some(7)).await.unwrap();
            assert!(models.is_empty(), "{policy}");
        }
    }

    #[tokio::test]
    async fn a_call_is_allowed_exactly_when_the_listing_would_show_its_model() {
        let policy = || {
            vec![
                config("project:7", Some(serde_json::json!(["model-b"]))),
                config("instance", Some(serde_json::json!(["model-a"]))),
            ]
        };
        let (service, _) = catalog_service(policy(), Vec::new());
        assert!(service
            .ensure_model_allowed(Some(7), "model-b")
            .await
            .is_ok());
        let (service, _) = catalog_service(policy(), Vec::new());
        match service.ensure_model_allowed(Some(7), "model-a").await {
            Err(AiGatewayError::ModelNotAllowed { model, scope }) => {
                assert_eq!((model.as_str(), scope.as_str()), ("model-a", "project:7"));
            }
            other => panic!("expected ModelNotAllowed, got {other:?}"),
        }
        // No policy anywhere allows every model; an empty one allows none.
        let (service, _) = catalog_service(vec![config("project:7", None)], Vec::new());
        assert!(service
            .ensure_model_allowed(Some(7), "model-a")
            .await
            .is_ok());
        let (service, _) = catalog_service(
            vec![config("instance", Some(serde_json::json!([])))],
            Vec::new(),
        );
        assert!(matches!(
            service.ensure_model_allowed(None, "model-a").await,
            Err(AiGatewayError::ModelNotAllowed { .. })
        ));
    }

    #[tokio::test]
    async fn every_model_a_request_runs_must_be_allowed() {
        let policy = || {
            vec![config(
                "project:7",
                Some(serde_json::json!(["model-a", "model-b"])),
            )]
        };
        let models = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let (service, _) = catalog_service(policy(), Vec::new());
        assert!(service
            .ensure_models_allowed(Some(7), &models(&["model-a", "model-b"]), None)
            .await
            .is_ok());
        let (service, _) = catalog_service(policy(), Vec::new());
        match service
            .ensure_models_allowed(Some(7), &models(&["model-a", "model-c"]), None)
            .await
        {
            Err(AiGatewayError::ModelNotAllowed { model, .. }) => assert_eq!(model, "model-c"),
            other => panic!("expected ModelNotAllowed, got {other:?}"),
        }
        // A model the request lets Anthropic pick cannot be checked.
        let (service, _) = catalog_service(policy(), Vec::new());
        assert!(matches!(
            service
                .ensure_models_allowed(Some(7), &models(&["model-a"]), Some("a mode"))
                .await,
            Err(AiGatewayError::Validation { .. })
        ));
        // Without a policy, nothing is checked.
        let (service, _) = catalog_service(vec![config("project:7", None)], Vec::new());
        assert!(service
            .ensure_models_allowed(Some(7), &models(&["model-z"]), Some("a mode"))
            .await
            .is_ok());
    }

    /// A failed read is an error, never an empty or an unrestricted catalog.
    #[tokio::test]
    async fn a_failed_read_is_an_error_not_a_catalog() {
        let failure = || sea_orm::DbErr::Custom("connection reset".to_string());
        // The policy read fails.
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([failure()])
                .into_connection(),
        );
        let encryption = Arc::new(
            temps_core::EncryptionService::new("01234567890123456789012345678901").unwrap(),
        );
        let keys = Arc::new(ProviderKeyService::new(db.clone(), encryption.clone()));
        let gateway = Arc::new(GatewayService::new(keys.clone()));
        let service = ProviderModelService::new(db, keys, gateway);
        assert!(service.list_catalog_for_project(Some(7)).await.is_err());

        // The policy is read, then the catalog read fails.
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![config(
                    "project:7",
                    Some(serde_json::json!(["model-a"])),
                )]])
                .append_query_errors([failure()])
                .into_connection(),
        );
        let keys = Arc::new(ProviderKeyService::new(db.clone(), encryption));
        let gateway = Arc::new(GatewayService::new(keys.clone()));
        let service = ProviderModelService::new(db, keys, gateway);
        assert!(service.list_catalog_for_project(Some(7)).await.is_err());
    }

    fn provider_key(id: i32) -> ai_provider_keys::Model {
        let now = chrono::Utc::now();
        ai_provider_keys::Model {
            id,
            provider: "anthropic".to_string(),
            display_name: "Anthropic".to_string(),
            api_key_encrypted: "encrypted".to_string(),
            base_url: None,
            default_model: None,
            is_active: true,
            trusted_private_address: None,
            trusted_private_address_set_by: None,
            trusted_private_address_set_at: None,
            capabilities: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn manual_model_id_is_trimmed_and_validated() {
        assert_eq!(
            validate_model_id("  vendor/model-v2  ").unwrap(),
            "vendor/model-v2"
        );
        assert!(matches!(
            validate_model_id("\n"),
            Err(AiGatewayError::Validation { .. })
        ));
        assert!(matches!(
            validate_model_id(&"x".repeat(256)),
            Err(AiGatewayError::Validation { .. })
        ));
    }

    #[tokio::test]
    async fn add_manual_reenables_existing_disabled_row_instead_of_erroring() {
        let mut reenabled = model("claude-haiku-4-5", true, true);
        reenabled.source = MODEL_SOURCE_MANUAL.to_string();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![provider_key(2)]])
                .append_query_results([vec![model("claude-haiku-4-5", false, false)]])
                .append_query_results([vec![reenabled]])
                .into_connection(),
        );
        let encryption = Arc::new(
            temps_core::EncryptionService::new("01234567890123456789012345678901").unwrap(),
        );
        let keys = Arc::new(ProviderKeyService::new(db.clone(), encryption));
        let gateway = Arc::new(GatewayService::new(keys.clone()));
        let service = ProviderModelService::new(db, keys, gateway);

        let result = service
            .add_manual(2, "claude-haiku-4-5", None)
            .await
            .expect("re-adding a disabled model should re-enable it");
        assert!(result.is_enabled);
        assert!(result.is_available);
        // Marked manual so the next refresh() doesn't re-disable it if that
        // refresh's discovery response happens to omit this model again.
        assert_eq!(result.source, MODEL_SOURCE_MANUAL);
    }

    #[test]
    fn manual_display_name_is_trimmed_and_validated() {
        assert_eq!(
            validate_display_name("  Claude Haiku (fast)  ").unwrap(),
            "Claude Haiku (fast)"
        );
        assert!(matches!(
            validate_display_name("\n"),
            Err(AiGatewayError::Validation { .. })
        ));
        assert!(matches!(
            validate_display_name(&"x".repeat(256)),
            Err(AiGatewayError::Validation { .. })
        ));
    }

    #[tokio::test]
    async fn add_manual_rejects_already_enabled_duplicate() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![provider_key(2)]])
                .append_query_results([vec![model("claude-haiku-4-5", true, true)]])
                .into_connection(),
        );
        let encryption = Arc::new(
            temps_core::EncryptionService::new("01234567890123456789012345678901").unwrap(),
        );
        let keys = Arc::new(ProviderKeyService::new(db.clone(), encryption));
        let gateway = Arc::new(GatewayService::new(keys.clone()));
        let service = ProviderModelService::new(db, keys, gateway);

        assert!(matches!(
            service.add_manual(2, "claude-haiku-4-5", None).await,
            Err(AiGatewayError::Validation { .. })
        ));
    }

    fn insert_statements(db: DatabaseConnection) -> usize {
        db.into_transaction_log()
            .iter()
            .flat_map(|transaction| transaction.statements())
            .filter(|statement| statement.sql.starts_with("INSERT"))
            .count()
    }

    #[tokio::test]
    async fn bootstrap_seeding_skips_a_key_with_a_discovered_catalog() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![model("gpt-5-nano", true, true)]])
                .into_connection(),
        );
        let encryption = Arc::new(
            temps_core::EncryptionService::new("01234567890123456789012345678901").unwrap(),
        );
        let keys = Arc::new(ProviderKeyService::new(db.clone(), encryption));
        let gateway = Arc::new(GatewayService::new(keys.clone()));
        let service = ProviderModelService::new(db.clone(), keys, gateway);

        service
            .seed_bootstrap(&provider_key(7))
            .await
            .expect("skipping the seed is not an error");
        drop(service);
        let db = Arc::try_unwrap(db).expect("the test holds the only connection");
        assert_eq!(insert_statements(db), 0);
    }

    #[tokio::test]
    async fn bootstrap_seeding_fills_a_key_without_a_discovered_catalog() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<ai_provider_models::Model>::new()])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let encryption = Arc::new(
            temps_core::EncryptionService::new("01234567890123456789012345678901").unwrap(),
        );
        let keys = Arc::new(ProviderKeyService::new(db.clone(), encryption));
        let gateway = Arc::new(GatewayService::new(keys.clone()));
        let service = ProviderModelService::new(db.clone(), keys, gateway);

        service
            .seed_bootstrap(&provider_key(7))
            .await
            .expect("a key without a discovered catalog is seeded");
        drop(service);
        let db = Arc::try_unwrap(db).expect("the test holds the only connection");
        assert_eq!(insert_statements(db), 1);
    }

    #[tokio::test]
    async fn selectable_model_must_be_enabled_and_available() {
        let service = service_with_results([vec![model("gpt-5.6", true, true)], Vec::new()]);
        assert!(service.ensure_selectable(7, "gpt-5.6").await.is_ok());
        assert!(matches!(
            service.ensure_selectable(7, "disabled-model").await,
            Err(AiGatewayError::Validation { .. })
        ));
    }
}
