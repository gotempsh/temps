// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A settings guard for the tests of commands that store settings.

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, DatabaseConnection, DatabaseTransaction, EntityTrait, Set};
use temps_config::settings_guard::{
    install_settings_write_guard, SettingsWrite, SettingsWriteDecision, SettingsWriteGuard,
};
use temps_entities::settings;

const MARK: &str = "test_refuse";

/// Refuses every change to settings carrying [`MARK`], so that the process-wide
/// guard does not reach the tests running next to this one.
struct RefusesMarkedSettings;

#[async_trait::async_trait]
impl SettingsWriteGuard for RefusesMarkedSettings {
    async fn check(
        &self,
        _transaction: &DatabaseTransaction,
        write: SettingsWrite<'_>,
    ) -> Result<SettingsWriteDecision, Box<dyn std::error::Error + Send + Sync>> {
        Ok(match write.stored {
            Some(stored) if stored.get(MARK).is_some() => SettingsWriteDecision::Refuse {
                reason: "Not on this instance.".to_string(),
            },
            _ => SettingsWriteDecision::Allow,
        })
    }

    fn uses_transaction(&self) -> bool {
        false
    }
}

pub(crate) fn refuse_marked_settings() {
    install_settings_write_guard(Arc::new(RefusesMarkedSettings));
}

/// `data`, marked so that every change to it is refused.
pub(crate) fn marked(mut data: serde_json::Value) -> serde_json::Value {
    data[MARK] = serde_json::json!(true);
    data
}

/// Mark the stored settings, and return them.
pub(crate) async fn mark(db: &DatabaseConnection) -> serde_json::Value {
    let row = settings::Entity::find_by_id(1)
        .one(db)
        .await
        .expect("read the settings row")
        .expect("a settings row");
    let data = marked(row.data.clone());
    let mut row: settings::ActiveModel = row.into();
    row.data = Set(data.clone());
    row.update(db).await.expect("mark the settings");
    data
}
