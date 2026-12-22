// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! State for security event notifications.
//!
//! - `security_notification_settings`: one optional row per security
//!   notification, keyed by the event's stable key. A notification without a
//!   row is on, so every existing instance gets all of them without a
//!   backfill and a notification added later is on from the start; a row
//!   exists only once an administrator changed it. A table keyed by event
//!   rather than one column per event, so adding an event needs no migration.
//! - `user_sign_in_networks`: the networks an administrator has signed in
//!   from, used to tell a sign-in from a new network. Bounded by the code
//!   that writes it (a fixed number of most recently seen networks per
//!   account); rows go with the account.
//!
//! Both tables are new and nothing existing is altered, so the previous
//! binary keeps working against this schema. `down` drops them: the settings
//! return to "everything on" and the next sign-in of each administrator is
//! reported as a new network once.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"
                CREATE TABLE IF NOT EXISTS security_notification_settings (
                    event_key text PRIMARY KEY,
                    enabled boolean NOT NULL DEFAULT true,
                    updated_by integer REFERENCES users(id) ON DELETE SET NULL,
                    created_at timestamptz NOT NULL DEFAULT now(),
                    updated_at timestamptz NOT NULL DEFAULT now()
                );
                CREATE TABLE IF NOT EXISTS user_sign_in_networks (
                    user_id integer NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                    network_key text NOT NULL,
                    first_seen_at timestamptz NOT NULL DEFAULT now(),
                    last_seen_at timestamptz NOT NULL DEFAULT now(),
                    PRIMARY KEY (user_id, network_key)
                );
                "#,
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"
                DROP TABLE IF EXISTS user_sign_in_networks;
                DROP TABLE IF EXISTS security_notification_settings;
                "#,
            )
            .await?;
        Ok(())
    }
}
