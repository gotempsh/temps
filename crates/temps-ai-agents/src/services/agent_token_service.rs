// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The Claude CLI token kept in the instance settings, encrypted.

use crate::error::AgentError;
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};
use std::sync::Arc;
use temps_core::EncryptionService;
use temps_entities::settings;

pub struct AgentTokenService {
    db: Arc<DatabaseConnection>,
    encryption_service: Arc<EncryptionService>,
}

impl AgentTokenService {
    pub fn new(db: Arc<DatabaseConnection>, encryption_service: Arc<EncryptionService>) -> Self {
        Self {
            db,
            encryption_service,
        }
    }

    /// Replace the token, leaving every other setting as it is.
    pub async fn save(&self, token: &str) -> Result<(), AgentError> {
        let encrypted = self
            .encryption_service
            .encrypt_string(token)
            .map_err(|error| AgentError::EncryptionError {
                message: format!("Failed to encrypt token: {error}"),
            })?;

        let mut data = settings::Entity::find_by_id(1)
            .one(self.db.as_ref())
            .await?
            .map(|record| record.data)
            .unwrap_or_else(|| serde_json::json!({}));
        if let Some(sandbox) = data.get_mut("agent_sandbox") {
            sandbox["api_key_encrypted"] = serde_json::Value::String(encrypted);
        } else {
            data["agent_sandbox"] = serde_json::json!({ "api_key_encrypted": encrypted });
        }

        settings::ActiveModel {
            id: Set(1),
            data: Set(data),
            ..Default::default()
        }
        .update(self.db.as_ref())
        .await?;
        Ok(())
    }
}
