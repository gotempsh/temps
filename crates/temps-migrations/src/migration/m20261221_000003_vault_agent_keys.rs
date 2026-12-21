// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Agent keys (ADR-132 phase 2): an API key scoped to one vault bundle, and
//! access sessions whose consumer is that key rather than a sandbox.
//!
//! - `api_keys.bundle_id` is the new scope. The `api_key_resource_scope`
//!   check ties it to the `tkv_` prefix and the `vault_launcher` role, keeps
//!   it exclusive with every other scope, and requires an expiry of at most
//!   90 days from creation.
//! - A link to a vault can now name an API-key consumer
//!   (`access_vault_links.access_consumer_id`) instead of a project or a
//!   sandbox.
//! - Sessions and grants of an API-key consumer have no sandbox, so their
//!   `sandbox_id` becomes nullable. A check keeps every row's consumer and
//!   sandbox consistent, and an agent session stores the hash of its session
//!   token (`access_sessions.agent_token_hash`); the token itself is never
//!   stored. The previous binary's `sandbox_service_grants` view shows only
//!   sandbox grants and refuses to write any other.
//! - Deactivating or deleting a key revokes its links, which already revokes
//!   their sessions and grants (ADR-103), in the same transaction.
//!
//! The new checks on sessions and grants are added `NOT VALID` (enforced for
//! every write at once) and validated by the post-migration maintenance, so
//! this migration never scans those tables under its locks.
//!
//! `access_consumer_attributions` keeps an agent key's name and issuer, with
//! no foreign key, so the access log still says whose events they were after
//! the key (and with it its consumer) is deleted.
//!
//! `down` refuses while a bundle-scoped key, an agent session, an agent grant
//! or an agent link exists: that history has no place in the old schema, and
//! dropping the scope would widen what a key can do. It also refuses while a
//! key's attribution is kept, until an admin deletes it on purpose.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// Constraints added `NOT VALID` here and validated after the migration
/// commits, as (constraint, table).
pub const VAULT_AGENT_CONSTRAINTS: &[(&str, &str)] = &[
    ("access_sessions_consumer_target", "access_sessions"),
    ("access_grants_consumer_target", "access_grants"),
];

/// The previous binary's grant columns, as the PR before this one exposes
/// them through `sandbox_service_grants`.
const GRANT_COLUMNS: &str = "id, project_id, service_id, sandbox_id, service_version, \
     policy_snapshot, created_by, version, created_at, expires_at, revoked_at, assignment_id";

const API_KEY_SCOPE_WITHOUT_BUNDLE: &str = "(environment_id IS NULL OR project_id IS NOT NULL) AND \
     ((project_id IS NOT NULL AND left(key_prefix,4) = 'tkp_') OR \
      (project_id IS NULL AND left(key_prefix,4) <> 'tkp_'))";

/// The downgrade's locks, taken before any of its steps: every table and
/// view it alters or drops, and every table their foreign keys point at, all
/// at once or not at all. Holding one of these while waiting for another
/// could deadlock with a write under way (issuing a key share-locks its
/// bundle, then inserts the key; a query through the grants view holds the
/// view, then waits for the table), and Postgres would fail one of the two. A
/// failed attempt rolls back to the savepoint, releasing what it took.
const DOWN_LOCKS: &str = r#"
DO $$ DECLARE attempts integer := 0; BEGIN
 LOOP
  BEGIN
   LOCK TABLE api_keys, access_vault_links, access_sessions, access_grants,
    access_bundles, access_consumers, access_consumer_attributions,
    sandbox_service_grants
    IN ACCESS EXCLUSIVE MODE NOWAIT;
   RETURN;
  EXCEPTION WHEN lock_not_available THEN
   attempts := attempts + 1;
   IF attempts >= 300 THEN
    RAISE EXCEPTION 'Cannot downgrade vault agent keys: API keys, vault links, access sessions or grants were still in use after 30 seconds; stop every Temps process using this database and run the downgrade again';
   END IF;
   PERFORM pg_sleep(0.1);
  END;
 END LOOP;
END $$;
"#;

/// Every relation the downgrade alters or drops, or points a dropped foreign
/// key at: `DOWN_LOCKS` must hold each of them.
#[cfg(test)]
const DOWN_TOUCHES: &[&str] = &[
    "api_keys",
    "access_vault_links",
    "access_sessions",
    "access_grants",
    "access_bundles",
    "access_consumers",
    "access_consumer_attributions",
    "sandbox_service_grants",
];

/// Every relation `up` alters, replaces or points a new foreign key at.
/// `access_consumer_attributions` exists only on a rerun.
/// The foundation and references upgrades take them too, for an upgrade
/// that applies them with this one in one transaction.
pub(super) const UP_RELATIONS: &str = "'api_keys','access_bundles','access_vault_links','access_consumers',\
     'access_sessions','access_grants','sandbox_service_grants','access_consumer_attributions'";

/// The upgrade's locks, taken before any of its steps. The upgrade runs while
/// the previous binary still serves, and its requests lock sessions, grants,
/// links and keys in their own order. An upgrade that held one of them while
/// waiting for the next could deadlock with such a request, and Postgres
/// would fail one of the two. So every relation is taken at once or not at
/// all, and a failed attempt rolls back to the savepoint, releasing what it
/// took, and is retried.
fn up_locks() -> String {
    format!(
        r#"
DO $$
DECLARE
 attempts integer := 0;
 relations text;
BEGIN
 SELECT string_agg(quote_ident(name), ', ') INTO relations
  FROM unnest(ARRAY[{UP_RELATIONS}]) AS name WHERE to_regclass(name) IS NOT NULL;
 LOOP
  BEGIN
   EXECUTE 'LOCK TABLE ' || relations || ' IN ACCESS EXCLUSIVE MODE NOWAIT';
   RETURN;
  EXCEPTION WHEN lock_not_available THEN
   attempts := attempts + 1;
   IF attempts >= 300 THEN
    RAISE EXCEPTION 'cannot upgrade to vault agent keys: API keys, bundles, vault links, consumers, sessions or grants were still in use after 30 seconds; run the upgrade again when the previous Temps process is idle or stopped';
   END IF;
   PERFORM pg_sleep(0.1);
  END;
 END LOOP;
END $$;
"#
    )
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let up_locks = up_locks();
        let sql = format!(
            r#"
{up_locks}
-- The key: an API key scoped to one bundle.
ALTER TABLE api_keys ADD COLUMN IF NOT EXISTS bundle_id text REFERENCES access_bundles(id) ON DELETE CASCADE;
CREATE INDEX IF NOT EXISTS api_keys_bundle_scope_idx ON api_keys(bundle_id) WHERE bundle_id IS NOT NULL;
ALTER TABLE api_keys DROP CONSTRAINT IF EXISTS api_key_resource_scope;
ALTER TABLE api_keys ADD CONSTRAINT api_key_resource_scope CHECK (
 {API_KEY_SCOPE_WITHOUT_BUNDLE} AND (
  (bundle_id IS NULL AND left(key_prefix,4) <> 'tkv_' AND role_type <> 'vault_launcher') OR
  (bundle_id IS NOT NULL AND left(key_prefix,4) = 'tkv_' AND role_type = 'vault_launcher'
   AND project_id IS NULL AND environment_id IS NULL AND service_id IS NULL AND permissions IS NULL
   AND expires_at IS NOT NULL AND expires_at <= created_at + interval '90 days')));

-- A link names exactly one of a project, a sandbox or an API-key consumer.
ALTER TABLE access_vault_links ADD COLUMN IF NOT EXISTS access_consumer_id text
 REFERENCES access_consumers(id) ON DELETE CASCADE;
DO $$ DECLARE name text; BEGIN
 FOR name IN SELECT conname FROM pg_constraint
  WHERE conrelid = 'access_vault_links'::regclass AND contype = 'c'
    AND conname <> 'access_vault_link_target'
 LOOP
  EXECUTE format('ALTER TABLE access_vault_links DROP CONSTRAINT %I', name);
 END LOOP;
END $$;
ALTER TABLE access_vault_links DROP CONSTRAINT IF EXISTS access_vault_link_target;
ALTER TABLE access_vault_links ADD CONSTRAINT access_vault_link_target CHECK (
 num_nonnulls(project_id, sandbox_id, access_consumer_id) = 1
 AND (access_consumer_id IS NULL OR access_consumer_id LIKE 'consumer\_api\_key\_%'));
CREATE UNIQUE INDEX IF NOT EXISTS access_vault_links_consumer
 ON access_vault_links(vault_id, access_consumer_id) WHERE revoked_at IS NULL AND access_consumer_id IS NOT NULL;

-- Sessions of an API-key consumer have no sandbox and keep a token hash.
-- A check passes on NULL, so every comparison below that may meet one is
-- wrapped in coalesce(..., false).
ALTER TABLE access_sessions ADD COLUMN IF NOT EXISTS agent_token_hash text;
ALTER TABLE access_sessions DROP CONSTRAINT IF EXISTS access_sessions_consumer_kind_check;
ALTER TABLE access_sessions ALTER COLUMN sandbox_id DROP NOT NULL;
ALTER TABLE access_sessions DROP CONSTRAINT IF EXISTS access_sessions_consumer_target;
ALTER TABLE access_sessions ADD CONSTRAINT access_sessions_consumer_target CHECK (
 (consumer_kind = 'sandbox' AND sandbox_id IS NOT NULL AND agent_token_hash IS NULL) OR
 (consumer_kind = 'api_key' AND sandbox_id IS NULL AND link_id IS NOT NULL
  AND coalesce(access_consumer_id LIKE 'consumer\_api\_key\_%', false)
  AND coalesce(agent_token_hash ~ '^[0-9a-f]{{64}}$', false))) NOT VALID;

-- Grants of an API-key consumer have no sandbox either.
ALTER TABLE access_grants ALTER COLUMN sandbox_id DROP NOT NULL;
ALTER TABLE access_grants DROP CONSTRAINT IF EXISTS access_grants_consumer_target;
ALTER TABLE access_grants ADD CONSTRAINT access_grants_consumer_target CHECK (
 sandbox_id IS NOT NULL OR coalesce(access_consumer_id LIKE 'consumer\_api\_key\_%', false)) NOT VALID;
-- The previous binary knows only sandbox grants, and can write only those.
CREATE OR REPLACE VIEW sandbox_service_grants AS SELECT {GRANT_COLUMNS} FROM access_grants
 WHERE sandbox_id IS NOT NULL WITH CASCADED CHECK OPTION;

-- Deactivating or deleting a key revokes its links, and through them its
-- sessions and grants, in the same transaction. Deleting it also removes
-- the sessions and grants of its consumer, which only that key can hold:
-- until the foundation copy completes, their foreign keys to the consumer
-- are not there yet to cascade, and a session cut from its link would fail
-- the agent session check.
CREATE OR REPLACE FUNCTION access_api_key_revoked() RETURNS trigger
LANGUAGE plpgsql AS $$ BEGIN
 IF TG_OP = 'DELETE' THEN
  UPDATE access_vault_links SET revoked_at = now()
   WHERE access_consumer_id = 'consumer_api_key_' || OLD.id AND revoked_at IS NULL;
  DELETE FROM access_sessions
   WHERE consumer_kind = 'api_key' AND access_consumer_id = 'consumer_api_key_' || OLD.id;
  DELETE FROM access_grants
   WHERE sandbox_id IS NULL AND access_consumer_id = 'consumer_api_key_' || OLD.id;
  RETURN OLD;
 END IF;
 IF OLD.is_active AND NOT NEW.is_active THEN
  UPDATE access_vault_links SET revoked_at = now()
   WHERE access_consumer_id = 'consumer_api_key_' || NEW.id AND revoked_at IS NULL;
 END IF;
 RETURN NULL;
END $$;
DROP TRIGGER IF EXISTS access_api_key_deactivation ON api_keys;
CREATE TRIGGER access_api_key_deactivation AFTER UPDATE OF is_active ON api_keys
 FOR EACH ROW WHEN (OLD.bundle_id IS NOT NULL) EXECUTE FUNCTION access_api_key_revoked();
DROP TRIGGER IF EXISTS access_api_key_deletion ON api_keys;
CREATE TRIGGER access_api_key_deletion BEFORE DELETE ON api_keys
 FOR EACH ROW WHEN (OLD.bundle_id IS NOT NULL) EXECUTE FUNCTION access_api_key_revoked();

-- Rotating a key (a new hash) or moving its expiry to the past ends its
-- live sessions and grants; moving the expiry earlier cuts them to it. Same
-- transaction as the key write, so no session outlives the key that holds it.
CREATE OR REPLACE FUNCTION access_api_key_changed() RETURNS trigger
LANGUAGE plpgsql AS $$ DECLARE consumer text := 'consumer_api_key_' || NEW.id; BEGIN
 IF NEW.key_hash IS DISTINCT FROM OLD.key_hash
    OR NEW.expires_at IS NULL OR NEW.expires_at <= now() THEN
  UPDATE access_grants SET revoked_at = now(), version = version + 1
   WHERE sandbox_id IS NULL AND access_consumer_id = consumer AND revoked_at IS NULL;
  UPDATE access_sessions SET revoked_at = now()
   WHERE consumer_kind = 'api_key' AND access_consumer_id = consumer AND revoked_at IS NULL;
 ELSIF NEW.expires_at < OLD.expires_at THEN
  UPDATE access_grants SET expires_at = NEW.expires_at, version = version + 1
   WHERE sandbox_id IS NULL AND access_consumer_id = consumer AND revoked_at IS NULL
     AND expires_at > NEW.expires_at;
  UPDATE access_sessions SET expires_at = NEW.expires_at
   WHERE consumer_kind = 'api_key' AND access_consumer_id = consumer AND revoked_at IS NULL
     AND expires_at > NEW.expires_at;
 END IF;
 RETURN NULL;
END $$;
DROP TRIGGER IF EXISTS access_api_key_change ON api_keys;
CREATE TRIGGER access_api_key_change AFTER UPDATE OF key_hash, expires_at ON api_keys
 FOR EACH ROW WHEN (OLD.bundle_id IS NOT NULL) EXECUTE FUNCTION access_api_key_changed();

-- Who an agent key's events belong to, kept after the key and its consumer
-- are deleted: no foreign key, written when the key is issued or renamed.
CREATE TABLE IF NOT EXISTS access_consumer_attributions (
 consumer_id text PRIMARY KEY CHECK (consumer_id LIKE 'consumer\_api\_key\_%'),
 name text NOT NULL,
 issued_by integer,
 recorded_at timestamptz NOT NULL DEFAULT now()
);
CREATE OR REPLACE FUNCTION access_consumer_attribution() RETURNS trigger
LANGUAGE plpgsql AS $$ BEGIN
 INSERT INTO access_consumer_attributions(consumer_id, name, issued_by)
  VALUES ('consumer_api_key_' || NEW.id, NEW.name, COALESCE(NEW.created_by_user_id, NEW.user_id))
  ON CONFLICT (consumer_id) DO UPDATE SET name = EXCLUDED.name, recorded_at = now()
   WHERE access_consumer_attributions.name IS DISTINCT FROM EXCLUDED.name;
 RETURN NULL;
END $$;
DROP TRIGGER IF EXISTS access_consumer_attribution ON api_keys;
CREATE TRIGGER access_consumer_attribution AFTER INSERT OR UPDATE OF name ON api_keys
 FOR EACH ROW WHEN (NEW.bundle_id IS NOT NULL) EXECUTE FUNCTION access_consumer_attribution();
INSERT INTO access_consumer_attributions(consumer_id, name, issued_by)
 SELECT 'consumer_api_key_' || id, name, COALESCE(created_by_user_id, user_id)
 FROM api_keys WHERE bundle_id IS NOT NULL
 ON CONFLICT DO NOTHING;
"#
        );
        manager.get_connection().execute_unprepared(&sql).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let sql = format!(
            r#"
{DOWN_LOCKS}DO $$ DECLARE keys bigint; sessions bigint; grants bigint; links bigint; named bigint := 0;
BEGIN
 IF to_regclass('access_consumer_attributions') IS NOT NULL THEN
  SELECT count(*) INTO named FROM access_consumer_attributions;
 END IF;
 SELECT count(*) INTO keys FROM api_keys WHERE bundle_id IS NOT NULL;
 SELECT count(*) INTO sessions FROM access_sessions WHERE consumer_kind <> 'sandbox';
 SELECT count(*) INTO grants FROM access_grants WHERE sandbox_id IS NULL;
 SELECT count(*) INTO links FROM access_vault_links WHERE access_consumer_id IS NOT NULL;
 IF keys + sessions + grants + links > 0 THEN
  RAISE EXCEPTION 'Cannot downgrade vault agent keys: % bundle-scoped API keys, % agent sessions, % agent grants and % agent links exist; delete the agent keys (which removes their consumers, links, sessions and grants) before downgrading', keys, sessions, grants, links;
 END IF;
 IF named > 0 THEN
  RAISE EXCEPTION 'Cannot downgrade vault agent keys: % agent keys are still named in the access log (access_consumer_attributions); delete those rows to accept losing the names, then downgrade', named;
 END IF;
END $$;
DROP TRIGGER IF EXISTS access_consumer_attribution ON api_keys;
DROP FUNCTION IF EXISTS access_consumer_attribution();
DROP TABLE IF EXISTS access_consumer_attributions;
DROP TRIGGER IF EXISTS access_api_key_change ON api_keys;
DROP FUNCTION IF EXISTS access_api_key_changed();
DROP TRIGGER IF EXISTS access_api_key_deletion ON api_keys;
DROP TRIGGER IF EXISTS access_api_key_deactivation ON api_keys;
DROP FUNCTION IF EXISTS access_api_key_revoked();

DROP VIEW IF EXISTS sandbox_service_grants;
CREATE VIEW sandbox_service_grants AS SELECT {GRANT_COLUMNS} FROM access_grants;
ALTER TABLE access_grants DROP CONSTRAINT IF EXISTS access_grants_consumer_target;
ALTER TABLE access_grants ALTER COLUMN sandbox_id SET NOT NULL;

ALTER TABLE access_sessions DROP CONSTRAINT IF EXISTS access_sessions_consumer_target;
ALTER TABLE access_sessions ALTER COLUMN sandbox_id SET NOT NULL;
ALTER TABLE access_sessions ADD CONSTRAINT access_sessions_consumer_kind_check CHECK (consumer_kind = 'sandbox');
ALTER TABLE access_sessions DROP COLUMN IF EXISTS agent_token_hash;

DROP INDEX IF EXISTS access_vault_links_consumer;
ALTER TABLE access_vault_links DROP CONSTRAINT IF EXISTS access_vault_link_target;
ALTER TABLE access_vault_links DROP COLUMN IF EXISTS access_consumer_id;
ALTER TABLE access_vault_links ADD CONSTRAINT access_vault_links_check
 CHECK ((project_id IS NOT NULL)::integer + (sandbox_id IS NOT NULL)::integer = 1);

ALTER TABLE api_keys DROP CONSTRAINT IF EXISTS api_key_resource_scope;
ALTER TABLE api_keys ADD CONSTRAINT api_key_resource_scope CHECK ({API_KEY_SCOPE_WITHOUT_BUNDLE});
DROP INDEX IF EXISTS api_keys_bundle_scope_idx;
ALTER TABLE api_keys DROP COLUMN IF EXISTS bundle_id;
"#
        );
        manager.get_connection().execute_unprepared(&sql).await?;
        Ok(())
    }
}

/// Rolls this migration back when it is applied, so a test of an earlier
/// migration in the series can roll that one back under it.
#[cfg(test)]
pub(crate) async fn roll_back_if_applied(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let applied = manager
        .get_connection()
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT to_regclass('access_consumer_attributions') IS NOT NULL AS applied",
        ))
        .await?
        .map(|row| row.try_get::<bool>("", "applied"))
        .transpose()?
        .unwrap_or(false);
    if applied {
        Migration.down(manager).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, DbBackend, Statement};

    const FIXTURE: &str = r#"
INSERT INTO users(id,name,email) VALUES(9961,'Fixture','vault-agent-keys-fixture@example.com');
INSERT INTO projects(id,name,repo_name,repo_owner,directory,main_branch,preset,slug,created_at,updated_at)
 VALUES(9961,'Fixture','repo','owner','/','main','nodejs','vault-agent-keys-fixture',now(),now());
INSERT INTO sandboxes(id,public_id,name,user_id,project_id,status,backend)
 VALUES(9961,'sbx_agent_keys','One',9961,9961,'running','docker');
INSERT INTO access_services(id,project_id,name,policy,max_ttl_seconds,enabled,credential_encrypted,version)
 VALUES('svc_agent',NULL,'Agent','{}',3600,true,'encrypted-fixture',1);
INSERT INTO access_vaults(id,name,service_ids) VALUES('vault_agent','Agent',ARRAY['svc_agent']);
INSERT INTO access_bundles(id,vault_id,name,service_ids,ttl_seconds,version)
 VALUES('bundle_agent','vault_agent','Agent',ARRAY['svc_agent'],3600,1);
"#;

    fn key(id: i32, prefix: &str, columns: &str, values: &str) -> String {
        format!(
            "INSERT INTO api_keys(id,name,key_hash,key_prefix,user_id,role_type,is_active,created_at,updated_at{columns}) \
             VALUES({id},'Agent {id}','hash-{id}','{prefix}abcd',9961,{values})"
        )
    }

    /// A valid agent key: bundle scope, `tkv_`, launcher role, 30-day expiry.
    fn agent_key(id: i32) -> String {
        key(
            id,
            "tkv_",
            ",bundle_id,expires_at",
            "'vault_launcher',true,now(),now(),'bundle_agent',now()+interval '30 days'",
        )
    }

    /// The key's consumer, its link, a live session and its grant.
    fn agent_access(id: i32) -> String {
        format!(
            "INSERT INTO access_consumers(id,kind,api_key_id) VALUES('consumer_api_key_{id}','api_key',{id});
INSERT INTO access_vault_links(id,vault_id,access_consumer_id) VALUES('link_agent_{id}','vault_agent','consumer_api_key_{id}');
INSERT INTO access_grants(id,service_id,sandbox_id,service_version,policy_snapshot,created_by,expires_at,access_consumer_id)
 VALUES('grant_agent_{id}','svc_agent',NULL,1,'{{}}',9961,now()+interval '1 hour','consumer_api_key_{id}');
INSERT INTO access_sessions(id,vault_id,link_id,legacy_project_link,bundle_id,bundle_name,bundle_version,consumer_kind,consumer_id,sandbox_id,created_by,consent,grant_ids,created_at,expires_at,access_consumer_id,agent_token_hash)
 VALUES('session_agent_{id}','vault_agent','link_agent_{id}',false,'bundle_agent','Agent',1,'api_key','consumer_api_key_{id}',NULL,9961,'{{}}',ARRAY['grant_agent_{id}'],now(),now()+interval '1 hour','consumer_api_key_{id}',repeat('a',64));"
        )
    }

    async fn strings(db: &sea_orm::DatabaseConnection, sql: &str) -> Vec<String> {
        db.query_all(Statement::from_string(DbBackend::Postgres, sql))
            .await
            .unwrap()
            .iter()
            .map(|row| row.try_get_by_index::<String>(0).unwrap())
            .collect()
    }

    async fn refused(db: &sea_orm::DatabaseConnection, sql: &str) -> String {
        db.execute_unprepared(sql)
            .await
            .expect_err(sql)
            .to_string()
    }

    #[tokio::test]
    async fn agent_keys_are_scoped_and_revocation_reaches_their_sessions() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping vault agent keys migration: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        let manager = SchemaManager::new(db.as_ref());
        db.execute_unprepared(FIXTURE).await.unwrap();

        // Prefix, role, scope and expiry must all agree.
        db.execute_unprepared(&agent_key(9961)).await.unwrap();
        for (prefix, columns, values) in [
            // A bundle key without the tkv_ prefix.
            ("tk_x", ",bundle_id,expires_at", "'vault_launcher',true,now(),now(),'bundle_agent',now()+interval '1 day'"),
            // tkv_ without a bundle.
            ("tkv_", ",expires_at", "'vault_launcher',true,now(),now(),now()+interval '1 day'"),
            // The launcher role without a bundle.
            ("tk_x", "", "'vault_launcher',true,now(),now()"),
            // A bundle key with another role.
            ("tkv_", ",bundle_id,expires_at", "'admin',true,now(),now(),'bundle_agent',now()+interval '1 day'"),
            // A bundle key also scoped to a project.
            ("tkv_", ",bundle_id,expires_at,project_id", "'vault_launcher',true,now(),now(),'bundle_agent',now()+interval '1 day',9961"),
            // No expiry, and more than 90 days.
            ("tkv_", ",bundle_id", "'vault_launcher',true,now(),now(),'bundle_agent'"),
            ("tkv_", ",bundle_id,expires_at", "'vault_launcher',true,now(),now(),'bundle_agent',now()+interval '91 days'"),
        ] {
            let error = refused(&db, &key(9962, prefix, columns, values)).await;
            assert!(error.contains("api_key_resource_scope"), "{error}");
        }

        // The key's consumer, link, session and grant.
        db.execute_unprepared(&agent_access(9961)).await.unwrap();
        // A link names one target, and only an API-key consumer.
        let error = refused(&db, "INSERT INTO access_vault_links(id,vault_id,sandbox_id,access_consumer_id) VALUES('link_both','vault_agent',9961,'consumer_api_key_9961')").await;
        assert!(error.contains("access_vault_link_target"), "{error}");
        db.execute_unprepared("INSERT INTO access_consumers(id,kind,sandbox_id) VALUES('consumer_sandbox_9961','sandbox',9961) ON CONFLICT DO NOTHING").await.unwrap();
        let error = refused(&db, "INSERT INTO access_vault_links(id,vault_id,access_consumer_id) VALUES('link_sandbox_consumer','vault_agent','consumer_sandbox_9961')").await;
        assert!(error.contains("access_vault_link_target"), "{error}");
        // Sandbox links still work.
        db.execute_unprepared("INSERT INTO access_vault_links(id,vault_id,sandbox_id) VALUES('link_sandbox','vault_agent',9961)").await.unwrap();

        // Sessions and grants keep consumer and sandbox consistent.
        for sql in [
            // An agent session with a sandbox.
            "INSERT INTO access_sessions(id,vault_id,link_id,legacy_project_link,bundle_id,bundle_name,bundle_version,consumer_kind,consumer_id,sandbox_id,created_by,consent,grant_ids,created_at,expires_at,access_consumer_id,agent_token_hash) VALUES('session_bad_a','vault_agent','link_agent_9961',false,'bundle_agent','Agent',1,'api_key','consumer_api_key_9961',9961,9961,'{}',ARRAY['grant_agent_9961'],now(),now()+interval '1 hour','consumer_api_key_9961',repeat('a',64))",
            // An agent session without a token hash.
            "INSERT INTO access_sessions(id,vault_id,link_id,legacy_project_link,bundle_id,bundle_name,bundle_version,consumer_kind,consumer_id,sandbox_id,created_by,consent,grant_ids,created_at,expires_at,access_consumer_id) VALUES('session_bad_b','vault_agent','link_agent_9961',false,'bundle_agent','Agent',1,'api_key','consumer_api_key_9961',NULL,9961,'{}',ARRAY['grant_agent_9961'],now(),now()+interval '1 hour','consumer_api_key_9961')",
            // A sandbox session with a token hash.
            "INSERT INTO access_sessions(id,vault_id,link_id,legacy_project_link,bundle_id,bundle_name,bundle_version,consumer_kind,consumer_id,sandbox_id,created_by,consent,grant_ids,created_at,expires_at,agent_token_hash) VALUES('session_bad_c','vault_agent','link_sandbox',false,'bundle_agent','Agent',1,'sandbox','sbx_agent_keys',9961,9961,'{}',ARRAY['grant_agent_9961'],now(),now()+interval '1 hour',repeat('a',64))",
            // Another kind.
            "INSERT INTO access_sessions(id,vault_id,link_id,legacy_project_link,bundle_id,bundle_name,bundle_version,consumer_kind,consumer_id,sandbox_id,created_by,consent,grant_ids,created_at,expires_at) VALUES('session_bad_d','vault_agent','link_sandbox',false,'bundle_agent','Agent',1,'other','sbx_agent_keys',9961,9961,'{}',ARRAY['grant_agent_9961'],now(),now()+interval '1 hour')",
        ] {
            let error = refused(&db, sql).await;
            // `access_sessions_consumer_matches` (ADR-131) or the new target check.
            assert!(error.contains("access_sessions_consumer_"), "{error}");
        }
        let error = refused(&db, "INSERT INTO access_grants(id,service_id,sandbox_id,service_version,policy_snapshot,created_by,expires_at) VALUES('grant_nobody','svc_agent',NULL,1,'{}',9961,now()+interval '1 hour')").await;
        assert!(error.contains("access_grants_consumer_target"), "{error}");

        // The previous binary sees only sandbox grants and writes only those.
        assert!(strings(&db, "SELECT id FROM sandbox_service_grants WHERE id='grant_agent_9961'").await.is_empty());
        let error = refused(&db, "INSERT INTO sandbox_service_grants(id,service_id,sandbox_id,service_version,policy_snapshot,created_by,expires_at) VALUES('grant_old_null','svc_agent',NULL,1,'{}',9961,now()+interval '1 hour')").await;
        // Refused by the grant's consumer check, and by the view's check option
        // for anything that check would let through.
        assert!(
            error.contains("access_grants_consumer_target") || error.contains("check option"),
            "{error}"
        );
        db.execute_unprepared("INSERT INTO sandbox_service_grants(id,service_id,sandbox_id,service_version,policy_snapshot,created_by,expires_at) VALUES('grant_old_sandbox','svc_agent',9961,1,'{}',9961,now()+interval '1 hour')").await.unwrap();
        assert_eq!(
            strings(&db, "SELECT access_consumer_id FROM access_grants WHERE id='grant_old_sandbox'").await,
            vec!["consumer_sandbox_9961".to_string()]
        );
        // A row the previous binary can see stays one it can see.
        let error = refused(&db, "UPDATE sandbox_service_grants SET sandbox_id=NULL WHERE id='grant_old_sandbox'").await;
        assert!(
            error.contains("access_grants_consumer_target") || error.contains("check option"),
            "{error}"
        );

        // Every NOT VALID constraint holds for the rows written so far.
        for (constraint, table) in VAULT_AGENT_CONSTRAINTS {
            db.execute_unprepared(&format!("ALTER TABLE {table} VALIDATE CONSTRAINT {constraint}"))
                .await
                .unwrap();
        }

        // Deactivating the key revokes its link, session and grant at once.
        db.execute_unprepared("UPDATE api_keys SET is_active=false WHERE id=9961").await.unwrap();
        let revoked = "SELECT concat_ws(',', \
             (SELECT revoked_at IS NOT NULL FROM access_vault_links WHERE id='link_agent_9961'), \
             (SELECT revoked_at IS NOT NULL FROM access_sessions WHERE id='session_agent_9961'), \
             (SELECT revoked_at IS NOT NULL FROM access_grants WHERE id='grant_agent_9961'))";
        assert_eq!(strings(&db, revoked).await, vec!["t,t,t".to_string()]);

        // Deleting a live key revokes, then removes, everything it reached.
        db.execute_unprepared(&agent_key(9963)).await.unwrap();
        db.execute_unprepared(&agent_access(9963)).await.unwrap();
        let error = Migration.down(&manager).await.unwrap_err().to_string();
        assert!(
            error.contains("2 bundle-scoped API keys, 2 agent sessions, 2 agent grants and 2 agent links exist"),
            "{error}"
        );
        // Renaming a key updates its attribution.
        db.execute_unprepared("UPDATE api_keys SET name='renamed agent' WHERE id=9963").await.unwrap();
        db.execute_unprepared("DELETE FROM api_keys WHERE id IN (9961,9963)").await.unwrap();
        let left = "SELECT concat_ws(',', \
             (SELECT count(*) FROM access_consumers WHERE kind='api_key'), \
             (SELECT count(*) FROM access_vault_links WHERE access_consumer_id IS NOT NULL), \
             (SELECT count(*) FROM access_sessions WHERE consumer_kind='api_key'), \
             (SELECT count(*) FROM access_grants WHERE sandbox_id IS NULL))";
        assert_eq!(strings(&db, left).await, vec!["0,0,0,0".to_string()]);
        // The access log can still say whose events they were.
        let attributions = "SELECT consumer_id || ' ' || name || ' ' || issued_by \
             FROM access_consumer_attributions ORDER BY 1";
        let kept = strings(&db, attributions).await;
        assert_eq!(kept.len(), 2, "{kept:?}");
        assert!(kept[1].starts_with("consumer_api_key_9963 renamed agent "), "{kept:?}");
        let error = Migration.down(&manager).await.unwrap_err().to_string();
        assert!(error.contains("2 agent keys are still named in the access log"), "{error}");
        db.execute_unprepared("DELETE FROM access_consumer_attributions").await.unwrap();

        // Down restores the previous schema, which refuses the new values.
        Migration.down(&manager).await.unwrap();
        let error = refused(&db, &agent_key(9964)).await;
        assert!(error.contains("bundle_id"), "{error}");
        let error = refused(&db, "INSERT INTO access_sessions(id,vault_id,link_id,legacy_project_link,bundle_id,bundle_name,bundle_version,consumer_kind,consumer_id,sandbox_id,created_by,consent,grant_ids,created_at,expires_at) VALUES('session_after_down','vault_agent','link_sandbox',false,'bundle_agent','Agent',1,'api_key','x',NULL,9961,'{}',ARRAY['grant_agent_9961'],now(),now()+interval '1 hour')").await;
        assert!(error.contains("null value") || error.contains("consumer_kind"), "{error}");
        db.execute_unprepared("INSERT INTO sandbox_service_grants(id,service_id,sandbox_id,service_version,policy_snapshot,created_by,expires_at) VALUES('grant_after_down','svc_agent',9961,1,'{}',9961,now()+interval '1 hour')").await.unwrap();

        // And up applies again over the restored schema.
        Migration.up(&manager).await.unwrap();
        db.execute_unprepared(&agent_key(9965)).await.unwrap();
        test.cleanup().await;
    }

    /// A key's issuer is whoever created it (`created_by_user_id`), falling
    /// back to its owner, and stays recorded through a rename and after the
    /// key is deleted.
    #[tokio::test]
    async fn the_issuer_is_the_creator_and_outlives_renames_and_deletion() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping agent key issuer attribution: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        db.execute_unprepared(FIXTURE).await.unwrap();
        db.execute_unprepared(
            "INSERT INTO users(id,name,email) VALUES(9962,'Creator','vault-agent-keys-creator@example.com')",
        )
        .await
        .unwrap();
        // Owned by 9961, created by 9962; and one with no creator recorded.
        db.execute_unprepared(&key(
            9971,
            "tkv_",
            ",bundle_id,expires_at,created_by_user_id",
            "'vault_launcher',true,now(),now(),'bundle_agent',now()+interval '30 days',9962",
        ))
        .await
        .unwrap();
        db.execute_unprepared(&agent_key(9972)).await.unwrap();
        let issuers = "SELECT consumer_id || ' ' || name || ' ' || issued_by \
             FROM access_consumer_attributions ORDER BY 1";
        assert_eq!(
            strings(&db, issuers).await,
            vec![
                "consumer_api_key_9971 Agent 9971 9962".to_string(),
                "consumer_api_key_9972 Agent 9972 9961".to_string(),
            ]
        );

        db.execute_unprepared("UPDATE api_keys SET name='renamed' WHERE id=9971")
            .await
            .unwrap();
        db.execute_unprepared("DELETE FROM api_keys WHERE id IN (9971,9972)")
            .await
            .unwrap();
        assert_eq!(
            strings(&db, issuers).await,
            vec![
                "consumer_api_key_9971 renamed 9962".to_string(),
                "consumer_api_key_9972 Agent 9972 9961".to_string(),
            ]
        );
        db.execute_unprepared("DELETE FROM access_consumer_attributions")
            .await
            .unwrap();
        test.cleanup().await;
    }

    /// The upgrade runs while the previous binary serves. A write there holds
    /// the grants, which the upgrade alters late, and then touches an API key,
    /// which it alters first.
    #[tokio::test]
    async fn the_upgrade_never_deadlocks_with_a_write_in_the_previous_binary() {
        use sea_orm::TransactionTrait;

        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping vault agent keys upgrade lock order: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        Migration.down(&SchemaManager::new(db.as_ref())).await.unwrap();

        let writer = db.begin().await.unwrap();
        writer
            .execute_unprepared("UPDATE access_grants SET id = id WHERE false")
            .await
            .unwrap();
        let upgrade = tokio::spawn({
            let db = db.clone();
            async move { Migration.up(&SchemaManager::new(db.as_ref())).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!upgrade.is_finished(), "the upgrade waits for the writer");
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            writer.execute_unprepared("UPDATE api_keys SET id = id WHERE false"),
        )
        .await
        .expect("the writer is not held up by a lock the upgrade took")
        .unwrap();
        writer.commit().await.unwrap();

        upgrade.await.unwrap().unwrap();
        test.cleanup().await;
    }

    /// Before its first step the upgrade holds every relation it touches, on a
    /// first run and on a rerun.
    #[tokio::test]
    async fn the_upgrade_locks_every_relation_it_touches_before_any_step() {
        use sea_orm::TransactionTrait;

        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping vault agent keys upgrade lock list: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        let held = |tx: sea_orm::DatabaseTransaction| async move {
            tx.execute_unprepared(&up_locks()).await.unwrap();
            let names = tx
                .query_all(Statement::from_string(
                    DbBackend::Postgres,
                    "SELECT c.relname::text AS name FROM pg_locks l JOIN pg_class c ON c.oid = l.relation \
                     WHERE l.pid = pg_backend_pid() AND l.mode = 'AccessExclusiveLock' AND l.granted",
                ))
                .await
                .unwrap()
                .iter()
                .map(|row| row.try_get::<String>("", "name").unwrap())
                .collect::<Vec<_>>();
            tx.rollback().await.unwrap();
            names
        };
        let first_run = [
            "api_keys",
            "access_bundles",
            "access_vault_links",
            "access_consumers",
            "access_sessions",
            "access_grants",
            "sandbox_service_grants",
        ];

        let rerun = held(db.begin().await.unwrap()).await;
        let missing: Vec<&str> = first_run
            .iter()
            .chain(["access_consumer_attributions"].iter())
            .copied()
            .filter(|name| !rerun.iter().any(|held| held == name))
            .collect();
        assert!(missing.is_empty(), "not locked on a rerun: {missing:?}");

        Migration.down(&SchemaManager::new(db.as_ref())).await.unwrap();
        let first = held(db.begin().await.unwrap()).await;
        let missing: Vec<&str> = first_run
            .iter()
            .copied()
            .filter(|name| !first.iter().any(|held| held == name))
            .collect();
        assert!(missing.is_empty(), "not locked on a first run: {missing:?}");
        test.cleanup().await;
    }

    #[tokio::test]
    async fn the_downgrade_never_deadlocks_with_a_key_revocation_under_way() {
        use sea_orm::TransactionTrait;

        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping vault agent keys downgrade lock order: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();

        // A write under way holds the grants, the last table the downgrade
        // locks, and then touches an API key, the first.
        let writer = db.begin().await.unwrap();
        writer
            .execute_unprepared("UPDATE access_grants SET id = id WHERE false")
            .await
            .unwrap();
        let downgrade = tokio::spawn({
            let db = db.clone();
            async move { Migration.down(&SchemaManager::new(db.as_ref())).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!downgrade.is_finished(), "the downgrade waits for the writer");
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            writer.execute_unprepared("UPDATE api_keys SET id = id WHERE false"),
        )
        .await
        .expect("the writer is not held up by a lock the downgrade took")
        .unwrap();
        writer.commit().await.unwrap();

        downgrade.await.unwrap().unwrap();
        test.cleanup().await;
    }

    #[tokio::test]
    async fn the_downgrade_locks_every_relation_it_touches_before_any_step() {
        use sea_orm::TransactionTrait;

        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping vault agent keys downgrade lock list: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        let tx = db.begin().await.unwrap();
        tx.execute_unprepared(DOWN_LOCKS).await.unwrap();
        let held = tx
            .query_all(Statement::from_string(
                DbBackend::Postgres,
                "SELECT c.relname::text AS name FROM pg_locks l JOIN pg_class c ON c.oid = l.relation \
                 WHERE l.pid = pg_backend_pid() AND l.mode = 'AccessExclusiveLock' AND l.granted",
            ))
            .await
            .unwrap()
            .iter()
            .map(|row| row.try_get::<String>("", "name").unwrap())
            .collect::<Vec<_>>();
        let missing: Vec<&&str> = DOWN_TOUCHES
            .iter()
            .filter(|name| !held.iter().any(|held| held == *name))
            .collect();
        assert!(missing.is_empty(), "not locked up front: {missing:?}");
        tx.rollback().await.unwrap();
        test.cleanup().await;
    }

    #[tokio::test]
    async fn the_downgrade_never_deadlocks_with_a_key_being_issued() {
        use sea_orm::TransactionTrait;

        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping vault agent keys downgrade referenced lock: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();

        // Issuing a key share-locks its bundle, then inserts the key. The
        // downgrade drops api_keys.bundle_id, whose foreign key needs a lock
        // on the bundles too.
        let issue = db.begin().await.unwrap();
        issue
            .execute_unprepared("SELECT id FROM access_bundles WHERE false FOR SHARE")
            .await
            .unwrap();
        let downgrade = tokio::spawn({
            let db = db.clone();
            async move { Migration.down(&SchemaManager::new(db.as_ref())).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!downgrade.is_finished(), "the downgrade waits for the issue");
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            issue.execute_unprepared("UPDATE api_keys SET id = id WHERE false"),
        )
        .await
        .expect("the issue is not held up by a lock the downgrade took")
        .unwrap();
        issue.commit().await.unwrap();

        downgrade.await.unwrap().unwrap();
        test.cleanup().await;
    }
}
