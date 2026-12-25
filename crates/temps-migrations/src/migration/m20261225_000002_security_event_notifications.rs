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
//! - `security_notification_destinations`: the destinations an administrator
//!   approved to receive security notifications, one row each: a notification
//!   provider, or Temps Cloud (`provider_id` null). Starts empty, so an
//!   upgrade never sends who did what from where to a channel that was set up
//!   for something else; the row goes with its provider.
//! - `user_sign_in_networks`: the networks an administrator has signed in
//!   from, used to tell a sign-in from a new network. Bounded by the code
//!   that writes it (a fixed number of most recently seen networks per
//!   account); deleting the account, which only marks it, deletes them too.
//!
//! The tables are new and nothing existing is altered, so the previous binary
//! keeps working against this schema. `down` refuses while an administrator's
//! choices are stored (a changed setting or an approved destination), which
//! dropping the tables would lose. The remembered networks are not a choice:
//! without them the next sign-in of each administrator is reported as a new
//! network once.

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
                CREATE TABLE IF NOT EXISTS security_notification_destinations (
                    id serial PRIMARY KEY,
                    provider_id integer REFERENCES notification_providers(id) ON DELETE CASCADE,
                    approved_by integer REFERENCES users(id) ON DELETE SET NULL,
                    approved_at timestamptz NOT NULL DEFAULT now()
                );
                CREATE UNIQUE INDEX IF NOT EXISTS security_notification_destinations_destination
                    ON security_notification_destinations (COALESCE(provider_id, 0));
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
                DO $$ DECLARE settings bigint := 0; destinations bigint := 0;
                BEGIN
                    IF to_regclass('security_notification_settings') IS NOT NULL THEN
                        LOCK TABLE security_notification_settings IN ACCESS EXCLUSIVE MODE;
                        SELECT count(*) INTO settings FROM security_notification_settings;
                    END IF;
                    IF to_regclass('security_notification_destinations') IS NOT NULL THEN
                        LOCK TABLE security_notification_destinations IN ACCESS EXCLUSIVE MODE;
                        SELECT count(*) INTO destinations FROM security_notification_destinations;
                    END IF;
                    IF settings + destinations > 0 THEN
                        RAISE EXCEPTION 'Cannot downgrade security notifications: % changed settings and % approved destinations would be lost; delete those rows to accept that, then downgrade', settings, destinations;
                    END IF;
                END $$;
                DROP TABLE IF EXISTS user_sign_in_networks;
                DROP TABLE IF EXISTS security_notification_destinations;
                DROP TABLE IF EXISTS security_notification_settings;
                "#,
            )
            .await?;
        Ok(())
    }
}
