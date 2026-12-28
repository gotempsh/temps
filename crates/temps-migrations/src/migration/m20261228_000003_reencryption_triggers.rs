// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Lets the server encrypt a stored secret again without that counting as a
//! change of it.
//!
//! Three tables have a trigger that takes any new text in an encrypted column
//! for a new secret:
//!
//! - `secrets`: records `value_changed` in the secret's history, forgets that
//!   credential detection ran, and makes the secret's checks due now;
//! - `http_checks`: records `check_updated` in the variable's history;
//! - `access_services`: tells every worker with a grant on the service to fetch
//!   its services again.
//!
//! The writer says when only the encryption changes, with the transaction-local
//! setting `temps.reencryption = 'on'`. The functions skip their work only when
//! it is set **and** nothing but those columns of the row changed. An edit also
//! sets `updated_at` or another column, so it is recorded even in such a
//! transaction, and without the setting nothing behaves differently. `env_vars`
//! got the same for its plain rows in `m20261225_000032_env_var_reencryption_triggers`.
//!
//! Only the functions are replaced: replacing a trigger would hold off every
//! read of its table until the upgrade commits. `down` restores them as they
//! were before.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const MARKED_FUNCTIONS: &str = r#"
CREATE OR REPLACE FUNCTION record_secret_history() RETURNS TRIGGER AS $$
BEGIN
    IF TG_OP = 'UPDATE' AND current_setting('temps.reencryption', true) = 'on' THEN
        IF to_jsonb(OLD) - 'value' = to_jsonb(NEW) - 'value' THEN
            RETURN NEW;
        END IF;
    END IF;
 IF TG_OP='INSERT' THEN
  INSERT INTO secret_history(project_id,secret_id,kind) VALUES(NEW.project_id,NEW.id,'created');
  RETURN NEW;
 END IF;
 IF OLD.value IS DISTINCT FROM NEW.value THEN
  INSERT INTO secret_history(project_id,secret_id,kind) VALUES(NEW.project_id,NEW.id,'value_changed');
 END IF;
 IF OLD.key IS DISTINCT FROM NEW.key OR OLD.include_in_preview IS DISTINCT FROM NEW.include_in_preview THEN
  INSERT INTO secret_history(project_id,secret_id,kind,details) VALUES(NEW.project_id,NEW.id,'settings_changed',jsonb_build_object('key',NEW.key,'include_in_preview',NEW.include_in_preview));
 END IF;
 -- Only a new value or name can change what the credential is; scope and preview edits do not.
 IF OLD.value IS DISTINCT FROM NEW.value OR OLD.key IS DISTINCT FROM NEW.key THEN
  DELETE FROM secret_check_detection WHERE secret_id=NEW.id;
  UPDATE http_checks SET next_check_at=NOW(),last_result=NULL,last_checked_at=NULL,lease_until=NULL,lease_token=NULL,consecutive_unknowns=0 WHERE secret_id=NEW.id;
 END IF;
 RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE OR REPLACE FUNCTION record_env_check_history() RETURNS TRIGGER AS $$
DECLARE variable_id INTEGER; secret INTEGER; project INTEGER; event_kind TEXT; payload JSONB; rebound BOOLEAN;
BEGIN
    IF TG_OP = 'UPDATE' AND current_setting('temps.reencryption', true) = 'on' THEN
        IF to_jsonb(OLD) - 'encrypted_spec' - 'encrypted_credential' = to_jsonb(NEW) - 'encrypted_spec' - 'encrypted_credential' THEN
            RETURN NEW;
        END IF;
    END IF;
 IF TG_OP='DELETE' THEN
  variable_id=OLD.env_var_id; secret=OLD.secret_id; project=OLD.project_id; event_kind='check_removed'; payload=jsonb_build_object('check_name',OLD.name);
 ELSE
  variable_id=NEW.env_var_id; secret=NEW.secret_id; project=NEW.project_id; payload=jsonb_build_object('check_name',NEW.name);
  IF TG_OP='INSERT' THEN
   rebound=TRUE;
  ELSE
   rebound=NEW.env_var_id IS DISTINCT FROM OLD.env_var_id OR NEW.secret_id IS DISTINCT FROM OLD.secret_id;
  END IF;
  -- A manual check replaces the automatic check of the credential it now reads, and
  -- the credential it stopped reading may need its automatic check back: re-run both.
  IF rebound AND NEW.automatic_provider IS NULL THEN
   DELETE FROM env_check_detection WHERE env_var_id=NEW.env_var_id;
   DELETE FROM secret_check_detection WHERE secret_id=NEW.secret_id;
   IF TG_OP='UPDATE' THEN
    DELETE FROM env_check_detection WHERE env_var_id=OLD.env_var_id;
    DELETE FROM secret_check_detection WHERE secret_id=OLD.secret_id;
   END IF;
  END IF;
  IF TG_OP='INSERT' THEN
   event_kind='check_added';
  ELSIF rebound THEN
   -- The check moved: the credential it left loses it, the one it now reads gains it.
   IF OLD.env_var_id IS NOT NULL AND EXISTS(SELECT 1 FROM env_vars WHERE id=OLD.env_var_id) THEN
    INSERT INTO env_var_history(project_id,env_var_id,kind,details) VALUES(OLD.project_id,OLD.env_var_id,'check_removed',jsonb_build_object('check_name',OLD.name));
   END IF;
   IF OLD.secret_id IS NOT NULL AND EXISTS(SELECT 1 FROM secrets WHERE id=OLD.secret_id) THEN
    INSERT INTO secret_history(project_id,secret_id,kind,details) VALUES(OLD.project_id,OLD.secret_id,'check_removed',jsonb_build_object('check_name',OLD.name));
   END IF;
   event_kind='check_added';
  ELSIF NEW.last_checked_at IS DISTINCT FROM OLD.last_checked_at AND NEW.last_result IS NOT NULL THEN
   event_kind='verification'; payload=payload || jsonb_build_object('result',NEW.last_result);
  ELSIF NEW.enabled IS DISTINCT FROM OLD.enabled THEN event_kind=CASE WHEN NEW.enabled THEN 'check_resumed' ELSE 'check_paused' END;
  ELSIF NEW.encrypted_spec IS DISTINCT FROM OLD.encrypted_spec OR NEW.kind IS DISTINCT FROM OLD.kind OR NEW.name IS DISTINCT FROM OLD.name OR NEW.interval_seconds IS DISTINCT FROM OLD.interval_seconds THEN event_kind='check_updated';
  ELSE RETURN NEW; END IF;
 END IF;
 IF variable_id IS NOT NULL AND EXISTS(SELECT 1 FROM env_vars WHERE id=variable_id) THEN
  INSERT INTO env_var_history(project_id,env_var_id,kind,details) VALUES(project,variable_id,event_kind,payload);
 END IF;
 IF secret IS NOT NULL AND EXISTS(SELECT 1 FROM secrets WHERE id=secret) THEN
  INSERT INTO secret_history(project_id,secret_id,kind,details) VALUES(project,secret,event_kind,payload);
 END IF;
 RETURN COALESCE(NEW,OLD);
END;
$$ LANGUAGE plpgsql;
CREATE OR REPLACE FUNCTION sandbox_access_service_changed() RETURNS TRIGGER AS $$
BEGIN
    IF TG_OP = 'UPDATE' AND current_setting('temps.reencryption', true) = 'on' THEN
        IF to_jsonb(OLD) - 'credential_encrypted' = to_jsonb(NEW) - 'credential_encrypted' THEN
            RETURN NEW;
        END IF;
    END IF;
    UPDATE sandbox_access_authorities SET desired_revision=desired_revision+1,updated_at=now()
        WHERE id IN (SELECT r.authority_id FROM sandbox_access_authorizations a
            JOIN sandbox_access_runtime_records r ON r.id=a.runtime_id
            JOIN access_grants g ON g.id=a.grant_id
            WHERE g.service_id=OLD.id AND g.expires_at>now() AND g.revoked_at IS NULL);
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;
"#;

/// The functions as `m20261002_000001`, `m20261113_000004` and
/// `m20261221_000002` left them.
const ORIGINAL_FUNCTIONS: &str = r#"
CREATE OR REPLACE FUNCTION record_secret_history() RETURNS TRIGGER AS $$
BEGIN
 IF TG_OP='INSERT' THEN
  INSERT INTO secret_history(project_id,secret_id,kind) VALUES(NEW.project_id,NEW.id,'created');
  RETURN NEW;
 END IF;
 IF OLD.value IS DISTINCT FROM NEW.value THEN
  INSERT INTO secret_history(project_id,secret_id,kind) VALUES(NEW.project_id,NEW.id,'value_changed');
 END IF;
 IF OLD.key IS DISTINCT FROM NEW.key OR OLD.include_in_preview IS DISTINCT FROM NEW.include_in_preview THEN
  INSERT INTO secret_history(project_id,secret_id,kind,details) VALUES(NEW.project_id,NEW.id,'settings_changed',jsonb_build_object('key',NEW.key,'include_in_preview',NEW.include_in_preview));
 END IF;
 -- Only a new value or name can change what the credential is; scope and preview edits do not.
 IF OLD.value IS DISTINCT FROM NEW.value OR OLD.key IS DISTINCT FROM NEW.key THEN
  DELETE FROM secret_check_detection WHERE secret_id=NEW.id;
  UPDATE http_checks SET next_check_at=NOW(),last_result=NULL,last_checked_at=NULL,lease_until=NULL,lease_token=NULL,consecutive_unknowns=0 WHERE secret_id=NEW.id;
 END IF;
 RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE OR REPLACE FUNCTION record_env_check_history() RETURNS TRIGGER AS $$
DECLARE variable_id INTEGER; secret INTEGER; project INTEGER; event_kind TEXT; payload JSONB; rebound BOOLEAN;
BEGIN
 IF TG_OP='DELETE' THEN
  variable_id=OLD.env_var_id; secret=OLD.secret_id; project=OLD.project_id; event_kind='check_removed'; payload=jsonb_build_object('check_name',OLD.name);
 ELSE
  variable_id=NEW.env_var_id; secret=NEW.secret_id; project=NEW.project_id; payload=jsonb_build_object('check_name',NEW.name);
  IF TG_OP='INSERT' THEN
   rebound=TRUE;
  ELSE
   rebound=NEW.env_var_id IS DISTINCT FROM OLD.env_var_id OR NEW.secret_id IS DISTINCT FROM OLD.secret_id;
  END IF;
  -- A manual check replaces the automatic check of the credential it now reads, and
  -- the credential it stopped reading may need its automatic check back: re-run both.
  IF rebound AND NEW.automatic_provider IS NULL THEN
   DELETE FROM env_check_detection WHERE env_var_id=NEW.env_var_id;
   DELETE FROM secret_check_detection WHERE secret_id=NEW.secret_id;
   IF TG_OP='UPDATE' THEN
    DELETE FROM env_check_detection WHERE env_var_id=OLD.env_var_id;
    DELETE FROM secret_check_detection WHERE secret_id=OLD.secret_id;
   END IF;
  END IF;
  IF TG_OP='INSERT' THEN
   event_kind='check_added';
  ELSIF rebound THEN
   -- The check moved: the credential it left loses it, the one it now reads gains it.
   IF OLD.env_var_id IS NOT NULL AND EXISTS(SELECT 1 FROM env_vars WHERE id=OLD.env_var_id) THEN
    INSERT INTO env_var_history(project_id,env_var_id,kind,details) VALUES(OLD.project_id,OLD.env_var_id,'check_removed',jsonb_build_object('check_name',OLD.name));
   END IF;
   IF OLD.secret_id IS NOT NULL AND EXISTS(SELECT 1 FROM secrets WHERE id=OLD.secret_id) THEN
    INSERT INTO secret_history(project_id,secret_id,kind,details) VALUES(OLD.project_id,OLD.secret_id,'check_removed',jsonb_build_object('check_name',OLD.name));
   END IF;
   event_kind='check_added';
  ELSIF NEW.last_checked_at IS DISTINCT FROM OLD.last_checked_at AND NEW.last_result IS NOT NULL THEN
   event_kind='verification'; payload=payload || jsonb_build_object('result',NEW.last_result);
  ELSIF NEW.enabled IS DISTINCT FROM OLD.enabled THEN event_kind=CASE WHEN NEW.enabled THEN 'check_resumed' ELSE 'check_paused' END;
  ELSIF NEW.encrypted_spec IS DISTINCT FROM OLD.encrypted_spec OR NEW.kind IS DISTINCT FROM OLD.kind OR NEW.name IS DISTINCT FROM OLD.name OR NEW.interval_seconds IS DISTINCT FROM OLD.interval_seconds THEN event_kind='check_updated';
  ELSE RETURN NEW; END IF;
 END IF;
 IF variable_id IS NOT NULL AND EXISTS(SELECT 1 FROM env_vars WHERE id=variable_id) THEN
  INSERT INTO env_var_history(project_id,env_var_id,kind,details) VALUES(project,variable_id,event_kind,payload);
 END IF;
 IF secret IS NOT NULL AND EXISTS(SELECT 1 FROM secrets WHERE id=secret) THEN
  INSERT INTO secret_history(project_id,secret_id,kind,details) VALUES(project,secret,event_kind,payload);
 END IF;
 RETURN COALESCE(NEW,OLD);
END;
$$ LANGUAGE plpgsql;
CREATE OR REPLACE FUNCTION sandbox_access_service_changed() RETURNS TRIGGER AS $$
BEGIN
    UPDATE sandbox_access_authorities SET desired_revision=desired_revision+1,updated_at=now()
        WHERE id IN (SELECT r.authority_id FROM sandbox_access_authorizations a
            JOIN sandbox_access_runtime_records r ON r.id=a.runtime_id
            JOIN access_grants g ON g.id=a.grant_id
            WHERE g.service_id=OLD.id AND g.expires_at>now() AND g.revoked_at IS NULL);
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;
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

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
    use temps_test_utils::TestDatabase;

    /// The functions are the ones the migrations before this left, with the guard
    /// and nothing else: `down` brings back exactly those.
    #[tokio::test]
    async fn only_the_guard_is_added_to_the_functions() {
        let database = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&format!("{error:#}")) =>
            {
                println!("Skipping: no database and no container runtime: {error:#}");
                return;
            }
            Err(error) => panic!("could not migrate a test database: {error:#}"),
        };
        let bodies = || async {
            database
                .connection()
                .query_one(Statement::from_string(
                    DatabaseBackend::Postgres,
                    "SELECT string_agg(p.prosrc, E'\n' ORDER BY p.proname) AS bodies FROM pg_proc p \
                     WHERE p.pronamespace = current_schema()::regnamespace AND p.proname IN \
                         ('record_secret_history', 'record_env_check_history', \
                          'sandbox_access_service_changed')",
                ))
                .await
                .unwrap()
                .unwrap()
                .try_get::<String>("", "bodies")
                .unwrap()
        };
        let guarded = bodies().await;
        assert_eq!(guarded.matches("temps.reencryption").count(), 3);
        let mut without_guard = guarded.clone();
        while let Some(start) = without_guard.find("    IF TG_OP = 'UPDATE' AND current_setting(") {
            let end = "\n    END IF;\n";
            let length = without_guard[start..].find(end).unwrap() + end.len();
            without_guard.replace_range(start..start + length, "");
        }
        let manager = SchemaManager::new(database.connection());
        Migration.down(&manager).await.unwrap();
        assert_eq!(bodies().await, without_guard);
        Migration.up(&manager).await.unwrap();
        assert_eq!(bodies().await, guarded);
    }
}
