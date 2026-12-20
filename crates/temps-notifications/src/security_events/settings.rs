// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which security notifications are sent.
//!
//! Every notification in `temps_core::security_events::SECURITY_EVENT_RULES`
//! is on unless a `security_notification_settings` row says otherwise, so a
//! notification added later is on from the start.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, SubsecRound, Utc};
use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction,
    EntityTrait, QueryFilter, Set, Statement, TransactionTrait,
};
use std::future::Future;
use std::pin::Pin;
use temps_core::audit::AuditError;
use temps_core::security_events::{security_event_rule, SecurityEventRule, SECURITY_EVENT_RULES};
use temps_entities::security_notification_settings;

use tracing::warn;

use super::error::SecurityNotificationSettingsError;

/// How far ahead of the change a row's provisional `updated_at` is written.
/// The commit follows the last write by far less than this, so until the
/// time after the commit replaces it, every event recorded while the old
/// setting was still in force counts as recorded before the change.
const PROVISIONAL_CHANGE_LEAD_SECS: i64 = 5;

/// One security notification and whether it is sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecurityNotificationSetting {
    pub rule: &'static SecurityEventRule,
    pub enabled: bool,
    /// When an administrator last changed it; `None` when never.
    pub updated_at: Option<DateTime<Utc>>,
}

/// A requested change to one notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecurityNotificationChange {
    pub key: String,
    pub enabled: bool,
}

/// What an update changed. A request that restates the stored value changes
/// nothing and appears in neither list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecurityNotificationUpdate {
    pub turned_on: Vec<&'static str>,
    pub turned_off: Vec<&'static str>,
}

impl SecurityNotificationUpdate {
    pub fn is_empty(&self) -> bool {
        self.turned_on.is_empty() && self.turned_off.is_empty()
    }
}

pub struct SecurityNotificationSettingsService {
    db: Arc<DatabaseConnection>,
}

impl SecurityNotificationSettingsService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    /// Every security notification, in catalog order, with its setting.
    pub async fn list(
        &self,
    ) -> Result<Vec<SecurityNotificationSetting>, SecurityNotificationSettingsError> {
        let stored: HashMap<String, security_notification_settings::Model> =
            security_notification_settings::Entity::find()
                .all(self.db.as_ref())
                .await
                .map_err(SecurityNotificationSettingsError::database("load"))?
                .into_iter()
                .map(|row| (row.event_key.clone(), row))
                .collect();
        Ok(SECURITY_EVENT_RULES
            .iter()
            .map(|rule| {
                let row = stored.get(rule.key);
                SecurityNotificationSetting {
                    rule,
                    enabled: effective(rule, row.map(|row| row.enabled)),
                    updated_at: row.map(|row| row.updated_at),
                }
            })
            .collect())
    }

    /// Whether the notification of `rule` is sent.
    pub async fn is_enabled(
        &self,
        rule: &'static SecurityEventRule,
    ) -> Result<bool, SecurityNotificationSettingsError> {
        if !rule.can_be_turned_off {
            return Ok(true);
        }
        let stored = security_notification_settings::Entity::find_by_id(rule.key)
            .one(self.db.as_ref())
            .await
            .map_err(SecurityNotificationSettingsError::database("load"))?;
        Ok(effective(rule, stored.map(|row| row.enabled)))
    }

    /// Whether an event of `rule` recorded at `recorded_at` is notified.
    ///
    /// Unlike [`Self::is_enabled`], an event recorded before the notification
    /// was last changed is still notified when it is now off: the worker may
    /// reach an event after an administrator turned its notification off,
    /// and that switch must not silence what happened while it was on. A
    /// notification turned off, on and off again after the event is treated
    /// the same way, erring towards telling the administrators. A change
    /// counts from just after its commit (see [`Self::update`]), so an event
    /// recorded while it was being saved was recorded before it.
    pub async fn notifies_event_recorded_at(
        &self,
        rule: &'static SecurityEventRule,
        recorded_at: DateTime<Utc>,
    ) -> Result<bool, SecurityNotificationSettingsError> {
        if !rule.can_be_turned_off {
            return Ok(true);
        }
        let stored = security_notification_settings::Entity::find_by_id(rule.key)
            .one(self.db.as_ref())
            .await
            .map_err(SecurityNotificationSettingsError::database("load"))?;
        Ok(match stored {
            Some(row) => effective(rule, Some(row.enabled)) || row.updated_at > recorded_at,
            None => effective(rule, None),
        })
    }

    /// Check a request without reading anything: refuses an empty one, an
    /// unknown key, a key listed twice and turning off a notification that
    /// cannot be. [`Self::update`] checks the same; a caller may check first
    /// to avoid any work for a request that will be refused.
    pub fn validate(
        changes: &[SecurityNotificationChange],
    ) -> Result<Vec<(&'static SecurityEventRule, bool)>, SecurityNotificationSettingsError> {
        if changes.is_empty() {
            return Err(SecurityNotificationSettingsError::NoEvents);
        }
        let mut seen = HashSet::new();
        let mut requested = Vec::with_capacity(changes.len());
        for change in changes {
            let rule = security_event_rule(&change.key).ok_or_else(|| {
                SecurityNotificationSettingsError::UnknownEvent {
                    key: change.key.clone(),
                }
            })?;
            if !seen.insert(rule.key) {
                return Err(SecurityNotificationSettingsError::DuplicateEvent {
                    key: change.key.clone(),
                });
            }
            if !change.enabled && !rule.can_be_turned_off {
                return Err(SecurityNotificationSettingsError::CannotBeTurnedOff {
                    key: change.key.clone(),
                });
            }
            requested.push((rule, change.enabled));
        }
        Ok(requested)
    }

    /// Turn the named notifications on or off, all or none, and record the
    /// change with `record` before anyone can see it.
    ///
    /// Refuses an unknown key, a key listed twice and turning off a
    /// notification that cannot be. What actually changed is read and written
    /// in one transaction; `record` receives it with that transaction (and is
    /// not called when nothing changed), writes its record through it, and
    /// the transaction commits only if it succeeds. The change and its record
    /// are therefore committed together or not at all, using one connection,
    /// and what `record` returned is handed back only once both are durable,
    /// for the caller to announce. Updates are serialized, so each reads the
    /// one committed before it.
    pub async fn update<R, T>(
        &self,
        changes: &[SecurityNotificationChange],
        updated_by: Option<i32>,
        record: R,
    ) -> Result<(SecurityNotificationUpdate, Option<T>), SecurityNotificationSettingsError>
    where
        R: for<'t> FnOnce(
            SecurityNotificationUpdate,
            &'t DatabaseTransaction,
        ) -> RecordFuture<'t, T>,
    {
        let requested = Self::validate(changes)?;

        let txn = self
            .db
            .begin()
            .await
            .map_err(SecurityNotificationSettingsError::database(
                "begin updating",
            ))?;
        txn.execute(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT pg_advisory_xact_lock(hashtextextended('security-notification-settings', 0))",
        ))
        .await
        .map_err(SecurityNotificationSettingsError::database("lock"))?;
        let stored: HashMap<String, bool> = security_notification_settings::Entity::find()
            .all(&txn)
            .await
            .map_err(SecurityNotificationSettingsError::database("load"))?
            .into_iter()
            .map(|row| (row.event_key, row.enabled))
            .collect();

        let now = Utc::now();
        // Stored to the microsecond, as Postgres keeps it, so the stamp
        // after the commit can find the rows by it.
        let provisional =
            (now + chrono::Duration::seconds(PROVISIONAL_CHANGE_LEAD_SECS)).trunc_subsecs(6);
        let mut update = SecurityNotificationUpdate::default();
        for (rule, enabled) in requested {
            if effective(rule, stored.get(rule.key).copied()) == enabled {
                continue;
            }
            security_notification_settings::Entity::insert(
                security_notification_settings::ActiveModel {
                    event_key: Set(rule.key.to_string()),
                    enabled: Set(enabled),
                    updated_by: Set(updated_by),
                    created_at: Set(now),
                    updated_at: Set(provisional),
                },
            )
            .on_conflict(
                OnConflict::column(security_notification_settings::Column::EventKey)
                    .update_columns([
                        security_notification_settings::Column::Enabled,
                        security_notification_settings::Column::UpdatedBy,
                        security_notification_settings::Column::UpdatedAt,
                    ])
                    .to_owned(),
            )
            .exec(&txn)
            .await
            .map_err(SecurityNotificationSettingsError::database("store"))?;
            if enabled {
                update.turned_on.push(rule.key);
            } else {
                update.turned_off.push(rule.key);
            }
        }
        let recorded = if update.is_empty() {
            None
        } else {
            match record(update.clone(), &txn).await {
                Ok(recorded) => Some(recorded),
                // Dropping the transaction rolls the change back.
                Err(source) => {
                    return Err(SecurityNotificationSettingsError::NotRecorded {
                        turned_on: update.turned_on,
                        turned_off: update.turned_off,
                        source,
                    })
                }
            }
        };
        txn.commit()
            .await
            .map_err(SecurityNotificationSettingsError::database("commit"))?;
        self.stamp_committed(&update, provisional).await;
        Ok((update, recorded))
    }

    /// Replace the provisional `updated_at` of the rows `update` changed
    /// with the time now, after the commit: from then on an event recorded
    /// after the change is judged by when the change took effect. Measured
    /// on the same clock as an event's `recorded_at`. A row another change
    /// has written since keeps that change's time. When this fails the rows
    /// keep the provisional time, which only notifies events recorded up to
    /// a few seconds after the change: logged, not an error.
    async fn stamp_committed(
        &self,
        update: &SecurityNotificationUpdate,
        provisional: DateTime<Utc>,
    ) {
        let changed: Vec<&str> = update
            .turned_on
            .iter()
            .chain(&update.turned_off)
            .copied()
            .collect();
        if changed.is_empty() {
            return;
        }
        let committed = Utc::now();
        if let Err(error) = security_notification_settings::Entity::update_many()
            .col_expr(
                security_notification_settings::Column::UpdatedAt,
                Expr::value(committed),
            )
            .filter(security_notification_settings::Column::EventKey.is_in(changed.clone()))
            .filter(security_notification_settings::Column::UpdatedAt.eq(provisional))
            .exec(self.db.as_ref())
            .await
        {
            warn!(
                event_keys = ?changed,
                error = %error,
                "could not record when a security notification change took effect; it counts from a few seconds later"
            );
        }
    }
}

/// What a settings change's record step returns: it borrows the settings
/// transaction it writes through.
pub type RecordFuture<'t, T> = Pin<Box<dyn Future<Output = Result<T, AuditError>> + Send + 't>>;

/// The setting in effect: on without a row, and always on for a notification
/// that cannot be turned off, whatever a row says.
fn effective(rule: &SecurityEventRule, stored: Option<bool>) -> bool {
    !rule.can_be_turned_off || stored.unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, DbErr, MockDatabase};
    use temps_core::security_events::NOTIFICATION_SETTINGS_RULE_KEY;
    use temps_test_utils::TestDatabase;

    fn change(key: &str, enabled: bool) -> SecurityNotificationChange {
        SecurityNotificationChange {
            key: key.to_string(),
            enabled,
        }
    }

    /// A record that always succeeds.
    fn recorded(_: SecurityNotificationUpdate, _: &DatabaseTransaction) -> RecordFuture<'_, ()> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn mock_service(db: MockDatabase) -> SecurityNotificationSettingsService {
        SecurityNotificationSettingsService::new(Arc::new(db.into_connection()))
    }

    #[tokio::test]
    async fn invalid_requests_are_refused_before_anything_is_read() {
        // No query results are prepared: reaching the database would fail.
        let service = mock_service(MockDatabase::new(DatabaseBackend::Postgres));

        let error = service.update(&[], Some(1), recorded).await.unwrap_err();
        assert!(matches!(error, SecurityNotificationSettingsError::NoEvents));

        let error = service
            .update(&[change("not_an_event", false)], Some(1), recorded)
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "'not_an_event' is not a security notification"
        );

        let error = service
            .update(
                &[
                    change("administrator_granted", false),
                    change("administrator_granted", true),
                ],
                Some(1),
                recorded,
            )
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            SecurityNotificationSettingsError::DuplicateEvent { key } if key == "administrator_granted"
        ));

        let error = service
            .update(
                &[change(NOTIFICATION_SETTINGS_RULE_KEY, false)],
                Some(1),
                recorded,
            )
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            SecurityNotificationSettingsError::CannotBeTurnedOff { key }
                if key == NOTIFICATION_SETTINGS_RULE_KEY
        ));
    }

    #[tokio::test]
    async fn a_database_error_names_the_operation() {
        let service = mock_service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([DbErr::Custom("store unavailable".to_string())]),
        );

        let error = service.list().await.unwrap_err();

        assert_eq!(
            error.to_string(),
            "Failed to load security notification settings: Custom Error: store unavailable"
        );
    }

    #[tokio::test]
    async fn the_always_on_notification_ignores_a_stored_row_and_needs_no_query() {
        let service = mock_service(MockDatabase::new(DatabaseBackend::Postgres));
        let rule = security_event_rule(NOTIFICATION_SETTINGS_RULE_KEY).unwrap();

        assert!(service.is_enabled(rule).await.unwrap());
        assert!(effective(rule, Some(false)));
    }

    fn stored_row(
        event_key: &str,
        enabled: bool,
        updated_at: DateTime<Utc>,
    ) -> security_notification_settings::Model {
        security_notification_settings::Model {
            event_key: event_key.to_string(),
            enabled,
            updated_by: Some(1),
            created_at: updated_at,
            updated_at,
        }
    }

    #[tokio::test]
    async fn an_event_recorded_before_its_notification_was_turned_off_is_still_notified() {
        let turned_off_at = Utc::now();
        let rule = security_event_rule("administrator_granted").unwrap();
        let service = mock_service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![stored_row(rule.key, false, turned_off_at)]])
                .append_query_results([vec![stored_row(rule.key, false, turned_off_at)]])
                .append_query_results([Vec::<security_notification_settings::Model>::new()]),
        );

        let before = turned_off_at - chrono::Duration::seconds(5);
        let after = turned_off_at + chrono::Duration::seconds(5);
        assert!(service
            .notifies_event_recorded_at(rule, before)
            .await
            .unwrap());
        assert!(!service
            .notifies_event_recorded_at(rule, after)
            .await
            .unwrap());
        // Never changed: on.
        assert!(service
            .notifies_event_recorded_at(rule, after)
            .await
            .unwrap());
    }

    /// Lock, read the stored rows (none), store one change, then stamp it
    /// after the commit (and one spare result, for a record that writes).
    fn one_change_db() -> MockDatabase {
        let written = sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        };
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 0,
            }])
            .append_query_results([Vec::<security_notification_settings::Model>::new()])
            .append_exec_results([written.clone(), written.clone(), written])
    }

    fn statements(log: Vec<sea_orm::Transaction>) -> Vec<String> {
        log.into_iter()
            .flat_map(|transaction| transaction.statements().to_vec())
            .map(|statement| statement.sql)
            .collect()
    }

    #[tokio::test]
    async fn a_change_whose_record_fails_is_rolled_back_not_committed() {
        let db = Arc::new(one_change_db().into_connection());
        let service = SecurityNotificationSettingsService::new(db.clone());

        let error = service
            .update(
                &[change("administrator_granted", false)],
                Some(1),
                |_, _| {
                    Box::pin(std::future::ready(Err::<(), _>(AuditError::write(
                        "SECURITY_NOTIFICATION_SETTINGS_UPDATED",
                        "audit store unavailable",
                    ))))
                },
            )
            .await
            .unwrap_err();

        assert!(
            matches!(
                &error,
                SecurityNotificationSettingsError::NotRecorded { turned_off, .. }
                    if turned_off == &vec!["administrator_granted"]
            ),
            "{error}"
        );
        drop(service);
        let sql = statements(Arc::try_unwrap(db).unwrap().into_transaction_log());
        assert!(
            sql.iter().any(|sql| sql.contains("pg_advisory_xact_lock")),
            "{sql:?}"
        );
        assert!(!sql.iter().any(|sql| sql == "COMMIT"), "{sql:?}");
    }

    #[tokio::test]
    async fn a_recorded_change_is_committed_after_its_record() {
        let db = Arc::new(one_change_db().into_connection());
        let service = SecurityNotificationSettingsService::new(db.clone());
        let seen = std::sync::Mutex::new(None);

        let (update, recorded) = service
            .update(
                &[change("administrator_granted", false)],
                Some(1),
                |update, _| {
                    *seen.lock().unwrap() = Some(update);
                    Box::pin(std::future::ready(Ok("the stored record")))
                },
            )
            .await
            .unwrap();

        assert_eq!(update.turned_off, vec!["administrator_granted"]);
        assert_eq!(seen.lock().unwrap().as_ref(), Some(&update));
        assert_eq!(recorded, Some("the stored record"));
        drop(service);
        let sql = statements(Arc::try_unwrap(db).unwrap().into_transaction_log());
        let commit = sql.iter().position(|sql| sql == "COMMIT").unwrap();
        // Then, outside the transaction, the change is stamped with the time
        // after its commit.
        let stamp = &sql[commit + 1..];
        assert_eq!(stamp.len(), 1, "{sql:?}");
        assert!(
            stamp[0].starts_with(r#"UPDATE "security_notification_settings" SET "updated_at""#),
            "{sql:?}"
        );
    }

    /// The record is written through the settings transaction, inside it and
    /// before it commits: one connection, and nothing durable on its own.
    #[tokio::test]
    async fn the_record_is_written_through_the_settings_transaction() {
        let db = Arc::new(one_change_db().into_connection());
        let service = SecurityNotificationSettingsService::new(db.clone());

        service
            .update(
                &[change("administrator_granted", false)],
                Some(1),
                |_, txn| {
                    Box::pin(async move {
                        txn.execute(Statement::from_string(
                            DatabaseBackend::Postgres,
                            "INSERT INTO audit_logs DEFAULT VALUES",
                        ))
                        .await
                        .map_err(|source| AuditError::write("TEST", source))?;
                        Ok(())
                    })
                },
            )
            .await
            .unwrap();

        drop(service);
        let log = Arc::try_unwrap(db).unwrap().into_transaction_log();
        // The settings transaction, then the stamp after its commit.
        assert_eq!(log.len(), 2, "{log:?}");
        let sql = statements(log.into_iter().take(1).collect());
        let record = sql
            .iter()
            .position(|sql| sql.starts_with("INSERT INTO audit_logs"))
            .unwrap_or_else(|| panic!("the record was not written: {sql:?}"));
        let commit = sql.iter().position(|sql| sql == "COMMIT").unwrap();
        assert!(record < commit, "{sql:?}");
    }

    async fn test_db() -> Option<TestDatabase> {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping security notification settings test: database unavailable");
            return None;
        }
        Some(TestDatabase::with_migrations().await.unwrap())
    }

    #[tokio::test]
    async fn everything_is_on_until_changed_and_updates_report_only_real_changes() {
        let Some(mut test) = test_db().await else {
            return;
        };
        let service = SecurityNotificationSettingsService::new(test.connection_arc());

        let initial = service.list().await.unwrap();
        assert_eq!(initial.len(), SECURITY_EVENT_RULES.len());
        assert!(initial
            .iter()
            .all(|setting| setting.enabled && setting.updated_at.is_none()));

        // Turning on what is already on changes nothing.
        let (unchanged, nothing_recorded) = service
            .update(&[change("administrator_granted", true)], None, recorded)
            .await
            .unwrap();
        assert!(nothing_recorded.is_none());
        assert!(unchanged.is_empty());

        let (update, _) = service
            .update(
                &[
                    change("administrator_granted", false),
                    change("worker_node_enrolled", false),
                    change("single_sign_on_changed", true),
                ],
                None,
                recorded,
            )
            .await
            .unwrap();
        assert_eq!(
            update.turned_off,
            vec!["administrator_granted", "worker_node_enrolled"]
        );
        assert!(update.turned_on.is_empty());
        // The change counts from after its commit, not from the provisional
        // time written ahead of it.
        let stamped = security_notification_settings::Entity::find_by_id("administrator_granted")
            .one(test.connection())
            .await
            .unwrap()
            .unwrap()
            .updated_at;
        assert!(stamped <= Utc::now(), "{stamped} is still provisional");

        let granted = security_event_rule("administrator_granted").unwrap();
        let sign_on = security_event_rule("single_sign_on_changed").unwrap();
        assert!(!service.is_enabled(granted).await.unwrap());
        assert!(service.is_enabled(sign_on).await.unwrap());
        let listed = service.list().await.unwrap();
        let off: Vec<_> = listed
            .iter()
            .filter(|setting| !setting.enabled)
            .map(|setting| setting.rule.key)
            .collect();
        assert_eq!(off, vec!["administrator_granted", "worker_node_enrolled"]);
        assert!(listed
            .iter()
            .find(|setting| setting.rule.key == "administrator_granted")
            .unwrap()
            .updated_at
            .is_some());

        let (back_on, _) = service
            .update(&[change("administrator_granted", true)], None, recorded)
            .await
            .unwrap();
        assert_eq!(back_on.turned_on, vec!["administrator_granted"]);
        assert!(service.is_enabled(granted).await.unwrap());
        drop(service);
        test.cleanup().await;
    }

    /// An invalid entry refuses the whole request: the valid one before it
    /// is not stored.
    #[tokio::test]
    async fn a_refused_request_stores_nothing() {
        let Some(mut test) = test_db().await else {
            return;
        };
        let service = SecurityNotificationSettingsService::new(test.connection_arc());

        assert!(service
            .update(
                &[
                    change("administrator_granted", false),
                    change(NOTIFICATION_SETTINGS_RULE_KEY, false),
                ],
                None,
                recorded
            )
            .await
            .is_err());

        assert!(service
            .list()
            .await
            .unwrap()
            .iter()
            .all(|setting| setting.enabled));
        drop(service);
        test.cleanup().await;
    }
}
