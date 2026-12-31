// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Rules a plugin holds, and whether anything enforces them.
//!
//! A plugin can restrict what this server does. When it is no longer there,
//! after a change of the binary for example, nothing refuses anything, and
//! nothing would say so either. So a plugin leaves a note here for each rule
//! it has in force, and Temps compares the notes with what the plugins that
//! started enforce. The difference goes to the log at every start and to the
//! administrators in the console. It is a warning: nothing is refused.
//!
//! What a plugin does:
//!
//! 1. In `register_services`, [`EnforcedPluginRules::report`] each rule it
//!    enforces, whether or not one is set.
//! 2. [`note`] a rule in the transaction that turns it on, and [`forget`] it in
//!    the one that turns it off. When it starts it notes again what is on,
//!    because an administrator may have dismissed the note meanwhile.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};

use sea_orm::sea_query::OnConflict;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DatabaseConnection, EntityTrait, QueryOrder};
use temps_entities::plugin_rules::{ActiveModel, Column, Entity, Model};
use thiserror::Error;
use tracing::error;

const MAX_KEY: usize = 100;
const MAX_LABEL: usize = 200;

#[derive(Debug, Error)]
pub enum PluginRulesError {
    #[error(
        "Plugin rule key {key:?} is not usable: it takes 1 to {MAX_KEY} lowercase letters, \
         digits and hyphens"
    )]
    InvalidKey { key: String },
    #[error("The label of plugin rule {key} is not usable: it takes 1 to {MAX_LABEL} characters")]
    InvalidLabel { key: String },
    #[error("No plugin has noted a rule {key} on this server")]
    NotFound { key: String },
    #[error("Rule {key} is enforced on this server; turn it off where it was set")]
    Enforced { key: String },
    #[error("Failed to {operation} the rules plugins noted: {source}")]
    Database {
        operation: &'static str,
        #[source]
        source: sea_orm::DbErr,
    },
}

fn database(operation: &'static str) -> impl FnOnce(sea_orm::DbErr) -> PluginRulesError {
    move |source| PluginRulesError::Database { operation, source }
}

/// The rules the plugins of this process enforce. Registered before any
/// plugin outside Temps starts.
#[derive(Debug, Default)]
pub struct EnforcedPluginRules(Mutex<BTreeSet<String>>);

impl EnforcedPluginRules {
    /// Call it from `register_services`: once every plugin has registered,
    /// what nobody reported counts as not enforced.
    pub fn report(&self, key: impl Into<String>) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.into());
    }

    fn contains(&self, key: &str) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(key)
    }
}

/// Records that a rule is on. Doing it again only updates the label.
pub async fn note<C: ConnectionTrait>(
    conn: &C,
    key: &str,
    label: &str,
) -> Result<(), PluginRulesError> {
    let usable = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
    if key.is_empty() || key.len() > MAX_KEY || !key.chars().all(usable) {
        return Err(PluginRulesError::InvalidKey {
            key: key.to_string(),
        });
    }
    let label = label.trim();
    if label.is_empty() || label.chars().count() > MAX_LABEL {
        return Err(PluginRulesError::InvalidLabel {
            key: key.to_string(),
        });
    }
    Entity::insert(ActiveModel {
        key: Set(key.to_string()),
        label: Set(label.to_string()),
        created_at: Set(chrono::Utc::now()),
    })
    .on_conflict(
        OnConflict::column(Column::Key)
            .update_column(Column::Label)
            .to_owned(),
    )
    .exec_without_returning(conn)
    .await
    .map_err(database("add to"))?;
    Ok(())
}

/// Records that a rule is off. One that was never noted is fine.
pub async fn forget<C: ConnectionTrait>(conn: &C, key: &str) -> Result<(), PluginRulesError> {
    Entity::delete_by_id(key.to_string())
        .exec(conn)
        .await
        .map_err(database("remove from"))?;
    Ok(())
}

pub struct PluginRulesService {
    db: Arc<DatabaseConnection>,
    enforced: Arc<EnforcedPluginRules>,
}

impl PluginRulesService {
    pub fn new(db: Arc<DatabaseConnection>, enforced: Arc<EnforcedPluginRules>) -> Self {
        Self { db, enforced }
    }

    /// The rules that are on and that no plugin of this process enforces.
    /// One row per kind of rule, so there are only a few.
    pub async fn unenforced(&self) -> Result<Vec<Model>, PluginRulesError> {
        let mut noted = Entity::find()
            .order_by_asc(Column::Key)
            .all(self.db.as_ref())
            .await
            .map_err(database("read"))?;
        noted.retain(|rule| !self.enforced.contains(&rule.key));
        Ok(noted)
    }

    /// Drops the note about a rule nothing enforces. The plugin's own data is
    /// not touched: if it comes back, so does the rule.
    pub async fn dismiss(&self, key: &str) -> Result<Model, PluginRulesError> {
        if self.enforced.contains(key) {
            return Err(PluginRulesError::Enforced {
                key: key.to_string(),
            });
        }
        Entity::delete_by_id(key.to_string())
            .exec_with_returning(self.db.as_ref())
            .await
            .map_err(database("remove from"))?
            .pop()
            .ok_or_else(|| PluginRulesError::NotFound {
                key: key.to_string(),
            })
    }

    /// Says at startup what is not enforced. Never stops the start.
    pub async fn log_unenforced(&self) {
        match self.unenforced().await {
            Ok(rules) => {
                for rule in rules {
                    error!(
                        key = %rule.key,
                        label = %rule.label,
                        since = %rule.created_at,
                        "A rule is set on this server and nothing enforces it: the plugin that \
                         does is not running. Nothing is refused because of this rule"
                    );
                }
            }
            Err(error) => error!(
                %error,
                "Could not check whether every rule set on this server is enforced"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::TransactionTrait;
    use temps_test_utils::TestDatabase;

    async fn database() -> Option<TestDatabase> {
        match TestDatabase::with_migrations().await {
            Ok(database) => Some(database),
            Err(error) => {
                println!("No test database, skipping: {error}");
                None
            }
        }
    }

    fn service(database: &TestDatabase, enforced: &[&str]) -> PluginRulesService {
        let reported = EnforcedPluginRules::default();
        for key in enforced {
            reported.report(*key);
        }
        PluginRulesService::new(database.db.clone(), Arc::new(reported))
    }

    async fn keys(service: &PluginRulesService) -> Vec<String> {
        let rules = service.unenforced().await.expect("read");
        rules.into_iter().map(|rule| rule.key).collect()
    }

    #[tokio::test]
    async fn only_what_no_plugin_enforces_is_reported() {
        let Some(database) = database().await else {
            return;
        };
        let db = database.db.as_ref();
        let without_plugin = service(&database, &[]);
        assert!(keys(&without_plugin).await.is_empty());

        note(db, "allowed-regions", "Allowed regions")
            .await
            .expect("noted");
        note(db, "work-hours", "Deployments in work hours")
            .await
            .expect("noted");
        assert_eq!(
            keys(&without_plugin).await,
            ["allowed-regions", "work-hours"]
        );
        let with_one = service(&database, &["allowed-regions", "something-else"]);
        assert_eq!(keys(&with_one).await, ["work-hours"]);

        // Noting it at each start changes nothing but the label.
        let before = without_plugin.unenforced().await.expect("read");
        note(db, "allowed-regions", " Regions ")
            .await
            .expect("again");
        let after = without_plugin.unenforced().await.expect("read");
        assert_eq!(after[0].label, "Regions");
        assert_eq!(after[0].created_at, before[0].created_at);

        forget(db, "allowed-regions").await.expect("off");
        forget(db, "allowed-regions").await.expect("off twice");
        assert_eq!(keys(&without_plugin).await, ["work-hours"]);
    }

    #[tokio::test]
    async fn a_note_goes_with_the_transaction_that_sets_the_rule() {
        let Some(database) = database().await else {
            return;
        };
        let undone = database.db.begin().await.expect("begin");
        note(&undone, "work-hours", "Work hours")
            .await
            .expect("noted");
        undone.rollback().await.expect("rollback");
        assert!(keys(&service(&database, &[])).await.is_empty());
    }

    #[tokio::test]
    async fn only_a_note_nobody_enforces_can_be_dismissed() {
        let Some(database) = database().await else {
            return;
        };
        let db = database.db.as_ref();
        for key in ["work-hours", "allowed-regions"] {
            note(db, key, key).await.expect("noted");
        }
        let service = service(&database, &["allowed-regions"]);
        assert!(matches!(
            service.dismiss("allowed-regions").await,
            Err(PluginRulesError::Enforced { key }) if key == "allowed-regions"
        ));
        let dismissed = service.dismiss("work-hours").await.expect("dismissed");
        assert_eq!(dismissed.key, "work-hours");
        assert!(matches!(
            service.dismiss("work-hours").await,
            Err(PluginRulesError::NotFound { key }) if key == "work-hours"
        ));
        // The other rule's note is still there.
        let left = Entity::find().all(db).await.expect("read");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].key, "allowed-regions");
    }

    #[tokio::test]
    async fn unusable_notes_are_refused_before_the_database() {
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection();
        let long = "k".repeat(MAX_KEY + 1);
        for key in ["", "Work Hours", "a/b", long.as_str()] {
            assert!(
                matches!(
                    note(&db, key, "Label").await,
                    Err(PluginRulesError::InvalidKey { .. })
                ),
                "{key}"
            );
        }
        for label in ["", "   ", "l".repeat(MAX_LABEL + 1).as_str()] {
            assert!(matches!(
                note(&db, "work-hours", label).await,
                Err(PluginRulesError::InvalidLabel { .. })
            ));
        }
    }

    #[tokio::test]
    async fn a_database_that_does_not_answer_is_an_error_and_not_a_clean_bill() {
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("connection lost".to_string())])
            .into_connection();
        let service = PluginRulesService::new(Arc::new(db), Arc::default());
        let error = service.unenforced().await.expect_err("not read");
        assert!(error.to_string().contains("connection lost"), "{error}");
    }
}
