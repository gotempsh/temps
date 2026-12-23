// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a hostname claim reads of the settings, and how a change of the
//! console's hostname waits for claims of it.

use sea_orm::{ConnectionTrait, DbErr, EntityTrait};
use temps_entities::settings;

use super::ConfigService;
use crate::AppSettings;

impl ConfigService {
    /// The settings as committed, read on the caller's connection: for a writer
    /// that holds the hostname-claim lock and must see a console or ingress
    /// hostname saved while it waited. The settings cache could predate it.
    pub async fn settings_on<C: ConnectionTrait>(conn: &C) -> Result<AppSettings, DbErr> {
        Ok(settings::Entity::find_by_id(1)
            .one(conn)
            .await?
            .map(|row| AppSettings::from_json(row.data))
            .unwrap_or_default())
    }
}

/// Serialize a change of the console's hostname with claims of the new name, so
/// a claim either commits first or sees it reserved. Only the new name is
/// locked: a save that leaves it alone waits for nothing.
pub(super) async fn lock_new_console_hostname<C: ConnectionTrait>(
    conn: &C,
    stored: &AppSettings,
    saved: &AppSettings,
) -> Result<(), DbErr> {
    match saved.console_hostname() {
        Some(host) if stored.console_hostname().as_deref() != Some(host.as_str()) => {
            temps_entities::status_page_domains::lock_hostname_claim(conn, &host).await
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};

    fn with_console(url: Option<&str>) -> AppSettings {
        AppSettings {
            external_url: url.map(str::to_string),
            ..AppSettings::default()
        }
    }

    async fn locked(stored: Option<&str>, saved: Option<&str>) -> bool {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 0,
            }])
            .into_connection();
        lock_new_console_hostname(&db, &with_console(stored), &with_console(saved))
            .await
            .expect("lock");
        db.into_transaction_log()
            .iter()
            .flat_map(|transaction| transaction.statements())
            .any(|statement| statement.to_string().contains("hostname-claim:"))
    }

    #[tokio::test]
    async fn only_a_new_console_hostname_is_locked() {
        let (old, new) = ("https://old.example.com", "https://new.example.com");
        assert!(locked(None, Some(new)).await);
        assert!(locked(Some(old), Some(new)).await);
        assert!(!locked(Some(old), Some(old)).await);
        assert!(!locked(Some(old), Some("https://OLD.example.com/")).await);
        assert!(!locked(Some(old), None).await);
        assert!(!locked(None, None).await);
    }
}
