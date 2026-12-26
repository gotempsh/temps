// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The sign-in rules a new installation starts with.
//!
//! They are not the defaults of [`AppSettings`]: a default also reaches every
//! installation that exists, where it would sign people out and stop API keys
//! that work. They are stored once, with the first account, and are ordinary
//! settings from then on.

use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, DatabaseTransaction, EntityTrait,
    PaginatorTrait, QueryFilter, QuerySelect, TransactionTrait,
};
use temps_entities::{settings, users};

use super::second_factor_rule::administrator_has_mfa;
use crate::settings_guard::{store_settings_document, StoreSettingsError};
use crate::AppSettings;

/// The idle limit a new installation starts with: a working day.
pub const NEW_INSTALLATION_SESSION_IDLE_MINUTES: u32 = 8 * 60;

/// The account `temps setup` gives webhooks. It cannot sign in.
const SYSTEM_USER_ID: i32 = 0;

/// Store the rules of a new installation when `first_account`, just created in
/// `transaction`, is the only one there has ever been: an idle limit for
/// console sessions, and the second factor before sensitive actions, which
/// waits for the first administrator to have one. Returns whether it did.
///
/// Later than that, everything stays as it is stored. The rule waits because
/// it stops API keys from handing out access, and until somebody has a second
/// factor nobody could do that instead.
///
/// On an error the caller must not commit.
pub async fn store_new_installation_rules(
    transaction: &DatabaseTransaction,
    first_account: i32,
) -> Result<bool, StoreSettingsError> {
    let others = users::Entity::find()
        .filter(users::Column::Id.is_not_in([SYSTEM_USER_ID, first_account]))
        .count(transaction)
        .await?;
    if others > 0 {
        return Ok(false);
    }
    let stored = lock_settings(transaction).await?;
    let mut rules = current(stored.as_ref());
    rules
        .session_idle_minutes
        .get_or_insert(NEW_INSTALLATION_SESSION_IDLE_MINUTES);
    rules.second_factor_awaits_administrator = !rules.require_mfa_for_sensitive_actions;
    // The check of a plugin may leave a transaction that cannot commit, and the
    // account in `transaction` has to: it gets one inside.
    let attempt = transaction.begin().await?;
    match store(&attempt, stored, &rules).await {
        // The installation still needs its first administrator.
        Err(StoreSettingsError::Refused(refusal)) => {
            attempt.rollback().await?;
            tracing::warn!(
                user_id = first_account,
                %refusal,
                "The new installation starts without an idle limit and second factor rule"
            );
            Ok(false)
        }
        Err(error) => Err(error),
        Ok(()) => {
            attempt.commit().await?;
            Ok(true)
        }
    }
}

/// Turn `require_mfa_for_sensitive_actions` on where it waits for an
/// administrator with a second factor and there is one now. Returns whether it
/// did. Called when somebody sets one up or signs in with it, so a failure is
/// made up for by the next sign-in.
pub async fn turn_on_awaited_second_factor_rule(
    db: &DatabaseConnection,
) -> Result<bool, StoreSettingsError> {
    let awaited = |row: Option<&settings::Model>| current(row).second_factor_awaits_administrator;
    let row = settings::Entity::find_by_id(1).one(db).await?;
    if !awaited(row.as_ref()) {
        return Ok(false);
    }
    let transaction = db.begin().await?;
    let stored = lock_settings(&transaction).await?;
    if !awaited(stored.as_ref()) || !administrator_has_mfa(&transaction, None).await? {
        return Ok(false);
    }
    let mut rules = current(stored.as_ref());
    rules.require_mfa_for_sensitive_actions = true;
    rules.second_factor_awaits_administrator = false;
    store(&transaction, stored, &rules).await?;
    transaction.commit().await?;
    Ok(true)
}

async fn lock_settings<C: ConnectionTrait>(
    conn: &C,
) -> Result<Option<settings::Model>, sea_orm::DbErr> {
    settings::Entity::find_by_id(1)
        .lock_exclusive()
        .one(conn)
        .await
}

fn current(row: Option<&settings::Model>) -> AppSettings {
    row.map_or_else(AppSettings::default, |row| {
        AppSettings::from_json(row.data.clone())
    })
}

/// Store the three rules and leave everything else in the document alone, also
/// a section this release cannot read.
async fn store(
    transaction: &DatabaseTransaction,
    stored: Option<settings::Model>,
    rules: &AppSettings,
) -> Result<(), StoreSettingsError> {
    let mut document = match &stored {
        Some(row) if row.data.is_object() => row.data.clone(),
        _ => rules.to_json(),
    };
    document["session_idle_minutes"] = rules.session_idle_minutes.into();
    document["require_mfa_for_sensitive_actions"] = rules.require_mfa_for_sensitive_actions.into();
    document["second_factor_awaits_administrator"] =
        rules.second_factor_awaits_administrator.into();
    store_settings_document(transaction, stored, document).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::second_factor_rule::tests::{database, person};
    use temps_entities::types::RoleType;
    use temps_test_utils::TestDatabase;

    async fn first_account(db: &TestDatabase, id: i32) -> bool {
        let transaction = db.db.begin().await.unwrap();
        let stored = store_new_installation_rules(&transaction, id)
            .await
            .unwrap();
        transaction.commit().await.unwrap();
        stored
    }

    async fn stored(db: &TestDatabase) -> Option<serde_json::Value> {
        settings::Entity::find_by_id(1)
            .one(db.db.as_ref())
            .await
            .unwrap()
            .map(|row| row.data)
    }

    async fn rules(db: &TestDatabase) -> (Option<u32>, bool, bool) {
        let settings = AppSettings::from_json(stored(db).await.expect("stored settings"));
        (
            settings.session_idle_minutes,
            settings.require_mfa_for_sensitive_actions,
            settings.second_factor_awaits_administrator,
        )
    }

    fn config_service(db: &TestDatabase) -> crate::ConfigService {
        let config = crate::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgresql://test".to_string(),
            None,
            None,
        )
        .unwrap();
        crate::ConfigService::new(std::sync::Arc::new(config), db.db.clone())
    }

    async fn turn_on(db: &TestDatabase) -> bool {
        turn_on_awaited_second_factor_rule(db.db.as_ref())
            .await
            .unwrap()
    }

    /// The idle limit holds from the start; the second factor rule begins with
    /// the first administrator who has one, once.
    #[tokio::test]
    async fn a_new_installation_starts_with_the_rules() {
        let Some(db) = database().await else { return };
        assert!(!turn_on(&db).await, "nothing stored yet");
        let admin = person(&db, "admin", RoleType::Admin, false, false).await;
        assert!(first_account(&db, admin).await);
        let waiting = (Some(NEW_INSTALLATION_SESSION_IDLE_MINUTES), false, true);
        assert_eq!(rules(&db).await, waiting);

        person(&db, "user-with", RoleType::User, true, false).await;
        assert!(!turn_on(&db).await, "a user is no administrator");
        assert_eq!(rules(&db).await, waiting);

        person(&db, "admin-with", RoleType::Admin, true, false).await;
        assert!(turn_on(&db).await);
        let on = (Some(NEW_INSTALLATION_SESSION_IDLE_MINUTES), true, false);
        assert_eq!(rules(&db).await, on);

        // An administrator who turns it off again keeps it off.
        let transaction = db.db.begin().await.unwrap();
        let row = lock_settings(&transaction).await.unwrap();
        let mut off = current(row.as_ref());
        off.require_mfa_for_sensitive_actions = false;
        store(&transaction, row, &off).await.unwrap();
        transaction.commit().await.unwrap();
        assert!(!turn_on(&db).await);
        assert!(!rules(&db).await.1);
    }

    /// Somebody who keeps the rule off before it starts is not asked again, and
    /// no other save ends or restarts the wait.
    #[tokio::test]
    async fn the_wait_ends_with_a_save_that_says_so() {
        let Some(db) = database().await else { return };
        let service = config_service(&db);
        let admin = person(&db, "admin", RoleType::Admin, false, false).await;
        assert!(first_account(&db, admin).await);
        let read_before = service.get_settings_uncached().await.unwrap();
        service.update_settings(read_before.clone()).await.unwrap();
        assert!(rules(&db).await.2, "another setting was saved");

        let keep_off = AppSettings {
            second_factor_awaits_administrator: false,
            ..read_before.clone()
        };
        service.update_settings(keep_off).await.unwrap();
        assert!(!rules(&db).await.2);
        service.update_settings(read_before).await.unwrap();
        assert!(!rules(&db).await.2, "saved from an older read");
        person(&db, "admin-with", RoleType::Admin, true, false).await;
        assert!(!turn_on(&db).await);
        assert!(!rules(&db).await.1);
    }

    /// A save about something else, prepared before the rule started and stored
    /// after it, leaves it on. One that has seen it on can turn it off.
    #[tokio::test]
    async fn an_older_read_never_turns_the_started_rule_off() {
        let Some(db) = database().await else { return };
        let service = config_service(&db);
        let admin = person(&db, "admin", RoleType::Admin, false, false).await;
        assert!(first_account(&db, admin).await);
        let mut read_before = service.get_settings_uncached().await.unwrap();
        read_before.control_plane_resources.enforce_reservations = true;

        person(&db, "admin-with", RoleType::Admin, true, false).await;
        assert!(turn_on(&db).await);
        service.update_settings(read_before).await.unwrap();
        let on = (Some(NEW_INSTALLATION_SESSION_IDLE_MINUTES), true, false);
        assert_eq!(rules(&db).await, on);

        let mut off = service.get_settings_uncached().await.unwrap();
        assert!(off.control_plane_resources.enforce_reservations);
        off.require_mfa_for_sensitive_actions = false;
        service.update_settings(off).await.unwrap();
        assert!(!rules(&db).await.1);
    }

    /// An installation somebody uses already, also one whose accounts were all
    /// removed, keeps what it has.
    #[tokio::test]
    async fn an_existing_installation_is_not_changed() {
        let Some(db) = database().await else { return };
        person(&db, "removed", RoleType::Admin, true, true).await;
        let next = person(&db, "next", RoleType::Admin, true, false).await;
        assert!(!first_account(&db, next).await);
        assert_eq!(stored(&db).await, None);
        assert!(!turn_on(&db).await);
        assert_eq!(stored(&db).await, None);
    }

    /// Stricter rules stored before the first account, and what this release
    /// does not know, stay.
    #[tokio::test]
    async fn stored_choices_are_kept() {
        let Some(db) = database().await else { return };
        let transaction = db.db.begin().await.unwrap();
        store_settings_document(
            &transaction,
            None,
            serde_json::json!({
                "session_idle_minutes": 30,
                "require_mfa_for_sensitive_actions": true,
                "of_a_plugin": { "kept": 1 },
            }),
        )
        .await
        .unwrap();
        transaction.commit().await.unwrap();
        let admin = person(&db, "admin", RoleType::Admin, false, false).await;
        assert!(first_account(&db, admin).await);
        assert_eq!(rules(&db).await, (Some(30), true, false));
        assert_eq!(stored(&db).await.unwrap()["of_a_plugin"]["kept"], 1);
    }
}
