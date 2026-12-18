// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Phase 1 of ADR-131: the tables of the consolidated access data model,
//! added next to the current ones and kept in step with them by triggers.
//!
//! - `access_consumers`: one row per principal that can hold vault access.
//!   Only sandboxes exist today; every sandbox gets a row with the
//!   deterministic ID `consumer_sandbox_<id>`, so the current code (which
//!   knows nothing about this table) never has to write it.
//! - `access_service_revisions`: the policy and maximum lifetime of every
//!   service version. Backfilled with each service's current version, plus
//!   the older versions that existing grants copied into `policy_snapshot`
//!   (marked `recovered`, with an unknown maximum lifetime).
//! - `access_bundle_revisions` and `access_bundle_revision_services`: the
//!   name, lifetime and services of every bundle version. Backfilled with each
//!   bundle's current version, plus the older versions sessions were approved
//!   for, rebuilt from the session's bundle name and the services of its
//!   grants (marked `recovered`).
//! - `access_vault_services`: the current members of each vault, as rows
//!   instead of the `access_vaults.service_ids` array. `added_at` is unknown
//!   (null) for members that predate this migration.
//!
//! Nothing existing is altered and no existing row is rewritten, so the
//! previous binary keeps working against this schema. A version that changes
//! without the version number moving (only test fixtures and manual SQL do
//! this) amends its recorded revision; the strict "revisions never change"
//! rule arrives with the code that reads them (ADR-131, phase 2).
//!
//! `down` drops the tables. It refuses once a revision recorded after the
//! upgrade exists, because that history cannot be rebuilt.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &str = r#"
CREATE TABLE IF NOT EXISTS access_consumers (
 id text PRIMARY KEY,
 kind text NOT NULL,
 sandbox_id integer UNIQUE REFERENCES sandboxes(id) ON DELETE CASCADE,
 created_at timestamptz NOT NULL DEFAULT now(),
 CONSTRAINT access_consumer_target CHECK (kind = 'sandbox' AND sandbox_id IS NOT NULL),
 CONSTRAINT access_consumer_id CHECK (id = 'consumer_' || kind || '_' || sandbox_id)
);

CREATE TABLE IF NOT EXISTS access_service_revisions (
 service_id text NOT NULL REFERENCES sandbox_access_services(id) ON DELETE CASCADE,
 revision integer NOT NULL CHECK (revision > 0),
 policy jsonb NOT NULL,
 max_ttl_seconds integer,
 recovered boolean NOT NULL DEFAULT false,
 recorded_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY (service_id, revision),
 CONSTRAINT access_service_revision_lifetime CHECK (max_ttl_seconds IS NOT NULL OR recovered)
);

CREATE TABLE IF NOT EXISTS access_bundle_revisions (
 bundle_id text NOT NULL REFERENCES access_bundles(id) ON DELETE CASCADE,
 revision integer NOT NULL CHECK (revision > 0),
 vault_id text NOT NULL,
 name text NOT NULL,
 ttl_seconds integer,
 recovered boolean NOT NULL DEFAULT false,
 recorded_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY (bundle_id, revision),
 CONSTRAINT access_bundle_revision_lifetime CHECK (ttl_seconds IS NOT NULL OR recovered)
);
CREATE TABLE IF NOT EXISTS access_bundle_revision_services (
 bundle_id text NOT NULL,
 revision integer NOT NULL,
 service_id text NOT NULL,
 PRIMARY KEY (bundle_id, revision, service_id),
 FOREIGN KEY (bundle_id, revision) REFERENCES access_bundle_revisions(bundle_id, revision) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS access_bundle_revision_services_service
 ON access_bundle_revision_services(service_id);

CREATE TABLE IF NOT EXISTS access_vault_services (
 vault_id text NOT NULL REFERENCES access_vaults(id) ON DELETE CASCADE,
 service_id text NOT NULL,
 added_at timestamptz,
 PRIMARY KEY (vault_id, service_id)
);
CREATE INDEX IF NOT EXISTS access_vault_services_service ON access_vault_services(service_id);

CREATE OR REPLACE FUNCTION access_consumer_for_sandbox() RETURNS trigger
LANGUAGE plpgsql AS $$ BEGIN
 INSERT INTO access_consumers(id, kind, sandbox_id)
  VALUES ('consumer_sandbox_' || NEW.id, 'sandbox', NEW.id)
  ON CONFLICT DO NOTHING;
 RETURN NULL;
END $$;
DROP TRIGGER IF EXISTS access_consumer_for_sandbox ON sandboxes;
CREATE TRIGGER access_consumer_for_sandbox AFTER INSERT ON sandboxes
 FOR EACH ROW EXECUTE FUNCTION access_consumer_for_sandbox();

CREATE OR REPLACE FUNCTION access_service_record_revision() RETURNS trigger
LANGUAGE plpgsql AS $$ BEGIN
 INSERT INTO access_service_revisions(service_id, revision, policy, max_ttl_seconds)
  VALUES (NEW.id, NEW.version, NEW.policy, NEW.max_ttl_seconds)
  ON CONFLICT (service_id, revision) DO UPDATE
   SET policy = EXCLUDED.policy, max_ttl_seconds = EXCLUDED.max_ttl_seconds, recovered = false
   WHERE access_service_revisions.policy IS DISTINCT FROM EXCLUDED.policy
      OR access_service_revisions.max_ttl_seconds IS DISTINCT FROM EXCLUDED.max_ttl_seconds;
 RETURN NULL;
END $$;
DROP TRIGGER IF EXISTS access_service_revision_history ON sandbox_access_services;
CREATE TRIGGER access_service_revision_history
 AFTER INSERT OR UPDATE OF version, policy, max_ttl_seconds ON sandbox_access_services
 FOR EACH ROW EXECUTE FUNCTION access_service_record_revision();

CREATE OR REPLACE FUNCTION access_bundle_record_revision() RETURNS trigger
LANGUAGE plpgsql AS $$ BEGIN
 INSERT INTO access_bundle_revisions(bundle_id, revision, vault_id, name, ttl_seconds)
  VALUES (NEW.id, NEW.version, NEW.vault_id, NEW.name, NEW.ttl_seconds)
  ON CONFLICT (bundle_id, revision) DO UPDATE
   SET vault_id = EXCLUDED.vault_id, name = EXCLUDED.name,
       ttl_seconds = EXCLUDED.ttl_seconds, recovered = false;
 DELETE FROM access_bundle_revision_services
  WHERE bundle_id = NEW.id AND revision = NEW.version AND service_id <> ALL (NEW.service_ids);
 INSERT INTO access_bundle_revision_services(bundle_id, revision, service_id)
  SELECT NEW.id, NEW.version, service_id FROM unnest(NEW.service_ids) AS service_id
  ON CONFLICT DO NOTHING;
 RETURN NULL;
END $$;
DROP TRIGGER IF EXISTS access_bundle_revision_history ON access_bundles;
CREATE TRIGGER access_bundle_revision_history
 AFTER INSERT OR UPDATE OF version, vault_id, name, ttl_seconds, service_ids ON access_bundles
 FOR EACH ROW EXECUTE FUNCTION access_bundle_record_revision();

CREATE OR REPLACE FUNCTION access_vault_sync_services() RETURNS trigger
LANGUAGE plpgsql AS $$ BEGIN
 DELETE FROM access_vault_services
  WHERE vault_id = NEW.id AND service_id <> ALL (NEW.service_ids);
 INSERT INTO access_vault_services(vault_id, service_id, added_at)
  SELECT NEW.id, service_id, now() FROM unnest(NEW.service_ids) AS service_id
  ON CONFLICT DO NOTHING;
 RETURN NULL;
END $$;
DROP TRIGGER IF EXISTS access_vault_services_sync ON access_vaults;
CREATE TRIGGER access_vault_services_sync
 AFTER INSERT OR UPDATE OF service_ids ON access_vaults
 FOR EACH ROW EXECUTE FUNCTION access_vault_sync_services();

-- Backfill after the triggers exist: CREATE TRIGGER holds a lock that blocks
-- writers until this transaction commits, so no write falls between the two.
INSERT INTO access_consumers(id, kind, sandbox_id)
 SELECT 'consumer_sandbox_' || id, 'sandbox', id FROM sandboxes
 ON CONFLICT DO NOTHING;

INSERT INTO access_service_revisions(service_id, revision, policy, max_ttl_seconds, recorded_at)
 SELECT id, version, policy, max_ttl_seconds, updated_at FROM sandbox_access_services
 ON CONFLICT DO NOTHING;
INSERT INTO access_service_revisions(service_id, revision, policy, max_ttl_seconds, recovered, recorded_at)
 SELECT DISTINCT ON (g.service_id, g.service_version)
        g.service_id, g.service_version, g.policy_snapshot, NULL, true, g.created_at
 FROM sandbox_service_grants g
 JOIN sandbox_access_services s ON s.id = g.service_id
 WHERE g.service_version > 0 AND g.service_version < s.version
 ORDER BY g.service_id, g.service_version, g.created_at, g.id
 ON CONFLICT DO NOTHING;

INSERT INTO access_bundle_revisions(bundle_id, revision, vault_id, name, ttl_seconds, recorded_at)
 SELECT id, version, vault_id, name, ttl_seconds, updated_at FROM access_bundles
 ON CONFLICT DO NOTHING;
INSERT INTO access_bundle_revision_services(bundle_id, revision, service_id)
 SELECT b.id, b.version, service_id FROM access_bundles b, unnest(b.service_ids) AS service_id
 ON CONFLICT DO NOTHING;
INSERT INTO access_bundle_revisions(bundle_id, revision, vault_id, name, ttl_seconds, recovered, recorded_at)
 SELECT DISTINCT ON (s.bundle_id, s.bundle_version)
        s.bundle_id, s.bundle_version, s.vault_id, s.bundle_name, NULL, true, s.created_at
 FROM access_sessions s
 JOIN access_bundles b ON b.id = s.bundle_id
 WHERE s.bundle_version < b.version
 ORDER BY s.bundle_id, s.bundle_version, s.created_at, s.id
 ON CONFLICT DO NOTHING;
INSERT INTO access_bundle_revision_services(bundle_id, revision, service_id)
 SELECT DISTINCT r.bundle_id, r.revision, g.service_id
 FROM access_bundle_revisions r
 CROSS JOIN LATERAL (
  SELECT s.grant_ids FROM access_sessions s
  WHERE s.bundle_id = r.bundle_id AND s.bundle_version = r.revision
  ORDER BY s.created_at, s.id LIMIT 1
 ) first_session
 JOIN sandbox_service_grants g ON g.id = ANY (first_session.grant_ids)
 WHERE r.recovered
 ON CONFLICT DO NOTHING;

INSERT INTO access_vault_services(vault_id, service_id)
 SELECT v.id, service_id FROM access_vaults v, unnest(v.service_ids) AS service_id
 ON CONFLICT DO NOTHING;
"#;

const DOWN: &str = r#"
DO $$
DECLARE services_recorded bigint := 0; bundles_recorded bigint := 0;
BEGIN
 IF to_regclass('access_service_revisions') IS NOT NULL THEN
  SELECT count(*) INTO services_recorded FROM access_service_revisions r
   JOIN sandbox_access_services s ON s.id = r.service_id
   WHERE NOT r.recovered AND r.revision <> s.version;
 END IF;
 IF to_regclass('access_bundle_revisions') IS NOT NULL THEN
  SELECT count(*) INTO bundles_recorded FROM access_bundle_revisions r
   JOIN access_bundles b ON b.id = r.bundle_id
   WHERE NOT r.recovered AND r.revision <> b.version;
 END IF;
 IF services_recorded > 0 OR bundles_recorded > 0 THEN
  RAISE EXCEPTION 'Cannot downgrade the access data model foundation: % service and % bundle revisions were recorded since the upgrade and cannot be rebuilt', services_recorded, bundles_recorded;
 END IF;
END $$;
DROP TRIGGER IF EXISTS access_vault_services_sync ON access_vaults;
DROP TRIGGER IF EXISTS access_bundle_revision_history ON access_bundles;
DROP TRIGGER IF EXISTS access_service_revision_history ON sandbox_access_services;
DROP TRIGGER IF EXISTS access_consumer_for_sandbox ON sandboxes;
DROP FUNCTION IF EXISTS access_vault_sync_services();
DROP FUNCTION IF EXISTS access_bundle_record_revision();
DROP FUNCTION IF EXISTS access_service_record_revision();
DROP FUNCTION IF EXISTS access_consumer_for_sandbox();
DROP TABLE IF EXISTS access_vault_services;
DROP TABLE IF EXISTS access_bundle_revision_services;
DROP TABLE IF EXISTS access_bundle_revisions;
DROP TABLE IF EXISTS access_service_revisions;
DROP TABLE IF EXISTS access_consumers;
"#;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(UP).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(DOWN).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, DbBackend, Statement};

    /// Two sandboxes; a service at version 3 whose grants still carry
    /// versions 1 and 2; a bundle at version 2 with a session approved for
    /// version 1; a vault with two services.
    const PRE_UPGRADE: &str = r#"
INSERT INTO users(id,name,email) VALUES(9941,'Fixture','access-model-fixture@example.com');
INSERT INTO projects(id,name,repo_name,repo_owner,directory,main_branch,preset,slug,created_at,updated_at)
 VALUES(9941,'Fixture','repo','owner','/','main','nodejs','access-model-fixture',now(),now());
INSERT INTO sandboxes(id,public_id,name,user_id,project_id,status,backend) VALUES
 (9941,'sbx_model_one','One',9941,9941,'running','docker'),
 (9942,'sbx_model_two','Two',9941,9941,'running','docker');
INSERT INTO sandbox_access_services(id,project_id,name,policy,max_ttl_seconds,enabled,credential_encrypted,version) VALUES
 ('svc_one',9941,'One','{"v":3}',60,true,'encrypted-fixture',3),
 ('svc_two',9941,'Two','{"v":1}',120,true,'encrypted-fixture',1);
INSERT INTO access_vaults(id,project_id,name,service_ids) VALUES('vault_a',9941,'A',ARRAY['svc_one','svc_two']);
INSERT INTO access_bundles(id,project_id,vault_id,name,service_ids,ttl_seconds,version)
 VALUES('bundle_a',9941,'vault_a','A',ARRAY['svc_one'],60,2);
INSERT INTO sandbox_service_grants(id,project_id,service_id,sandbox_id,service_version,policy_snapshot,created_by,expires_at) VALUES
 ('grant_v1',9941,'svc_one',9941,1,'{"v":1}',9941,now()+interval '1 hour'),
 ('grant_v2',9941,'svc_one',9942,2,'{"v":2}',9941,now()+interval '1 hour');
INSERT INTO access_sessions(id,project_id,vault_id,bundle_id,bundle_name,bundle_version,consumer_kind,consumer_id,sandbox_id,created_by,consent,grant_ids,created_at,expires_at)
 VALUES('session_v1',9941,'vault_a','bundle_a','Old A',1,'sandbox','sbx_model_one',9941,9941,'{}',ARRAY['grant_v1'],now(),now()+interval '1 hour');
"#;

    async fn rows(db: &sea_orm::DatabaseConnection, sql: &str) -> Vec<String> {
        db.query_all(Statement::from_string(DbBackend::Postgres, sql))
            .await
            .unwrap()
            .iter()
            .map(|row| row.try_get_by_index::<String>(0).unwrap())
            .collect()
    }

    const SERVICE_REVISIONS: &str = "SELECT service_id || ' ' || revision || ' ' || policy::text || ' ' \
         || coalesce(max_ttl_seconds::text, '?') || ' ' || recovered::text \
         FROM access_service_revisions ORDER BY 1";
    const BUNDLE_REVISIONS: &str = "SELECT r.bundle_id || ' ' || r.revision || ' ' || r.name || ' ' \
         || coalesce(r.ttl_seconds::text, '?') || ' ' || r.recovered::text || ' ' \
         || coalesce((SELECT string_agg(service_id, ',' ORDER BY service_id) FROM access_bundle_revision_services s \
                      WHERE s.bundle_id = r.bundle_id AND s.revision = r.revision), '') \
         FROM access_bundle_revisions r ORDER BY 1";
    const VAULT_SERVICES: &str = "SELECT vault_id || ' ' || service_id || ' ' || (added_at IS NOT NULL)::text \
         FROM access_vault_services ORDER BY 1";
    const CONSUMERS: &str = "SELECT id FROM access_consumers WHERE sandbox_id >= 9941 ORDER BY 1";

    #[tokio::test]
    async fn existing_access_data_is_mirrored_and_kept_in_step() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model foundation: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        let manager = SchemaManager::new(db.as_ref());

        // Start from the schema before this migration, with existing data.
        // Agent keys and phase 2 reference these tables, so they come off first.
        super::super::m20261219_000001_vault_agent_keys::Migration
            .down(&manager)
            .await
            .unwrap();
        super::super::m20261218_000001_access_data_model_references::Migration
            .down(&manager)
            .await
            .unwrap();
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();
        Migration.up(&manager).await.unwrap();

        assert_eq!(
            rows(&db, CONSUMERS).await,
            ["consumer_sandbox_9941", "consumer_sandbox_9942"]
        );
        assert_eq!(
            rows(&db, SERVICE_REVISIONS).await,
            [
                r#"svc_one 1 {"v": 1} ? true"#,
                r#"svc_one 2 {"v": 2} ? true"#,
                r#"svc_one 3 {"v": 3} 60 false"#,
                r#"svc_two 1 {"v": 1} 120 false"#,
            ]
        );
        assert_eq!(
            rows(&db, BUNDLE_REVISIONS).await,
            [
                "bundle_a 1 Old A ? true svc_one",
                "bundle_a 2 A 60 false svc_one",
            ]
        );
        assert_eq!(
            rows(&db, VAULT_SERVICES).await,
            ["vault_a svc_one false", "vault_a svc_two false"]
        );

        // Nothing has been recorded since the upgrade, so it can be undone
        // and redone with the same result.
        Migration.down(&manager).await.unwrap();
        Migration.up(&manager).await.unwrap();
        assert_eq!(rows(&db, BUNDLE_REVISIONS).await.len(), 2);

        // New sandboxes become consumers, deleted ones stop being.
        db.execute_unprepared(
            "INSERT INTO sandboxes(id,public_id,name,user_id,project_id,status,backend) \
             VALUES (9943,'sbx_model_three','Three',9941,9941,'running','docker'); \
             DELETE FROM sandboxes WHERE id = 9942",
        )
        .await
        .unwrap();
        assert_eq!(
            rows(&db, CONSUMERS).await,
            ["consumer_sandbox_9941", "consumer_sandbox_9943"]
        );

        // Edits through the service code always move the version: each one
        // is a new revision and leaves the earlier ones as they were.
        db.execute_unprepared(
            r#"UPDATE sandbox_access_services SET policy='{"v":4}', version=4 WHERE id='svc_one';
               UPDATE access_bundles SET service_ids=ARRAY['svc_one','svc_two'], version=3 WHERE id='bundle_a';
               UPDATE access_vaults SET service_ids=ARRAY['svc_two','svc_three'] WHERE id='vault_a'"#,
        )
        .await
        .unwrap();
        let services = rows(&db, SERVICE_REVISIONS).await;
        assert!(services.contains(&r#"svc_one 3 {"v": 3} 60 false"#.to_string()));
        assert!(services.contains(&r#"svc_one 4 {"v": 4} 60 false"#.to_string()));
        assert_eq!(
            rows(&db, BUNDLE_REVISIONS).await,
            [
                "bundle_a 1 Old A ? true svc_one",
                "bundle_a 2 A 60 false svc_one",
                "bundle_a 3 A 60 false svc_one,svc_two",
            ]
        );
        assert_eq!(
            rows(&db, VAULT_SERVICES).await,
            ["vault_a svc_three true", "vault_a svc_two false"]
        );

        // A change that does not move the version amends that revision.
        db.execute_unprepared("UPDATE access_bundles SET name='Renamed', service_ids=ARRAY['svc_two'] WHERE id='bundle_a'")
            .await
            .unwrap();
        assert_eq!(
            rows(&db, BUNDLE_REVISIONS).await[2],
            "bundle_a 3 Renamed 60 false svc_two"
        );

        // Revisions recorded since the upgrade cannot be rebuilt.
        let refused = Migration.down(&manager).await.unwrap_err().to_string();
        assert!(
            refused.contains("1 service and 1 bundle revisions were recorded"),
            "{refused}"
        );

        test.cleanup().await;
    }
}
