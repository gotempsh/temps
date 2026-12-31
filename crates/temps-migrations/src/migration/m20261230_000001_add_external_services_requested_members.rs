// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Keep which members a cluster was asked for until it has member rows.
//!
//! A cluster's `service_members` rows are written once its members have names
//! and ports. A creation or a Retry can fail before that, for example while a
//! worker does not answer, and then nothing said which nodes were asked for: a
//! Retry without a list of members fell back to the default layout, on the
//! control plane. Rows in `service_members` cannot hold such a request, because
//! everything that reads them takes them for members that exist.
//!
//! `requested_members` is a JSON list of `{ "role", "node_id" }`. It is written
//! with the creation or the Retry and cleared in the transaction that writes the
//! rows. NULL, which every existing service gets, means that the rows say what
//! was asked for. No backfill is needed.
//!
//! An older binary ignores the column. `down` refuses while a cluster without
//! member rows has a request: that is the only copy, and its next Retry would build
//! the default layout instead. With rows, they say it, and nothing is lost.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE external_services \
                 ADD COLUMN IF NOT EXISTS requested_members jsonb NULL",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(DOWN).await?;
        Ok(())
    }
}

const DOWN: &str = r#"
DO $$
DECLARE
    clusters text;
BEGIN
    IF EXISTS (
        SELECT 1 FROM information_schema.columns
        WHERE table_schema = current_schema()
          AND table_name = 'external_services' AND column_name = 'requested_members'
    ) THEN
        LOCK TABLE external_services IN ACCESS EXCLUSIVE MODE;
        SELECT string_agg(s.id::text, ', ' ORDER BY s.id) INTO clusters
        FROM external_services s
        WHERE s.requested_members IS NOT NULL
          AND NOT EXISTS (SELECT 1 FROM service_members m WHERE m.service_id = s.id);
        IF clusters IS NOT NULL THEN
            RAISE EXCEPTION 'Cannot drop external_services.requested_members while clusters that have no members yet keep the ones they were asked for there (service IDs: %): they would be lost, and a retry would build the default layout. Retry those clusters until they have members, or delete them, before downgrading', clusters;
        END IF;
        ALTER TABLE external_services DROP COLUMN IF EXISTS requested_members;
    END IF;
END $$;
"#;
