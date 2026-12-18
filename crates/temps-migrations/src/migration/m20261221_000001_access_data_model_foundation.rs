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
//! `down` drops the tables. It refuses when `up` could not rebuild what it
//! would drop: a revision or a vault membership recorded after the upgrade
//! (a membership's `added_at` would be lost); a recovered revision
//! whose source grant or session is gone (a sandbox deletion cascades its
//! grants away) or no longer matches; or a vault whose membership rows no
//! longer match its `service_ids`.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// Every relation `UP` creates a trigger on, drops one from, or points a new
/// foreign key at, and the tables it creates (present on a rerun).
const UP_RELATIONS: &str = "'sandboxes','sandbox_access_services','access_bundles','access_vaults',\
     'access_consumers','access_service_revisions','access_bundle_revisions',\
     'access_bundle_revision_services','access_vault_services'";

/// The relations the series' later migrations in this binary take, each
/// migration's list as it declares it. An upgrade applies every pending
/// migration in one transaction, so a later migration would otherwise lock
/// them while this one's locks are still held: a request of the previous
/// binary holding one of them and waiting on one of these could never let
/// it go, and the later migration would give up after its retries and roll
/// the whole upgrade back. Taking them here, with the rest, keeps the
/// upgrade's locks all at once or none. A binary with no later migration of
/// the series takes only this one's.
const LATER_IN_SERIES: &[&str] = &[
    super::m20261221_000002_access_data_model_references::UP_RELATIONS,
    super::m20261221_000003_vault_agent_keys::UP_RELATIONS,
];

/// The upgrade's locks, taken before any of its steps. The upgrade runs while
/// the previous binary still serves; `DROP TRIGGER` takes each table in
/// `ACCESS EXCLUSIVE` mode, and one taken while it waited for the next could
/// deadlock with a write that holds the next and then touches the first.
/// Postgres would fail one of the two. So every relation is taken at once
/// or not at all, and a failed attempt rolls back to the savepoint,
/// releasing what it took, and is retried.
fn up_locks() -> String {
    lock_up_relations(300)
}

/// [`up_locks`] with a given number of attempts, 100 ms apart. When none
/// succeeds the error names every relation it tried to take, since any one
/// of them, held by the previous binary, fails the whole attempt.
fn lock_up_relations(attempts_allowed: u32) -> String {
    let seconds = f64::from(attempts_allowed) / 10.0;
    let relations = std::iter::once(UP_RELATIONS)
        .chain(LATER_IN_SERIES.iter().copied())
        .collect::<Vec<_>>()
        .join(",");
    format!(
        r#"
DO $$
DECLARE
 attempts integer := 0;
 relations text;
BEGIN
 SELECT string_agg(DISTINCT quote_ident(name), ', ') INTO relations
  FROM unnest(ARRAY[{relations}]) AS name WHERE to_regclass(name) IS NOT NULL;
 LOOP
  BEGIN
   EXECUTE 'LOCK TABLE ' || relations || ' IN ACCESS EXCLUSIVE MODE NOWAIT';
   RETURN;
  EXCEPTION WHEN lock_not_available THEN
   attempts := attempts + 1;
   IF attempts >= {attempts_allowed} THEN
    RAISE EXCEPTION 'cannot upgrade to the access data model foundation: one of the tables % was still in use after {seconds} seconds; run the upgrade again when the previous Temps process is idle or stopped', relations;
   END IF;
   PERFORM pg_sleep(0.1);
  END;
 END LOOP;
END $$;
"#
    )
}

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
 INSERT INTO access_consumers(id, kind, sandbox_id, created_at)
  VALUES ('consumer_sandbox_' || NEW.id, 'sandbox', NEW.id, NEW.created_at)
  ON CONFLICT DO NOTHING;
 RETURN NULL;
END $$;
DROP TRIGGER IF EXISTS access_consumer_for_sandbox ON sandboxes;
CREATE TRIGGER access_consumer_for_sandbox AFTER INSERT ON sandboxes
 FOR EACH ROW EXECUTE FUNCTION access_consumer_for_sandbox();

-- A revision is dated by its row's `updated_at`, which the backfill below
-- also uses, so a downgrade and upgrade rebuild the same date.
CREATE OR REPLACE FUNCTION access_service_record_revision() RETURNS trigger
LANGUAGE plpgsql AS $$ BEGIN
 INSERT INTO access_service_revisions(service_id, revision, policy, max_ttl_seconds, recorded_at)
  VALUES (NEW.id, NEW.version, NEW.policy, NEW.max_ttl_seconds, NEW.updated_at)
  ON CONFLICT (service_id, revision) DO UPDATE
   SET policy = EXCLUDED.policy, max_ttl_seconds = EXCLUDED.max_ttl_seconds, recovered = false,
       recorded_at = EXCLUDED.recorded_at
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
 INSERT INTO access_bundle_revisions(bundle_id, revision, vault_id, name, ttl_seconds, recorded_at)
  VALUES (NEW.id, NEW.version, NEW.vault_id, NEW.name, NEW.ttl_seconds, NEW.updated_at)
  ON CONFLICT (bundle_id, revision) DO UPDATE
   SET vault_id = EXCLUDED.vault_id, name = EXCLUDED.name,
       ttl_seconds = EXCLUDED.ttl_seconds, recovered = false, recorded_at = EXCLUDED.recorded_at;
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
INSERT INTO access_consumers(id, kind, sandbox_id, created_at)
 SELECT 'consumer_sandbox_' || id, 'sandbox', id, created_at FROM sandboxes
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
-- Writes to these tables (and the cascades and triggers they fire) are what
-- the checks below read. Hold them off until the tables are dropped, so a
-- sandbox deleted or a service edited mid-downgrade cannot slip in between
-- a check that passed and the drop that loses what it would have refused.
-- Every table the steps below read, alter or drop is locked, in the mode the
-- strongest of them needs, all at once or not at all: waiting for one while
-- holding another (or for a stronger lock on one already held) could
-- deadlock with a writer that holds the first and wants the second, and
-- Postgres would fail one of the two. A failed attempt rolls back to the
-- savepoint, which releases what it took, and is retried.
DO $$
DECLARE
 attempts integer := 0;
BEGIN
 LOOP
  BEGIN
   LOCK TABLE sandboxes, sandbox_access_services, sandbox_service_grants,
    access_vaults, access_bundles, access_sessions, access_consumers,
    access_service_revisions, access_bundle_revisions,
    access_bundle_revision_services, access_vault_services
    IN ACCESS EXCLUSIVE MODE NOWAIT;
   RETURN;
  EXCEPTION WHEN lock_not_available THEN
   attempts := attempts + 1;
   IF attempts >= 300 THEN
    RAISE EXCEPTION 'cannot downgrade the access data model: sandboxes, access services, grants, vaults, bundles or sessions were still being written after 30 seconds; stop every Temps process using this database and run the downgrade again';
   END IF;
   PERFORM pg_sleep(0.1);
  END;
 END LOOP;
END $$;
DO $$
DECLARE
 services_recorded bigint := 0; bundles_recorded bigint := 0; memberships_recorded bigint := 0;
 services_lost bigint := 0; bundles_lost bigint := 0; vaults_lost bigint := 0;
BEGIN
 IF to_regclass('access_service_revisions') IS NOT NULL THEN
  SELECT count(*) INTO services_recorded FROM access_service_revisions r
   JOIN sandbox_access_services s ON s.id = r.service_id
   WHERE NOT r.recovered AND r.revision <> s.version;
  -- `up` recovers a revision from its earliest grant's snapshot.
  -- Its date is that grant's, so a later grant with the same snapshot
  -- would rebuild it with a different one.
  SELECT count(*) INTO services_lost FROM access_service_revisions r
   LEFT JOIN LATERAL (
    SELECT g.policy_snapshot, g.created_at FROM sandbox_service_grants g
    JOIN sandbox_access_services s ON s.id = g.service_id
    WHERE g.service_id = r.service_id AND g.service_version = r.revision
      AND g.service_version < s.version
    ORDER BY g.created_at, g.id LIMIT 1) first_grant ON true
   WHERE r.recovered AND (
    first_grant.policy_snapshot IS DISTINCT FROM r.policy
    OR first_grant.created_at IS DISTINCT FROM r.recorded_at);
 END IF;
 IF to_regclass('access_bundle_revisions') IS NOT NULL THEN
  SELECT count(*) INTO bundles_recorded FROM access_bundle_revisions r
   JOIN access_bundles b ON b.id = r.bundle_id
   WHERE NOT r.recovered AND r.revision <> b.version;
  -- `up` recovers a revision from its earliest session: its name, vault,
  -- date, and the services of that session's grants.
  SELECT count(*) INTO bundles_lost FROM access_bundle_revisions r
   JOIN access_bundles b ON b.id = r.bundle_id
   LEFT JOIN LATERAL (
    SELECT s.bundle_name, s.vault_id, s.grant_ids, s.created_at FROM access_sessions s
    WHERE s.bundle_id = r.bundle_id AND s.bundle_version = r.revision
      AND s.bundle_version < b.version
    ORDER BY s.created_at, s.id LIMIT 1) first_session ON true
   WHERE r.recovered AND (
    first_session.grant_ids IS NULL
    OR first_session.bundle_name IS DISTINCT FROM r.name
    OR first_session.vault_id IS DISTINCT FROM r.vault_id
    OR first_session.created_at IS DISTINCT FROM r.recorded_at
    OR ARRAY(SELECT DISTINCT g.service_id FROM sandbox_service_grants g
             WHERE g.id = ANY (first_session.grant_ids) ORDER BY 1)
       IS DISTINCT FROM
       ARRAY(SELECT m.service_id FROM access_bundle_revision_services m
             WHERE m.bundle_id = r.bundle_id AND m.revision = r.revision ORDER BY 1));
 END IF;
 IF to_regclass('access_vault_services') IS NOT NULL THEN
  -- `up` cannot know when a member joined: only memberships that predate
  -- the upgrade have no `added_at`.
  SELECT count(*) INTO memberships_recorded FROM access_vault_services
   WHERE added_at IS NOT NULL;
  SELECT count(*) INTO vaults_lost FROM access_vaults v
   WHERE ARRAY(SELECT DISTINCT x FROM unnest(v.service_ids) AS x ORDER BY 1)
     IS DISTINCT FROM
     ARRAY(SELECT m.service_id FROM access_vault_services m WHERE m.vault_id = v.id ORDER BY 1);
 END IF;
 IF services_recorded > 0 OR bundles_recorded > 0 OR memberships_recorded > 0 THEN
  RAISE EXCEPTION 'Cannot downgrade the access data model foundation: % service revisions, % bundle revisions and % vault memberships were recorded since the upgrade and cannot be rebuilt', services_recorded, bundles_recorded, memberships_recorded;
 END IF;
 IF services_lost > 0 OR bundles_lost > 0 OR vaults_lost > 0 THEN
  RAISE EXCEPTION 'Cannot downgrade the access data model foundation: % service and % bundle revisions recovered at the upgrade, and the membership of % vaults, no longer match the grants, sessions and vaults they were rebuilt from', services_lost, bundles_lost, vaults_lost;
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
        let sql = format!("{}{UP}", up_locks());
        manager.get_connection().execute_unprepared(&sql).await?;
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
    const CONSUMER_DATES: &str = "SELECT c.id || ' ' || c.created_at::text FROM access_consumers c \
         WHERE c.sandbox_id >= 9941 ORDER BY 1";
    /// Sandbox consumers not dated by their sandbox's creation.
    const CONSUMERS_MISDATED: &str = "SELECT c.id FROM access_consumers c \
         JOIN sandboxes s ON s.id = c.sandbox_id WHERE c.created_at IS DISTINCT FROM s.created_at";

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
        super::super::m20261221_000003_vault_agent_keys::Migration
            .down(&manager)
            .await
            .unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration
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
        assert_eq!(rows(&db, CONSUMERS_MISDATED).await, Vec::<String>::new());
        let consumer_dates = rows(&db, CONSUMER_DATES).await;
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
        assert_eq!(rows(&db, CONSUMER_DATES).await, consumer_dates);

        // New sandboxes become consumers, deleted ones stop being.
        db.execute_unprepared(
            "INSERT INTO sandboxes(id,public_id,name,user_id,project_id,status,backend,created_at) \
             VALUES (9943,'sbx_model_three','Three',9941,9941,'running','docker','2026-01-02T03:04:05Z'); \
             DELETE FROM sandboxes WHERE id = 9942",
        )
        .await
        .unwrap();
        assert_eq!(
            rows(&db, CONSUMERS).await,
            ["consumer_sandbox_9941", "consumer_sandbox_9943"]
        );
        assert_eq!(rows(&db, CONSUMERS_MISDATED).await, Vec::<String>::new());

        // Deleting sandbox 9942 took grant_v2 with it, the only source of
        // the recovered svc_one revision 2: a downgrade would lose it.
        let refused = Migration.down(&manager).await.unwrap_err().to_string();
        assert!(
            refused.contains("1 service and 0 bundle revisions recovered at the upgrade, and the membership of 0 vaults"),
            "{refused}"
        );
        assert_eq!(rows(&db, SERVICE_REVISIONS).await.len(), 4, "nothing was dropped");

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
            refused.contains(
                "1 service revisions, 1 bundle revisions and 1 vault memberships were recorded"
            ),
            "{refused}"
        );

        test.cleanup().await;
    }

    /// A recovered bundle revision whose session or grants are gone, and a
    /// vault whose membership rows disagree with its array, are refused.
    #[tokio::test]
    async fn recovered_bundle_history_and_membership_that_cannot_be_rebuilt_are_refused() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model downgrade: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        let manager = SchemaManager::new(db.as_ref());
        super::super::m20261221_000003_vault_agent_keys::Migration
            .down(&manager)
            .await
            .unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration
            .down(&manager)
            .await
            .unwrap();
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();
        Migration.up(&manager).await.unwrap();

        // The grant of the session bundle_a revision 1 was rebuilt from goes:
        // that revision's services, and svc_one revision 1, are lost.
        db.execute_unprepared("DELETE FROM sandbox_service_grants WHERE id = 'grant_v1'")
            .await
            .unwrap();
        let refused = Migration.down(&manager).await.unwrap_err().to_string();
        assert!(
            refused.contains("1 service and 1 bundle revisions recovered at the upgrade"),
            "{refused}"
        );

        // The session itself goes: the revision cannot be rebuilt at all.
        db.execute_unprepared("DELETE FROM access_sessions WHERE id = 'session_v1'")
            .await
            .unwrap();
        let refused = Migration.down(&manager).await.unwrap_err().to_string();
        assert!(refused.contains("1 bundle revisions recovered"), "{refused}");

        // Membership rows written outside the array (by newer code) cannot be
        // rebuilt from it either.
        db.execute_unprepared(
            "DELETE FROM access_bundle_revisions WHERE recovered; \
             DELETE FROM access_service_revisions WHERE recovered; \
             INSERT INTO access_vault_services(vault_id, service_id) VALUES ('vault_a', 'svc_three')",
        )
        .await
        .unwrap();
        let refused = Migration.down(&manager).await.unwrap_err().to_string();
        assert!(refused.contains("the membership of 1 vaults"), "{refused}");

        // Back in step, the downgrade goes through.
        db.execute_unprepared("DELETE FROM access_vault_services WHERE service_id = 'svc_three'")
            .await
            .unwrap();
        Migration.down(&manager).await.unwrap();
        test.cleanup().await;
    }

    /// A vault member added after the upgrade carries when it joined, which
    /// a downgrade and a new upgrade would replace with "unknown".
    #[tokio::test]
    async fn a_membership_added_since_the_upgrade_is_not_dropped() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model membership downgrade: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        let manager = SchemaManager::new(db.as_ref());
        super::super::m20261221_000003_vault_agent_keys::Migration
            .down(&manager)
            .await
            .unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration
            .down(&manager)
            .await
            .unwrap();
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();
        Migration.up(&manager).await.unwrap();

        db.execute_unprepared(
            "UPDATE access_vaults SET service_ids = ARRAY['svc_one','svc_two','svc_three'] WHERE id = 'vault_a'",
        )
        .await
        .unwrap();
        let refused = Migration.down(&manager).await.unwrap_err().to_string();
        assert!(
            refused.contains(
                "0 service revisions, 0 bundle revisions and 1 vault memberships were recorded"
            ),
            "{refused}"
        );
        assert_eq!(
            rows(&db, VAULT_SERVICES).await,
            [
                "vault_a svc_one false",
                "vault_a svc_three true",
                "vault_a svc_two false"
            ]
        );
        test.cleanup().await;
    }

    /// A sandbox deleted while the downgrade runs is either seen by its
    /// checks or waits for the downgrade to finish: never deleted between a
    /// check that passed and the drop.
    #[tokio::test]
    async fn a_deletion_racing_the_downgrade_is_seen_by_its_checks() {
        use sea_orm::TransactionTrait;

        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model concurrent downgrade: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        let manager = SchemaManager::new(db.as_ref());
        super::super::m20261221_000003_vault_agent_keys::Migration
            .down(&manager)
            .await
            .unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration
            .down(&manager)
            .await
            .unwrap();
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();
        Migration.up(&manager).await.unwrap();

        // Sandbox 9942 holds grant_v2, the only source of the recovered
        // svc_one revision 2. Its deletion is under way, not yet committed.
        let deletion = db.begin().await.unwrap();
        deletion
            .execute_unprepared("DELETE FROM sandboxes WHERE id = 9942")
            .await
            .unwrap();
        let downgrade = tokio::spawn({
            let db = db.clone();
            async move {
                let manager = SchemaManager::new(db.as_ref());
                Migration.down(&manager).await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(!downgrade.is_finished(), "the downgrade waits for the deletion");
        deletion.commit().await.unwrap();

        let refused = downgrade.await.unwrap().unwrap_err().to_string();
        assert!(
            refused.contains("1 service and 0 bundle revisions recovered at the upgrade"),
            "{refused}"
        );
        assert_eq!(rows(&db, SERVICE_REVISIONS).await.len(), 4, "nothing was dropped");
        test.cleanup().await;
    }

    /// The earliest source of a recovered revision is gone, but a later one
    /// with the same content remains: `up` would rebuild the revision with
    /// that later date, so the date it holds would be lost.
    #[tokio::test]
    async fn a_recovered_revision_whose_date_cannot_be_rebuilt_is_refused() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model recovered dates: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        let manager = SchemaManager::new(db.as_ref());
        super::super::m20261221_000003_vault_agent_keys::Migration
            .down(&manager)
            .await
            .unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration
            .down(&manager)
            .await
            .unwrap();
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();
        Migration.up(&manager).await.unwrap();

        db.execute_unprepared(
            "INSERT INTO sandbox_service_grants(id,project_id,service_id,sandbox_id,service_version,policy_snapshot,created_by,expires_at,created_at) \
             VALUES('grant_v2_later',9941,'svc_one',9941,2,'{\"v\":2}',9941,now()+interval '1 hour',now()+interval '1 minute'); \
             DELETE FROM sandboxes WHERE id = 9942; \
             INSERT INTO access_sessions(id,project_id,vault_id,bundle_id,bundle_name,bundle_version,consumer_kind,consumer_id,sandbox_id,created_by,consent,grant_ids,created_at,expires_at) \
             VALUES('session_v1_later',9941,'vault_a','bundle_a','Old A',1,'sandbox','sbx_model_one',9941,9941,'{}',ARRAY['grant_v1'],now()+interval '1 minute',now()+interval '1 hour'); \
             DELETE FROM access_sessions WHERE id = 'session_v1';",
        )
        .await
        .unwrap();
        let refused = Migration.down(&manager).await.unwrap_err().to_string();
        assert!(
            refused.contains("1 service and 1 bundle revisions recovered at the upgrade"),
            "{refused}"
        );
        assert_eq!(rows(&db, SERVICE_REVISIONS).await.len(), 4, "nothing was dropped");
        test.cleanup().await;
    }

    /// A revision recorded after the upgrade is dated by its row's save, the
    /// date the backfill gives it, so a downgrade and upgrade keep it.
    #[tokio::test]
    async fn a_revision_recorded_after_the_upgrade_keeps_its_date_through_a_rollback() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model revision dates: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        let manager = SchemaManager::new(db.as_ref());
        super::super::m20261221_000003_vault_agent_keys::Migration
            .down(&manager)
            .await
            .unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration
            .down(&manager)
            .await
            .unwrap();
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();
        Migration.up(&manager).await.unwrap();

        // Rows saved as the service code saves them, with their own
        // `updated_at`, here well before the transaction's start.
        db.execute_unprepared(
            r#"INSERT INTO sandbox_access_services(id,project_id,name,policy,max_ttl_seconds,enabled,credential_encrypted,version,updated_at)
                 VALUES ('svc_dated',9941,'Dated','{"v":1}',60,true,'encrypted-fixture',1,'2026-01-02T03:04:05Z');
               INSERT INTO access_bundles(id,project_id,vault_id,name,service_ids,ttl_seconds,version,updated_at)
                 VALUES ('bundle_dated',9941,'vault_a','Dated',ARRAY['svc_two'],60,1,'2026-01-02T03:04:06Z')"#,
        )
        .await
        .unwrap();
        const DATES: &str = "SELECT 'service ' || recorded_at::text FROM access_service_revisions \
             WHERE service_id = 'svc_dated' \
             UNION ALL SELECT 'bundle ' || recorded_at::text FROM access_bundle_revisions \
             WHERE bundle_id = 'bundle_dated' ORDER BY 1";
        let recorded = rows(&db, DATES).await;
        assert_eq!(
            recorded,
            ["bundle 2026-01-02 03:04:06+00", "service 2026-01-02 03:04:05+00"]
        );

        Migration.down(&manager).await.unwrap();
        Migration.up(&manager).await.unwrap();
        assert_eq!(rows(&db, DATES).await, recorded);
        test.cleanup().await;
    }

    /// The upgrade runs while the previous binary serves. A write there holds
    /// a vault, the last table the upgrade takes, and then touches a sandbox,
    /// the first.
    #[tokio::test]
    async fn the_upgrade_never_deadlocks_with_a_write_in_the_previous_binary() {
        use sea_orm::TransactionTrait;

        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model upgrade lock order: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        super::super::m20261221_000003_vault_agent_keys::Migration
            .down(&SchemaManager::new(db.as_ref()))
            .await
            .unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration
            .down(&SchemaManager::new(db.as_ref()))
            .await
            .unwrap();
        Migration.down(&SchemaManager::new(db.as_ref())).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();

        let writer = db.begin().await.unwrap();
        writer
            .execute_unprepared("UPDATE access_vaults SET name = name WHERE id = 'vault_a'")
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
            writer.execute_unprepared("UPDATE sandboxes SET name = name WHERE id = 9941"),
        )
        .await
        .expect("the writer is not held up by a lock the upgrade took")
        .unwrap();
        writer.commit().await.unwrap();

        upgrade.await.unwrap().unwrap();
        assert_eq!(rows(&db, CONSUMERS).await.len(), 2);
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
            eprintln!("Skipping access data model upgrade lock list: database unavailable");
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
                    "SELECT c.relname::text FROM pg_locks l JOIN pg_class c ON c.oid = l.relation \
                     WHERE l.pid = pg_backend_pid() AND l.mode = 'AccessExclusiveLock' AND l.granted",
                ))
                .await
                .unwrap()
                .iter()
                .map(|row| row.try_get_by_index::<String>(0).unwrap())
                .collect::<Vec<_>>();
            tx.rollback().await.unwrap();
            names
        };
        let existing = [
            "sandboxes",
            "sandbox_access_services",
            "access_bundles",
            "access_vaults",
        ];
        let created = [
            "access_consumers",
            "access_service_revisions",
            "access_bundle_revisions",
            "access_bundle_revision_services",
            "access_vault_services",
        ];

        let rerun = held(db.begin().await.unwrap()).await;
        let missing: Vec<&str> = existing
            .iter()
            .chain(created.iter())
            .copied()
            .filter(|name| !rerun.iter().any(|held| held == name))
            .collect();
        assert!(missing.is_empty(), "not locked on a rerun: {missing:?}");
        let later_takes_api_keys = LATER_IN_SERIES
            .iter()
            .any(|list| list.contains("'api_keys'"));
        assert_eq!(
            rerun.iter().any(|held| held == "api_keys"),
            later_takes_api_keys,
            "API keys are locked only for a later migration of the series in this binary: {rerun:?}"
        );

        super::super::m20261221_000003_vault_agent_keys::Migration
            .down(&SchemaManager::new(db.as_ref()))
            .await
            .unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration
            .down(&SchemaManager::new(db.as_ref()))
            .await
            .unwrap();
        Migration.down(&SchemaManager::new(db.as_ref())).await.unwrap();
        let first = held(db.begin().await.unwrap()).await;
        let missing: Vec<&str> = existing
            .iter()
            .copied()
            .filter(|name| !first.iter().any(|held| held == name))
            .collect();
        assert!(missing.is_empty(), "not locked on a first run: {missing:?}");
        test.cleanup().await;
    }

    /// A table held past the retries fails the upgrade with an error that
    /// names every table it tried to take.
    #[tokio::test]
    async fn the_upgrade_names_the_tables_it_could_not_lock() {
        use sea_orm::TransactionTrait;

        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model upgrade lock error: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        let holder = db.begin().await.unwrap();
        holder
            .execute_unprepared("LOCK TABLE access_vaults IN ROW EXCLUSIVE MODE")
            .await
            .unwrap();

        let upgrade = db.begin().await.unwrap();
        let error = upgrade
            .execute_unprepared(&lock_up_relations(1))
            .await
            .expect_err("access_vaults is held, so the lock cannot be taken")
            .to_string();
        upgrade.rollback().await.unwrap();
        holder.rollback().await.unwrap();

        assert!(error.contains("still in use after 0.1 seconds"), "{error}");
        for table in ["access_vaults", "access_bundles", "sandboxes"] {
            assert!(error.contains(table), "{table} missing from: {error}");
        }
        test.cleanup().await;
    }

    #[tokio::test]
    async fn the_downgrade_never_deadlocks_with_a_writer_holding_one_of_its_tables() {
        use sea_orm::TransactionTrait;

        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model downgrade lock order: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        let manager = SchemaManager::new(db.as_ref());
        super::super::m20261221_000003_vault_agent_keys::Migration
            .down(&manager)
            .await
            .unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration
            .down(&manager)
            .await
            .unwrap();
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();
        Migration.up(&manager).await.unwrap();

        // An approval under way has written a session and is about to touch
        // a sandbox: the last table the downgrade locks, then the first.
        let writer = db.begin().await.unwrap();
        writer
            .execute_unprepared("UPDATE access_sessions SET id = id WHERE false")
            .await
            .unwrap();
        let downgrade = tokio::spawn({
            let db = db.clone();
            async move {
                let manager = SchemaManager::new(db.as_ref());
                Migration.down(&manager).await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!downgrade.is_finished(), "the downgrade waits for the writer");
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            writer.execute_unprepared("UPDATE sandboxes SET id = id WHERE false"),
        )
        .await
        .expect("the writer is not held up by a lock the downgrade took")
        .unwrap();
        writer.commit().await.unwrap();

        downgrade.await.unwrap().unwrap();
        test.cleanup().await;
    }

    #[tokio::test]
    async fn the_downgrade_never_deadlocks_with_a_writer_that_locked_a_row_first() {
        use sea_orm::TransactionTrait;

        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model downgrade lock upgrade: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        let manager = SchemaManager::new(db.as_ref());
        super::super::m20261221_000003_vault_agent_keys::Migration
            .down(&manager)
            .await
            .unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration
            .down(&manager)
            .await
            .unwrap();
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();
        Migration.up(&manager).await.unwrap();

        // A sandbox change locks its row, then writes it. The downgrade
        // must not take a lock that lets the row lock in and then wait for
        // a stronger one while holding off the write.
        let writer = db.begin().await.unwrap();
        writer
            .execute_unprepared("SELECT id FROM sandboxes WHERE id = 9941 FOR UPDATE")
            .await
            .unwrap();
        let downgrade = tokio::spawn({
            let db = db.clone();
            async move {
                let manager = SchemaManager::new(db.as_ref());
                Migration.down(&manager).await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!downgrade.is_finished(), "the downgrade waits for the writer");
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            writer.execute_unprepared("UPDATE sandboxes SET name = name WHERE id = 9941"),
        )
        .await
        .expect("the writer is not held up by a lock the downgrade took")
        .unwrap();
        writer.commit().await.unwrap();

        downgrade.await.unwrap().unwrap();
        test.cleanup().await;
    }
}
