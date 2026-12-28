// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The check that a secret is stored only together with the key that opens it.
//!
//! A server has the data keys in memory. When the database below it is restored
//! to a time before those keys, everything it saves afterwards is sealed with
//! keys that are stored nowhere, and is lost with the next restart. Only the
//! database itself can say so in the transaction that stores the value, for every
//! writer and every server.
//!
//! `sealed_value_has_its_key` is a trigger function: `temps_config` puts it on
//! every table with sealed values when the server starts, also on those of a
//! program outside core, with the columns and what a sealed value looks like in
//! each (`temps_config::data_keys::guard`). It
//!
//! - looks at values that are new in the row only, so a row with a value nobody
//!   can open can still be edited;
//! - asks for the key and for a wrapped form of it, without which no start can open
//!   it, and keeps both locked until the transaction ends, so neither can go in
//!   between;
//! - reads the row as JSON, so a column can be dropped or changed later without
//!   the trigger standing in the way;
//! - passes over a value that its row says is not sealed (`column|flag`): people
//!   store texts of their own, and one can look like a sealed value;
//! - lets PostgreSQL's own tools pass: they put a backup back table by table, the
//!   keys perhaps after the values.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const FUNCTION: &str = r#"
CREATE OR REPLACE FUNCTION sealed_value_has_its_key() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    new_row jsonb;
    old_row jsonb;
    stored text;
    before text;
    sealed text[];
    guarded text;
    flag text;
BEGIN
    IF current_setting('application_name') IN ('psql', 'pg_restore') THEN
        RETURN NEW;
    END IF;
    new_row := to_jsonb(NEW);
    FOR i IN 0 .. TG_NARGS - 1 BY 2 LOOP
        guarded := split_part(TG_ARGV[i], '|', 1);
        flag := split_part(TG_ARGV[i], '|', 2);
        CONTINUE WHEN flag <> '' AND new_row ->> flag = 'false';
        stored := new_row ->> guarded;
        CONTINUE WHEN stored IS NULL OR strpos(stored, 'tk1:') = 0;
        before := NULL;
        IF TG_OP = 'UPDATE' THEN
            old_row := COALESCE(old_row, to_jsonb(OLD));
            before := old_row ->> guarded;
            CONTINUE WHEN before = stored;
        END IF;
        FOR sealed IN SELECT regexp_matches(stored, TG_ARGV[i + 1], 'g') LOOP
            CONTINUE WHEN strpos(before, sealed[1]) > 0;
            PERFORM 1 FROM encryption_data_keys k
                JOIN encryption_data_key_wraps w ON w.data_key_id = k.id
                WHERE k.id = sealed[2] LIMIT 1 FOR KEY SHARE;
            IF NOT FOUND THEN
                RAISE EXCEPTION USING
                    ERRCODE = 'TK001',
                    MESSAGE = format('nothing was saved: data key %s, which encrypts the new '
                        'value of %s.%s, or its wrapped form is not in this database',
                        sealed[2], TG_TABLE_NAME, guarded),
                    HINT = 'The log of Temps says what helps.';
            END IF;
        END LOOP;
    END LOOP;
    RETURN NEW;
END $$;
"#;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(FUNCTION).await?;
        Ok(())
    }

    /// The triggers go with the function.
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP FUNCTION IF EXISTS sealed_value_has_its_key() CASCADE")
            .await?;
        Ok(())
    }
}
