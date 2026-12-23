// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which security notifications are sent, and to whom.
//!
//! Every notification in `temps_core::security_events::SECURITY_EVENT_RULES`
//! is on unless a `security_notification_settings` row says otherwise, so a
//! notification added later is on from the start. The other way round for the
//! destinations ([`super::destinations`]): none receives them until an
//! administrator approves it here.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, DbErr,
    EntityTrait, QueryFilter, Set, Statement, TransactionTrait,
};
use std::future::Future;
use std::pin::Pin;
use temps_core::audit::AuditError;
use temps_core::security_events::{security_event_rule, SecurityEventRule, SECURITY_EVENT_RULES};
use temps_entities::{
    notification_providers, security_notification_destinations, security_notification_settings,
};

use tracing::{debug, warn};

use super::destinations::{self, SecurityDestinationId};
use super::error::SecurityNotificationSettingsError;

/// The lock every settings change holds for its whole transaction, and the
/// stamp that dates a change after its commit takes too.
const SETTINGS_LOCK_SQL: &str =
    "SELECT pg_advisory_xact_lock(hashtextextended('security-notification-settings', 0))";

/// The same lock, taken only if it is free: a reader that dates a change on
/// the way never waits behind a save.
const SETTINGS_TRY_LOCK_SQL: &str =
    "SELECT pg_try_advisory_xact_lock(hashtextextended('security-notification-settings', 0)) AS locked";

/// Longest a reader spends dating changes on the way (it never waits for the
/// lock, only for a connection and its statements).
const READER_STAMP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Whether dating waits for the settings lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockWait {
    /// A save dating its own change right after its commit.
    Wait,
    /// A reader: the event check or the settings list. A save holding the
    /// lock dates its change itself after its commit.
    SkipIfBusy,
}

/// The `updated_at` a change writes inside its transaction: "changed, not
/// yet dated". Nobody sees it before the commit, so a reader that finds it
/// knows the change is committed but not when, and counts every event as
/// recorded before it: one recorded while the old setting was in force is
/// never dropped, however long the transaction took. A stamp replaces it with
/// a time after the commit (see [`SecurityNotificationSettingsService::stamp_pending`]).
fn pending_change_at() -> DateTime<Utc> {
    // 9999-12-31T23:59:59Z, which Postgres stores exactly.
    DateTime::from_timestamp(253_402_300_799, 0).unwrap_or(DateTime::<Utc>::MAX_UTC)
}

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

/// A requested change to who receives security notifications.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecurityDestinationChange {
    /// The destination's key; see [`SecurityDestinationId`].
    pub key: String,
    pub approved: bool,
}

/// What an update changed. A request that restates the stored value changes
/// nothing and appears in no list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecurityNotificationUpdate {
    pub turned_on: Vec<&'static str>,
    pub turned_off: Vec<&'static str>,
    /// Destinations that now receive security notifications, described for a
    /// person: `On-call (slack, provider:3)`.
    pub destinations_approved: Vec<String>,
    /// Destinations that no longer do, described the same way.
    pub destinations_removed: Vec<String>,
}

impl std::fmt::Display for SecurityNotificationUpdate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "turning on {:?}, off {:?}, approving {:?}, removing {:?}",
            self.turned_on, self.turned_off, self.destinations_approved, self.destinations_removed
        )
    }
}

impl SecurityNotificationUpdate {
    pub fn is_empty(&self) -> bool {
        !self.changes_notifications()
            && self.destinations_approved.is_empty()
            && self.destinations_removed.is_empty()
    }

    fn changes_notifications(&self) -> bool {
        !(self.turned_on.is_empty() && self.turned_off.is_empty())
    }
}

/// A request that passed [`SecurityNotificationSettingsService::validate`].
#[derive(Debug)]
pub struct RequestedChanges {
    notifications: Vec<(&'static SecurityEventRule, bool)>,
    destinations: Vec<(SecurityDestinationId, bool)>,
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
        let pending = pending_change_at();
        let read_at = Utc::now();
        if stored.values().any(|row| row.updated_at == pending) {
            self.date_pending_on_the_way().await;
        }
        Ok(SECURITY_EVENT_RULES
            .iter()
            .map(|rule| {
                let row = stored.get(rule.key);
                SecurityNotificationSetting {
                    rule,
                    enabled: effective(rule, row.map(|row| row.enabled)),
                    // A change not dated yet was committed before this read.
                    updated_at: row.map(|row| {
                        if row.updated_at == pending {
                            read_at
                        } else {
                            row.updated_at
                        }
                    }),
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
            // Committed but not dated yet (its stamp is running or failed):
            // the event may predate the commit, so it is notified, and the
            // change is dated now so later events are judged by it.
            Some(row) if row.updated_at == pending_change_at() => {
                self.date_pending_on_the_way().await;
                true
            }
            Some(row) => effective(rule, Some(row.enabled)) || row.updated_at > recorded_at,
            None => effective(rule, None),
        })
    }

    /// Check a request without reading anything: refuses an empty one, an
    /// unknown key, a key listed twice and turning off a notification that
    /// cannot be. [`Self::update`] checks the same, and that each destination
    /// exists; a caller may check first to avoid any work for a request that
    /// will be refused.
    pub fn validate(
        changes: &[SecurityNotificationChange],
        destination_changes: &[SecurityDestinationChange],
    ) -> Result<RequestedChanges, SecurityNotificationSettingsError> {
        if changes.is_empty() && destination_changes.is_empty() {
            return Err(SecurityNotificationSettingsError::NoChanges);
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
        let mut seen = HashSet::new();
        let mut requested_destinations = Vec::with_capacity(destination_changes.len());
        for change in destination_changes {
            let id: SecurityDestinationId = change.key.parse().map_err(|_| {
                SecurityNotificationSettingsError::UnknownDestination {
                    key: change.key.clone(),
                }
            })?;
            if !seen.insert(id) {
                return Err(SecurityNotificationSettingsError::DuplicateDestination {
                    key: change.key.clone(),
                });
            }
            requested_destinations.push((id, change.approved));
        }
        Ok(RequestedChanges {
            notifications: requested,
            destinations: requested_destinations,
        })
    }

    /// Turn the named notifications on or off and approve or remove the named
    /// destinations, all or none, and record the change with `record` before
    /// anyone can see it.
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
        destination_changes: &[SecurityDestinationChange],
        updated_by: Option<i32>,
        record: R,
    ) -> Result<(SecurityNotificationUpdate, Option<T>), SecurityNotificationSettingsError>
    where
        R: for<'t> FnOnce(
            SecurityNotificationUpdate,
            &'t DatabaseTransaction,
        ) -> RecordFuture<'t, T>,
    {
        let requested = Self::validate(changes, destination_changes)?;

        let txn = self
            .db
            .begin()
            .await
            .map_err(SecurityNotificationSettingsError::database(
                "begin updating",
            ))?;
        txn.execute(Statement::from_string(
            DatabaseBackend::Postgres,
            SETTINGS_LOCK_SQL,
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
        let pending = pending_change_at();
        let mut update = SecurityNotificationUpdate::default();
        for (rule, enabled) in requested.notifications {
            if effective(rule, stored.get(rule.key).copied()) == enabled {
                continue;
            }
            security_notification_settings::Entity::insert(
                security_notification_settings::ActiveModel {
                    event_key: Set(rule.key.to_string()),
                    enabled: Set(enabled),
                    updated_by: Set(updated_by),
                    created_at: Set(now),
                    updated_at: Set(pending),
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
        if !requested.destinations.is_empty() {
            Self::change_destinations(&txn, &requested.destinations, updated_by, &mut update)
                .await?;
        }
        let recorded = if update.is_empty() {
            None
        } else {
            match record(update.clone(), &txn).await {
                Ok(recorded) => Some(recorded),
                // Dropping the transaction rolls the change back.
                Err(source) => {
                    return Err(SecurityNotificationSettingsError::NotRecorded {
                        change: Box::new(update),
                        source,
                    })
                }
            }
        };
        txn.commit()
            .await
            .map_err(SecurityNotificationSettingsError::database("commit"))?;
        if update.changes_notifications() {
            if let Err(error) = self.stamp_pending(LockWait::Wait).await {
                warn!(
                    event_keys = ?update.turned_on.iter().chain(&update.turned_off).collect::<Vec<_>>(),
                    error = %error,
                    "could not record when a security notification change took effect; events keep being notified until the next save, settings read or event check does"
                );
            }
        }
        Ok((update, recorded))
    }

    /// Approve or remove the `requested` destinations and add what changed to
    /// `update`. A provider that does not exist is refused.
    async fn change_destinations(
        txn: &DatabaseTransaction,
        requested: &[(SecurityDestinationId, bool)],
        approved_by: Option<i32>,
        update: &mut SecurityNotificationUpdate,
    ) -> Result<(), SecurityNotificationSettingsError> {
        let provider_ids: Vec<i32> = requested
            .iter()
            .filter_map(|(id, _)| id.provider_id())
            .collect();
        let providers: HashMap<i32, notification_providers::Model> = if provider_ids.is_empty() {
            HashMap::new()
        } else {
            notification_providers::Entity::find()
                .filter(notification_providers::Column::Id.is_in(provider_ids))
                .all(txn)
                .await
                .map_err(SecurityNotificationSettingsError::database(
                    "load the destinations of",
                ))?
                .into_iter()
                .map(|provider| (provider.id, provider))
                .collect()
        };
        let approvals = destinations::approvals(txn).await.map_err(
            SecurityNotificationSettingsError::database("load the approved destinations of"),
        )?;
        for (id, approved) in requested {
            let description = match id {
                SecurityDestinationId::TempsCloud => "Temps Cloud".to_string(),
                SecurityDestinationId::Provider(provider_id) => {
                    let provider = providers.get(provider_id).ok_or_else(|| {
                        SecurityNotificationSettingsError::UnknownDestination {
                            key: id.to_string(),
                        }
                    })?;
                    format!("{} ({}, {id})", provider.name, provider.provider_type)
                }
            };
            if approvals.contains(id) == *approved {
                continue;
            }
            if *approved {
                security_notification_destinations::Entity::insert(
                    security_notification_destinations::ActiveModel {
                        provider_id: Set(id.provider_id()),
                        approved_by: Set(approved_by),
                        approved_at: Set(Utc::now()),
                        ..Default::default()
                    },
                )
                .exec(txn)
                .await
                .map_err(SecurityNotificationSettingsError::database(
                    "approve a destination of",
                ))?;
                update.destinations_approved.push(description);
            } else {
                let column = security_notification_destinations::Column::ProviderId;
                security_notification_destinations::Entity::delete_many()
                    .filter(match id.provider_id() {
                        Some(provider_id) => column.eq(provider_id),
                        None => column.is_null(),
                    })
                    .exec(txn)
                    .await
                    .map_err(SecurityNotificationSettingsError::database(
                        "remove a destination of",
                    ))?;
                update.destinations_removed.push(description);
            }
        }
        Ok(())
    }

    /// Date every committed change still marked [`pending_change_at`] with
    /// the time now. Holds the lock a change holds for its whole transaction,
    /// so none is in flight: every marked row is committed, and the time read
    /// after taking the lock is after each of those commits. An event recorded
    /// before a change therefore stays notified, and one recorded after the
    /// stamp is judged by it. Measured on the same clock as an event's
    /// `recorded_at`. With [`LockWait::SkipIfBusy`] it dates nothing and
    /// returns `None` when a save holds the lock.
    async fn stamp_pending(&self, wait: LockWait) -> Result<Option<u64>, DbErr> {
        let txn = self.db.begin().await?;
        match wait {
            LockWait::Wait => {
                txn.execute(Statement::from_string(
                    DatabaseBackend::Postgres,
                    SETTINGS_LOCK_SQL,
                ))
                .await?;
            }
            LockWait::SkipIfBusy => {
                let locked = txn
                    .query_one(Statement::from_string(
                        DatabaseBackend::Postgres,
                        SETTINGS_TRY_LOCK_SQL,
                    ))
                    .await?
                    .map(|row| row.try_get::<bool>("", "locked"))
                    .transpose()?
                    .unwrap_or(false);
                if !locked {
                    txn.rollback().await?;
                    return Ok(None);
                }
            }
        }
        let committed = Utc::now();
        let stamped = security_notification_settings::Entity::update_many()
            .col_expr(
                security_notification_settings::Column::UpdatedAt,
                Expr::value(committed),
            )
            .filter(security_notification_settings::Column::UpdatedAt.eq(pending_change_at()))
            .exec(&txn)
            .await?
            .rows_affected;
        txn.commit().await?;
        Ok(Some(stamped))
    }

    /// Date pending changes on the way through a read, best effort and
    /// without waiting: skipped while a save holds the lock (that save dates
    /// its change after its commit) and given up after
    /// [`READER_STAMP_TIMEOUT`]. The caller has already decided what the
    /// pending change means for it, so a skip or failure only leaves the
    /// change for the next save, read or check; until it is dated, events
    /// keep being notified rather than dropped.
    async fn date_pending_on_the_way(&self) {
        match tokio::time::timeout(READER_STAMP_TIMEOUT, self.stamp_pending(LockWait::SkipIfBusy))
            .await
        {
            Ok(Ok(Some(_))) => {}
            Ok(Ok(None)) => debug!(
                "a security notification save holds the settings lock; it dates its change itself"
            ),
            Ok(Err(error)) => warn!(
                error = %error,
                "could not record when a security notification change took effect; events keep being notified until it is"
            ),
            Err(_) => warn!(
                timeout_secs = READER_STAMP_TIMEOUT.as_secs(),
                "dating a security notification change timed out; events keep being notified until it is"
            ),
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

        let error = service
            .update(&[], &[], Some(1), recorded)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            SecurityNotificationSettingsError::NoChanges
        ));

        let error = service
            .update(&[change("not_an_event", false)], &[], Some(1), recorded)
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
                &[],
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
                &[],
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

    /// Lock, read the stored rows (none), store one change, then lock and
    /// stamp it after the commit (and one spare result, for a record that
    /// writes).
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
            .append_exec_results([written.clone(), written.clone(), written.clone(), written])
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
                &[],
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
                SecurityNotificationSettingsError::NotRecorded { change, .. }
                    if change.turned_off == vec!["administrator_granted"]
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
                &[],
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
        // Then, in a transaction of its own under the settings lock, the
        // change is dated with the time after its commit.
        let stamp = &sql[commit + 1..];
        assert_eq!(stamp.len(), 4, "{sql:?}");
        assert_eq!(stamp[0], "BEGIN", "{sql:?}");
        assert!(stamp[1].contains("pg_advisory_xact_lock"), "{sql:?}");
        assert!(
            stamp[2].starts_with(r#"UPDATE "security_notification_settings" SET "updated_at""#)
                && stamp[2].contains(r#"WHERE "security_notification_settings"."updated_at" = "#),
            "{sql:?}"
        );
        assert_eq!(stamp[3], "COMMIT", "{sql:?}");
    }

    /// The `updated_at` the save wrote, read from the log.
    fn written_updated_at(log: Vec<sea_orm::Transaction>) -> DateTime<Utc> {
        let insert = log
            .into_iter()
            .flat_map(|transaction| transaction.statements().to_vec())
            .find(|statement| {
                statement
                    .sql
                    .starts_with(r#"INSERT INTO "security_notification_settings""#)
            })
            .expect("the change was stored");
        // created_at, then updated_at.
        insert
            .values
            .expect("the insert is bound")
            .0
            .into_iter()
            .rev()
            .find_map(|value| {
                <DateTime<Utc> as sea_orm::sea_query::ValueType>::try_from(value).ok()
            })
            .expect("the insert writes updated_at")
    }

    /// However long the save's transaction takes, and even when dating the
    /// change after its commit fails, an event recorded before the commit
    /// is still notified: the change is "committed, not dated", never a time
    /// an event in the transaction window could fall after.
    #[tokio::test]
    async fn a_turned_off_notification_whose_stamp_failed_still_notifies_earlier_events() {
        let rule = security_event_rule("administrator_granted").unwrap();
        let started = Utc::now();
        // The stamp after the commit cannot take its lock.
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 0,
                }])
                .append_query_results([Vec::<security_notification_settings::Model>::new()])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .append_exec_errors([DbErr::Custom("connection lost".to_string())])
                .into_connection(),
        );
        let service = SecurityNotificationSettingsService::new(db.clone());
        let (update, _) = service
            .update(&[change(rule.key, false)], &[], Some(1), recorded)
            .await
            .expect("a failed stamp does not fail the committed change");
        assert_eq!(update.turned_off, vec![rule.key]);
        drop(service);
        let stored = written_updated_at(Arc::try_unwrap(db).unwrap().into_transaction_log());

        // A worker reads the row as the save left it. The event was recorded
        // an hour into a slow transaction, before its commit.
        let service = mock_service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![stored_row(rule.key, false, stored)]]),
        );
        assert!(service
            .notifies_event_recorded_at(rule, started + chrono::Duration::hours(1))
            .await
            .unwrap());
    }

    /// The answer to the settings lock a reader tries.
    fn lock_free(free: bool) -> Vec<std::collections::BTreeMap<&'static str, sea_orm::Value>> {
        vec![std::collections::BTreeMap::from([(
            "locked",
            sea_orm::Value::Bool(Some(free)),
        )])]
    }

    /// A reader that finds a change not dated yet dates it, under the
    /// settings lock, so the events after it are judged by that time.
    #[tokio::test]
    async fn a_change_not_dated_yet_is_dated_by_the_next_check() {
        let rule = security_event_rule("administrator_granted").unwrap();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![stored_row(rule.key, false, pending_change_at())]])
                .append_query_results([lock_free(true)])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let service = SecurityNotificationSettingsService::new(db.clone());
        assert!(service
            .notifies_event_recorded_at(rule, Utc::now())
            .await
            .unwrap());
        drop(service);
        let sql = statements(Arc::try_unwrap(db).unwrap().into_transaction_log());
        let lock = sql
            .iter()
            .position(|sql| sql.contains("pg_try_advisory_xact_lock"))
            .unwrap_or_else(|| panic!("the stamp did not take the lock: {sql:?}"));
        let stamp = sql
            .iter()
            .position(|sql| sql.starts_with(r#"UPDATE "security_notification_settings""#))
            .unwrap_or_else(|| panic!("the change was not dated: {sql:?}"));
        assert!(lock < stamp, "{sql:?}");
    }

    /// An event check never waits behind a save holding the settings lock:
    /// it notifies the event and leaves the dating to that save, so a stalled
    /// save cannot use up the worker's delivery deadline.
    #[tokio::test]
    async fn a_check_does_not_wait_for_a_busy_settings_lock() {
        let rule = security_event_rule("administrator_granted").unwrap();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![stored_row(rule.key, false, pending_change_at())]])
                .append_query_results([lock_free(false)])
                .into_connection(),
        );
        let service = SecurityNotificationSettingsService::new(db.clone());
        assert!(service
            .notifies_event_recorded_at(rule, Utc::now())
            .await
            .unwrap());
        drop(service);
        let sql = statements(Arc::try_unwrap(db).unwrap().into_transaction_log());
        assert!(
            !sql.iter().any(|sql| sql.contains("pg_advisory_xact_lock")),
            "a check must not wait for the lock: {sql:?}"
        );
        assert!(
            !sql.iter().any(|sql| sql.starts_with("UPDATE")),
            "nothing is dated without the lock: {sql:?}"
        );
    }

    /// The settings list shows a change not dated yet as made by the time of
    /// the read, never as the far-future mark.
    #[tokio::test]
    async fn the_list_never_shows_the_not_dated_mark() {
        let service =
            mock_service(
                MockDatabase::new(DatabaseBackend::Postgres).append_query_results([vec![
                    stored_row("administrator_granted", false, pending_change_at()),
                ]]),
            );
        let listed = service.list().await.unwrap();
        let changed = listed
            .iter()
            .find(|setting| setting.rule.key == "administrator_granted")
            .unwrap()
            .updated_at
            .unwrap();
        assert!(changed <= Utc::now(), "{changed}");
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
                &[],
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
            .update(
                &[change("administrator_granted", true)],
                &[],
                None,
                recorded,
            )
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
                &[],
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
        // The change is dated after its commit, not left "not dated yet".
        let stamped = security_notification_settings::Entity::find_by_id("administrator_granted")
            .one(test.connection())
            .await
            .unwrap()
            .unwrap()
            .updated_at;
        assert!(stamped <= Utc::now(), "{stamped} was not dated");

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
            .update(
                &[change("administrator_granted", true)],
                &[],
                None,
                recorded,
            )
            .await
            .unwrap();
        assert_eq!(back_on.turned_on, vec!["administrator_granted"]);
        assert!(service.is_enabled(granted).await.unwrap());
        drop(service);
        test.cleanup().await;
    }

    fn destination(key: &str, approved: bool) -> SecurityDestinationChange {
        SecurityDestinationChange {
            key: key.to_string(),
            approved,
        }
    }

    #[test]
    fn a_destination_that_is_no_key_or_is_listed_twice_is_refused() {
        let validate = |changes: &[SecurityDestinationChange]| {
            SecurityNotificationSettingsService::validate(&[], changes).map(|_| ())
        };
        assert!(validate(&[
            destination("provider:3", true),
            destination("temps_cloud", false)
        ])
        .is_ok());
        assert!(matches!(
            validate(&[destination("3", true)]),
            Err(SecurityNotificationSettingsError::UnknownDestination { key }) if key == "3"
        ));
        assert!(matches!(
            validate(&[destination("provider:3", true), destination("provider:3", false)]),
            Err(SecurityNotificationSettingsError::DuplicateDestination { key }) if key == "provider:3"
        ));
    }

    /// Approving is what makes a provider receive security notifications: a
    /// neighbour is left alone, saying it again changes nothing, and one
    /// that does not exist refuses the whole request.
    #[tokio::test]
    async fn only_the_named_destinations_are_approved_and_removed() {
        use sea_orm::ActiveModelTrait;
        let Some(mut test) = test_db().await else {
            return;
        };
        let db = test.connection_arc();
        let mut ids = Vec::new();
        for name in ["On-call", "Neighbour"] {
            let now = Utc::now();
            ids.push(
                notification_providers::ActiveModel {
                    name: Set(name.to_string()),
                    provider_type: Set("slack".to_string()),
                    config: Set("test-config".to_string()),
                    enabled: Set(true),
                    created_at: Set(now),
                    updated_at: Set(now),
                    ..Default::default()
                }
                .insert(db.as_ref())
                .await
                .unwrap()
                .id,
            );
        }
        let service = SecurityNotificationSettingsService::new(db.clone());
        let [first, second] = [ids[0], ids[1]].map(|id| format!("provider:{id}"));

        let both = [
            destination(&first, true),
            destination(&second, true),
            destination("temps_cloud", true),
        ];
        let (update, _) = service.update(&[], &both, None, recorded).await.unwrap();
        assert_eq!(
            update.destinations_approved,
            vec![
                format!("On-call (slack, {first})"),
                format!("Neighbour (slack, {second})"),
                "Temps Cloud".to_string(),
            ]
        );
        let (again, nothing_recorded) = service.update(&[], &both, None, recorded).await.unwrap();
        assert!(again.is_empty() && nothing_recorded.is_none());

        let (update, _) = service
            .update(&[], &[destination(&first, false)], None, recorded)
            .await
            .unwrap();
        assert_eq!(
            update.destinations_removed,
            vec![format!("On-call (slack, {first})")]
        );
        let approved = destinations::approved(db.as_ref()).await.unwrap();
        assert_eq!(
            approved.providers.iter().map(|p| p.id).collect::<Vec<_>>(),
            vec![ids[1]]
        );
        assert!(approved.temps_cloud);

        let error = service
            .update(
                &[],
                &[
                    destination(&first, true),
                    destination("provider:999999", true),
                ],
                None,
                recorded,
            )
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            SecurityNotificationSettingsError::UnknownDestination { key } if key == "provider:999999"
        ));
        assert!(!destinations::is_approved(db.as_ref(), ids[0])
            .await
            .unwrap());

        // Deleting a provider takes its approval, and only its own, with it.
        notification_providers::Entity::delete_by_id(ids[1])
            .exec(db.as_ref())
            .await
            .unwrap();
        assert_eq!(
            destinations::approvals(db.as_ref()).await.unwrap(),
            HashSet::from([SecurityDestinationId::TempsCloud])
        );
        drop(service);
        test.cleanup().await;
    }

    /// On a real database: while a save holds the settings lock, an event
    /// check on a change not dated yet answers at once and leaves it marked;
    /// once the lock is free, the next check dates it.
    #[tokio::test]
    async fn a_held_settings_lock_does_not_hold_up_an_event_check() {
        let Some(mut test) = test_db().await else {
            return;
        };
        let service = SecurityNotificationSettingsService::new(test.connection_arc());
        let rule = security_event_rule("administrator_granted").unwrap();
        security_notification_settings::Entity::insert(
            security_notification_settings::ActiveModel {
                event_key: Set(rule.key.to_string()),
                enabled: Set(false),
                updated_by: Set(None),
                created_at: Set(Utc::now()),
                updated_at: Set(pending_change_at()),
            },
        )
        .exec(test.connection())
        .await
        .unwrap();
        let stored_at = |test: &TestDatabase| {
            let db = test.connection_arc();
            async move {
                security_notification_settings::Entity::find_by_id(rule.key)
                    .one(db.as_ref())
                    .await
                    .unwrap()
                    .unwrap()
                    .updated_at
            }
        };

        let save = test.connection().begin().await.unwrap();
        save.execute(Statement::from_string(
            DatabaseBackend::Postgres,
            SETTINGS_LOCK_SQL,
        ))
        .await
        .unwrap();
        let answer = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            service.notifies_event_recorded_at(rule, Utc::now()),
        )
        .await
        .expect("the check does not wait for the save's lock")
        .unwrap();
        assert!(answer);
        assert_eq!(stored_at(&test).await, pending_change_at());

        save.rollback().await.unwrap();
        assert!(service
            .notifies_event_recorded_at(rule, Utc::now())
            .await
            .unwrap());
        let dated = stored_at(&test).await;
        assert!(dated <= Utc::now(), "{dated} was not dated");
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
                &[],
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
