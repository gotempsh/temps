// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Lets the server store an environment variable's value in another encrypted
//! form without that counting as a change of the value.
//!
//! `env_vars` has two triggers that react to a new `value` or `is_encrypted`:
//! one records `value_changed` in the variable's history and forgets that
//! credential detection already ran, the other clears the results of the
//! variable's credential checks and makes them due now. Both are right for an
//! edit. Encrypting a row that was stored as plain text rewrites the same two
//! columns while the variable keeps its value, and the row alone does not tell
//! the two apart: editing such a row also flips `is_encrypted`.
//!
//! The writer therefore says so, with the transaction-local setting
//! `temps.env_var_reencryption = 'on'`. The functions skip their work only
//! when it is set **and** no other column of the row changed. Every edit sets
//! `updated_at`, so an edit is recorded even inside such a transaction. The
//! setting ends with the transaction; without it nothing behaves differently.
//!
//! No row is touched here: a migration does not have the encryption key. The
//! server encrypts the rows after it starts. `down` restores the functions as
//! `m20260921_000001_http_checks` and `m20260921_000002_env_check_history`
//! shipped them; rows encrypted meanwhile stay encrypted, which every release
//! that has `env_vars.is_encrypted` reads.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const MARKED_FUNCTIONS: &str = r#"
CREATE OR REPLACE FUNCTION reschedule_http_checks_after_env_change() RETURNS TRIGGER AS $$
BEGIN
    IF current_setting('temps.env_var_reencryption', true) = 'on' THEN
        IF to_jsonb(OLD) - 'value' - 'is_encrypted' = to_jsonb(NEW) - 'value' - 'is_encrypted' THEN
            RETURN NEW;
        END IF;
    END IF;
    UPDATE http_checks SET next_check_at=NOW(),last_result=NULL,last_checked_at=NULL,
        lease_until=NULL,lease_token=NULL,consecutive_unknowns=0
    WHERE env_var_id=NEW.id;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE OR REPLACE FUNCTION record_env_var_history() RETURNS TRIGGER AS $$
BEGIN
 IF TG_OP='INSERT' THEN
  INSERT INTO env_var_history(project_id,env_var_id,kind) VALUES(NEW.project_id,NEW.id,'created');
 ELSE
  IF current_setting('temps.env_var_reencryption', true) = 'on' THEN
   IF to_jsonb(OLD) - 'value' - 'is_encrypted' = to_jsonb(NEW) - 'value' - 'is_encrypted' THEN
    RETURN NEW;
   END IF;
  END IF;
  IF OLD.value IS DISTINCT FROM NEW.value OR OLD.is_encrypted IS DISTINCT FROM NEW.is_encrypted THEN
   INSERT INTO env_var_history(project_id,env_var_id,kind) VALUES(NEW.project_id,NEW.id,'value_changed');
  END IF;
  IF OLD.key IS DISTINCT FROM NEW.key OR OLD.is_secret IS DISTINCT FROM NEW.is_secret OR OLD.include_in_preview IS DISTINCT FROM NEW.include_in_preview THEN
   INSERT INTO env_var_history(project_id,env_var_id,kind,details) VALUES(NEW.project_id,NEW.id,'settings_changed',jsonb_build_object('key',NEW.key,'is_secret',NEW.is_secret,'include_in_preview',NEW.include_in_preview));
  END IF;
  DELETE FROM env_check_detection WHERE env_var_id=NEW.id;
  IF OLD.key IS DISTINCT FROM NEW.key THEN
   UPDATE http_checks SET lease_token=NULL,lease_until=NULL,last_result=NULL,last_checked_at=NULL,next_check_at=NOW() WHERE env_var_id=NEW.id;
  END IF;
 END IF;
 RETURN NEW;
END; $$ LANGUAGE plpgsql;
"#;

/// The bodies as shipped before this migration.
const ORIGINAL_FUNCTIONS: &str = r#"
CREATE OR REPLACE FUNCTION reschedule_http_checks_after_env_change() RETURNS TRIGGER AS $$
BEGIN
    UPDATE http_checks SET next_check_at=NOW(),last_result=NULL,last_checked_at=NULL,
        lease_until=NULL,lease_token=NULL,consecutive_unknowns=0
    WHERE env_var_id=NEW.id;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE OR REPLACE FUNCTION record_env_var_history() RETURNS TRIGGER AS $$
BEGIN
 IF TG_OP='INSERT' THEN
  INSERT INTO env_var_history(project_id,env_var_id,kind) VALUES(NEW.project_id,NEW.id,'created');
 ELSE
  IF OLD.value IS DISTINCT FROM NEW.value OR OLD.is_encrypted IS DISTINCT FROM NEW.is_encrypted THEN
   INSERT INTO env_var_history(project_id,env_var_id,kind) VALUES(NEW.project_id,NEW.id,'value_changed');
  END IF;
  IF OLD.key IS DISTINCT FROM NEW.key OR OLD.is_secret IS DISTINCT FROM NEW.is_secret OR OLD.include_in_preview IS DISTINCT FROM NEW.include_in_preview THEN
   INSERT INTO env_var_history(project_id,env_var_id,kind,details) VALUES(NEW.project_id,NEW.id,'settings_changed',jsonb_build_object('key',NEW.key,'is_secret',NEW.is_secret,'include_in_preview',NEW.include_in_preview));
  END IF;
  DELETE FROM env_check_detection WHERE env_var_id=NEW.id;
  IF OLD.key IS DISTINCT FROM NEW.key THEN
   UPDATE http_checks SET lease_token=NULL,lease_until=NULL,last_result=NULL,last_checked_at=NULL,next_check_at=NOW() WHERE env_var_id=NEW.id;
  END IF;
 END IF;
 RETURN NEW;
END; $$ LANGUAGE plpgsql;
"#;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(MARKED_FUNCTIONS)
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(ORIGINAL_FUNCTIONS)
            .await?;
        Ok(())
    }
}
