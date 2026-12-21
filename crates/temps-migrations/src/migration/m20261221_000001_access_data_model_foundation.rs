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
//!   service version: each service's current version, plus the older
//!   versions that existing grants copied into `policy_snapshot` (marked
//!   `recovered`, with an unknown maximum lifetime).
//! - `access_bundle_revisions` and `access_bundle_revision_services`: the
//!   name, lifetime and services of every bundle version: each bundle's
//!   current version, plus the older versions sessions were approved for,
//!   rebuilt from a session's bundle name and the services of its grants
//!   (marked `recovered`; `services_known` is false when no session of that
//!   version still has every one of its grants).
//! - `access_vault_services`: the current members of each vault, as rows
//!   instead of the `access_vaults.service_ids` array. `added_at` is unknown
//!   (null) for members that predate this migration.
//!
//! The migration itself only creates the tables and the triggers that keep
//! them in step, holding writes to the four source tables off for that long
//! and never blocking reads. The rows that predate it are copied afterwards
//! by `crate::access_foundation_backfill`, in committed, resumable batches
//! that the post-migration maintenance runs (`access_foundation_backfill`
//! holds its cursor). The triggers record what the backfill would have, so
//! the result does not depend on when the backfill reaches a row: the first
//! edit of a row since the upgrade records the version it replaces, a vault
//! edit keeps the members it already had as members of unknown age, and
//! grants and sessions deleted before the backfill finishes are kept for it
//! (`access_foundation_deleted_grants`, `access_foundation_deleted_sessions`),
//! so it recovers from them what it would have before the deletion.
//!
//! Nothing existing is altered and no existing row is rewritten, so the
//! previous binary keeps working against this schema. A version that changes
//! without the version number moving (only test fixtures and manual SQL do
//! this) amends its recorded revision; the strict "revisions never change"
//! rule arrives with the code that reads them (ADR-131, phase 2).
//!
//! `down` drops the tables. It refuses when `up` and the backfill could not
//! rebuild what it would drop: a revision or a vault membership recorded
//! after the upgrade (a membership's `added_at` would be lost); a current
//! version's revision that no longer matches its service or bundle; a
//! recovered revision whose source grant or session is gone or no longer
//! matches (a sandbox deletion cascades its grants away); a vault whose
//! membership rows no longer match its `service_ids`; or grants and sessions
//! deleted before the backfill finished, which it has not used yet.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// Every relation `UP` creates a trigger on or points a new foreign key at,
/// and the tables it creates (present on a rerun).
const UP_RELATIONS: &str = "'sandboxes','sandbox_access_services','access_bundles','access_vaults',\
     'sandbox_service_grants','access_sessions','access_consumers','access_service_revisions','access_bundle_revisions',\
     'access_bundle_revision_services','access_vault_services','access_foundation_backfill',\
     'access_foundation_deleted_grants','access_foundation_deleted_sessions'";

/// The relations the series' later migrations in this binary take, each
/// migration's list as it declares it, in `ACCESS EXCLUSIVE` mode (the mode
/// their `ALTER TABLE`s need). An upgrade applies every pending migration in
/// one transaction, so a later migration would otherwise lock them while
/// this one's locks are still held: a request of the previous binary holding
/// one of them and waiting on one of these could never let it go, and the
/// later migration would give up after its retries and roll the whole
/// upgrade back. Taking them here, with the rest, keeps the upgrade's locks
/// all at once or none. A binary with no later migration of the series takes
/// only this one's.
const LATER_IN_SERIES: &[&str] = &[
    super::m20261221_000002_access_data_model_references::UP_RELATIONS,
    super::m20261221_000003_vault_agent_keys::UP_RELATIONS,
];

/// The upgrade's locks, taken before any of its steps. The upgrade runs while
/// the previous binary still serves. `CREATE TRIGGER` and a new foreign key
/// take their table in `SHARE ROW EXCLUSIVE` mode, which holds writes off
/// and lets reads through; one taken while it waited for the next could
/// deadlock with a write that holds the next and then touches the first, and
/// Postgres would fail one of the two. So every relation is taken at once or
/// not at all, and a failed attempt rolls back to the savepoint, releasing
/// what it took, and is retried.
fn up_locks() -> String {
    lock_up_relations(300)
}

/// [`up_locks`] with a given number of attempts, 100 ms apart. When none
/// succeeds the error names every relation it tried to take, since any one
/// of them, held by the previous binary, fails the whole attempt.
fn lock_up_relations(attempts_allowed: u32) -> String {
    let seconds = f64::from(attempts_allowed) / 10.0;
    let later = if LATER_IN_SERIES.is_empty() {
        "NULL::text".to_string()
    } else {
        LATER_IN_SERIES.join(",")
    };
    format!(
        r#"
DO $$
DECLARE
 attempts integer := 0;
 later text;
 own text;
 relations text;
BEGIN
 SELECT string_agg(DISTINCT quote_ident(name), ', ') INTO later
  FROM unnest(ARRAY[{later}]) AS name WHERE to_regclass(name) IS NOT NULL;
 SELECT string_agg(DISTINCT quote_ident(name), ', ') INTO own
  FROM unnest(ARRAY[{UP_RELATIONS}]) AS name WHERE to_regclass(name) IS NOT NULL;
 relations := concat_ws(', ', later, own);
 LOOP
  BEGIN
   IF later IS NOT NULL THEN
    EXECUTE 'LOCK TABLE ' || later || ' IN ACCESS EXCLUSIVE MODE NOWAIT';
   END IF;
   EXECUTE 'LOCK TABLE ' || own || ' IN SHARE ROW EXCLUSIVE MODE NOWAIT';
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

/// Phase 1's revision-recording trigger functions, exactly as the foundation
/// upgrade creates them. Phase 2 replaces them with stricter ones, and its
/// downgrade restores these, so both share this one text.
macro_rules! record_revision_functions {
    () => {
        r#"-- A revision is dated by its row's `updated_at`, which the backfill also
-- uses, so a downgrade and upgrade rebuild the same date. The first version
-- change of a row the backfill has not reached yet records the version it
-- replaces, as the backfill would have.
CREATE OR REPLACE FUNCTION access_service_record_revision() RETURNS trigger
LANGUAGE plpgsql AS $$ BEGIN
 IF TG_OP = 'UPDATE' AND OLD.version IS DISTINCT FROM NEW.version THEN
  INSERT INTO access_service_revisions(service_id, revision, policy, max_ttl_seconds, recorded_at)
   VALUES (OLD.id, OLD.version, OLD.policy, OLD.max_ttl_seconds, OLD.updated_at)
   ON CONFLICT (service_id, revision) DO NOTHING;
 END IF;
 INSERT INTO access_service_revisions(service_id, revision, policy, max_ttl_seconds, recorded_at)
  VALUES (NEW.id, NEW.version, NEW.policy, NEW.max_ttl_seconds, NEW.updated_at)
  ON CONFLICT (service_id, revision) DO UPDATE
   SET policy = EXCLUDED.policy, max_ttl_seconds = EXCLUDED.max_ttl_seconds, recovered = false,
       recorded_at = EXCLUDED.recorded_at
   WHERE access_service_revisions.policy IS DISTINCT FROM EXCLUDED.policy
      OR access_service_revisions.max_ttl_seconds IS DISTINCT FROM EXCLUDED.max_ttl_seconds;
 RETURN NULL;
END $$;

-- `service_ids` arrays have no rule against NULL elements; every use below
-- drops them, since a NULL member is no member and would
-- fail the NOT NULL columns.
CREATE OR REPLACE FUNCTION access_bundle_record_revision() RETURNS trigger
LANGUAGE plpgsql AS $$ BEGIN
 IF TG_OP = 'UPDATE' AND OLD.version IS DISTINCT FROM NEW.version THEN
  INSERT INTO access_bundle_revisions(bundle_id, revision, vault_id, name, ttl_seconds, recorded_at)
   VALUES (OLD.id, OLD.version, OLD.vault_id, OLD.name, OLD.ttl_seconds, OLD.updated_at)
   ON CONFLICT (bundle_id, revision) DO NOTHING;
  IF FOUND THEN
   INSERT INTO access_bundle_revision_services(bundle_id, revision, service_id)
    SELECT OLD.id, OLD.version, service_id FROM unnest(ARRAY(SELECT m FROM unnest(OLD.service_ids) AS m WHERE m IS NOT NULL)) AS service_id
    ON CONFLICT DO NOTHING;
  END IF;
 END IF;
 INSERT INTO access_bundle_revisions(bundle_id, revision, vault_id, name, ttl_seconds, recorded_at)
  VALUES (NEW.id, NEW.version, NEW.vault_id, NEW.name, NEW.ttl_seconds, NEW.updated_at)
  ON CONFLICT (bundle_id, revision) DO UPDATE
   SET vault_id = EXCLUDED.vault_id, name = EXCLUDED.name, ttl_seconds = EXCLUDED.ttl_seconds,
       recovered = false, services_known = true, recorded_at = EXCLUDED.recorded_at;
 DELETE FROM access_bundle_revision_services
  WHERE bundle_id = NEW.id AND revision = NEW.version AND service_id <> ALL (ARRAY(SELECT m FROM unnest(NEW.service_ids) AS m WHERE m IS NOT NULL));
 INSERT INTO access_bundle_revision_services(bundle_id, revision, service_id)
  SELECT NEW.id, NEW.version, service_id FROM unnest(ARRAY(SELECT m FROM unnest(NEW.service_ids) AS m WHERE m IS NOT NULL)) AS service_id
  ON CONFLICT DO NOTHING;
 RETURN NULL;
END $$;

"#
    };
}

/// [`record_revision_functions`], for phase 2's downgrade.
pub(super) const RECORD_REVISION_FUNCTIONS: &str = record_revision_functions!();

const UP: &str = concat!(
    r#"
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
 services_known boolean NOT NULL DEFAULT true,
 recorded_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY (bundle_id, revision),
 CONSTRAINT access_bundle_revision_lifetime CHECK (ttl_seconds IS NOT NULL OR recovered),
 CONSTRAINT access_bundle_revision_services_known CHECK (services_known OR recovered)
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

-- Where the backfill of the rows that predate this migration has got to:
-- the phase it is in and the last key it copied. Deleted when it finishes.
CREATE TABLE IF NOT EXISTS access_foundation_backfill (
 singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
 phase text NOT NULL CHECK (phase IN ('consumers', 'services', 'bundles', 'vaults')),
 after_key text
);
INSERT INTO access_foundation_backfill(phase) VALUES ('consumers') ON CONFLICT DO NOTHING;

CREATE OR REPLACE FUNCTION access_consumer_for_sandbox() RETURNS trigger
LANGUAGE plpgsql AS $$ BEGIN
 INSERT INTO access_consumers(id, kind, sandbox_id, created_at)
  VALUES ('consumer_sandbox_' || NEW.id, 'sandbox', NEW.id, NEW.created_at)
  ON CONFLICT DO NOTHING;
 RETURN NULL;
END $$;

"#,
    record_revision_functions!(),
    r#"-- A member the vault already had joined at an unknown time, whether or not
-- the backfill has reached the vault yet; only the ones this edit adds are
-- dated.
CREATE OR REPLACE FUNCTION access_vault_sync_services() RETURNS trigger
LANGUAGE plpgsql AS $$ BEGIN
 DELETE FROM access_vault_services
  WHERE vault_id = NEW.id AND service_id <> ALL (ARRAY(SELECT m FROM unnest(NEW.service_ids) AS m WHERE m IS NOT NULL));
 IF TG_OP = 'UPDATE' THEN
  INSERT INTO access_vault_services(vault_id, service_id)
   SELECT NEW.id, service_id FROM unnest(ARRAY(SELECT m FROM unnest(OLD.service_ids) AS m WHERE m IS NOT NULL)) AS service_id
   WHERE service_id = ANY (NEW.service_ids)
   ON CONFLICT DO NOTHING;
 END IF;
 INSERT INTO access_vault_services(vault_id, service_id, added_at)
  SELECT NEW.id, service_id, now() FROM unnest(ARRAY(SELECT m FROM unnest(NEW.service_ids) AS m WHERE m IS NOT NULL)) AS service_id
  ON CONFLICT DO NOTHING;
 RETURN NULL;
END $$;

-- Created only when missing: `DROP TRIGGER` would take its table in
-- ACCESS EXCLUSIVE mode and hold reads off too.
DO $$ BEGIN
 IF NOT EXISTS (SELECT 1 FROM pg_trigger WHERE tgrelid = 'sandboxes'::regclass
                 AND tgname = 'access_consumer_for_sandbox') THEN
  CREATE TRIGGER access_consumer_for_sandbox AFTER INSERT ON sandboxes
   FOR EACH ROW EXECUTE FUNCTION access_consumer_for_sandbox();
 END IF;
 IF NOT EXISTS (SELECT 1 FROM pg_trigger WHERE tgrelid = 'sandbox_access_services'::regclass
                 AND tgname = 'access_service_revision_history') THEN
  CREATE TRIGGER access_service_revision_history
   AFTER INSERT OR UPDATE OF version, policy, max_ttl_seconds ON sandbox_access_services
   FOR EACH ROW EXECUTE FUNCTION access_service_record_revision();
 END IF;
 IF NOT EXISTS (SELECT 1 FROM pg_trigger WHERE tgrelid = 'access_bundles'::regclass
                 AND tgname = 'access_bundle_revision_history') THEN
  CREATE TRIGGER access_bundle_revision_history
   AFTER INSERT OR UPDATE OF version, vault_id, name, ttl_seconds, service_ids ON access_bundles
   FOR EACH ROW EXECUTE FUNCTION access_bundle_record_revision();
 END IF;
 IF NOT EXISTS (SELECT 1 FROM pg_trigger WHERE tgrelid = 'access_vaults'::regclass
                 AND tgname = 'access_vault_services_sync') THEN
  CREATE TRIGGER access_vault_services_sync
   AFTER INSERT OR UPDATE OF service_ids ON access_vaults
   FOR EACH ROW EXECUTE FUNCTION access_vault_sync_services();
 END IF;
END $$;
"#
);

/// The grant each recovered service revision is rebuilt from: per service
/// version older than its service's current one, the earliest grant of it.
/// `services` is a relation with each service's `id` and `version`. One
/// pass over the grants, shared by the backfill and the downgrade's checks.
pub(crate) fn recovered_service_sources(services: &str) -> String {
    service_sources_among(services, "sandbox_service_grants")
}

/// [`recovered_service_sources`] among the grants in `grants`, a relation
/// with their `id`, `service_id`, `service_version`, `policy_snapshot` and
/// `created_at`.
pub(crate) fn service_sources_among(services: &str, grants: &str) -> String {
    format!(
        "SELECT DISTINCT ON (g.service_id, g.service_version)
         g.service_id, g.service_version, g.policy_snapshot, g.created_at
  FROM {grants} g JOIN {services} s ON s.id = g.service_id
  WHERE g.service_version > 0 AND g.service_version < s.version
  ORDER BY g.service_id, g.service_version, g.created_at, g.id"
    )
}

/// The session each recovered bundle revision is rebuilt from: per bundle
/// version older than its bundle's current one, the earliest session whose
/// grants all still exist, so its services are complete; when no session
/// has them all, the earliest session, with `services_known` false and no
/// services. `bundles` is a relation with each bundle's `id` and `version`.
/// One pass over the sessions, shared by the backfill and the downgrade's
/// checks so both apply the same rule.
pub(crate) fn recovered_bundle_sources(bundles: &str) -> String {
    bundle_sources_among(bundles, "access_sessions", &["sandbox_service_grants"])
}

/// [`recovered_bundle_sources`] among the sessions in `sessions` (a relation
/// with the columns it reads) and the grants in the tables `grant_tables`,
/// each looked up by its `id` index.
pub(crate) fn bundle_sources_among(bundles: &str, sessions: &str, grant_tables: &[&str]) -> String {
    let missing = grant_tables
        .iter()
        .map(|table| format!("NOT EXISTS (SELECT 1 FROM {table} g WHERE g.id = grant_id)"))
        .collect::<Vec<_>>()
        .join(" AND ");
    format!(
        "SELECT DISTINCT ON (s.bundle_id, s.bundle_version)
         s.bundle_id, s.bundle_version, s.vault_id, s.bundle_name, s.created_at, s.grant_ids,
         NOT EXISTS (SELECT 1 FROM unnest(s.grant_ids) AS grant_id WHERE {missing})
           AS services_known
  FROM {sessions} s JOIN {bundles} b ON b.id = s.bundle_id
  WHERE s.bundle_version < b.version
  ORDER BY s.bundle_id, s.bundle_version, services_known DESC, s.created_at, s.id"
    )
}

/// The grants the backfill rebuilds from while it runs: the current ones and
/// the ones deleted since the upgrade, so a deletion before the backfill
/// reaches a service or bundle does not change what it recovers.
pub(crate) const GRANTS_SINCE_UPGRADE: &str =
    "(SELECT id, service_id, service_version, policy_snapshot, created_at FROM sandbox_service_grants
      UNION ALL SELECT id, service_id, service_version, policy_snapshot, created_at
      FROM access_foundation_deleted_grants)";

/// The sessions the backfill rebuilds from while it runs; see
/// [`GRANTS_SINCE_UPGRADE`].
pub(crate) const SESSIONS_SINCE_UPGRADE: &str =
    "(SELECT id, bundle_id, bundle_version, vault_id, bundle_name, created_at, grant_ids FROM access_sessions
      UNION ALL SELECT id, bundle_id, bundle_version, vault_id, bundle_name, created_at, grant_ids
      FROM access_foundation_deleted_sessions)";

/// Keep the grants and sessions deleted while the backfill is unfinished (a
/// sandbox deletion cascades both away), so it still rebuilds the older
/// revisions they were sources of, as it would have before the deletion.
/// Each deleting statement copies its rows (its transition table) into a
/// holding table: one insert per statement, no lookups. The backfill reads
/// them with the current rows ([`GRANTS_SINCE_UPGRADE`],
/// [`SESSIONS_SINCE_UPGRADE`]) and empties them when it finishes; once it
/// has, a deletion costs one primary-key read of an empty table.
///
/// The trigger reads the cursor without locking it, so a deletion never
/// waits for a batch. A deletion and the rows it keeps become visible
/// together, so a batch sees a deleted row either still in its table or
/// kept, never both or neither. Rows are no longer needed once the backfill
/// is in its last phase, the vaults. A deletion that read the cursor just
/// before the last batch removed it can keep rows after that batch emptied
/// the tables; the next run, which finds no cursor, empties them again, and
/// the downgrade ignores kept rows once the cursor is gone.
const KEEP_DELETED_SOURCES: &str = r#"
CREATE TABLE IF NOT EXISTS access_foundation_deleted_grants AS
 SELECT id, service_id, service_version, policy_snapshot, created_at FROM sandbox_service_grants
 WITH NO DATA;
CREATE INDEX IF NOT EXISTS access_foundation_deleted_grants_id
 ON access_foundation_deleted_grants(id);
CREATE TABLE IF NOT EXISTS access_foundation_deleted_sessions AS
 SELECT id, bundle_id, bundle_version, vault_id, bundle_name, created_at, grant_ids FROM access_sessions
 WITH NO DATA;

CREATE OR REPLACE FUNCTION access_foundation_keep_deleted_grants() RETURNS trigger
LANGUAGE plpgsql AS $$ BEGIN
 PERFORM 1 FROM access_foundation_backfill WHERE singleton AND phase <> 'vaults';
 IF FOUND THEN
  INSERT INTO access_foundation_deleted_grants
   SELECT id, service_id, service_version, policy_snapshot, created_at FROM deleted_grants;
 END IF;
 RETURN NULL;
END $$;

CREATE OR REPLACE FUNCTION access_foundation_keep_deleted_sessions() RETURNS trigger
LANGUAGE plpgsql AS $$ BEGIN
 PERFORM 1 FROM access_foundation_backfill WHERE singleton AND phase <> 'vaults';
 IF FOUND THEN
  INSERT INTO access_foundation_deleted_sessions
   SELECT id, bundle_id, bundle_version, vault_id, bundle_name, created_at, grant_ids FROM deleted_sessions;
 END IF;
 RETURN NULL;
END $$;

DO $$ BEGIN
 IF NOT EXISTS (SELECT 1 FROM pg_trigger WHERE tgrelid = 'sandbox_service_grants'::regclass
                 AND tgname = 'access_foundation_keep_deleted_grants') THEN
  CREATE TRIGGER access_foundation_keep_deleted_grants AFTER DELETE ON sandbox_service_grants
   REFERENCING OLD TABLE AS deleted_grants
   FOR EACH STATEMENT EXECUTE FUNCTION access_foundation_keep_deleted_grants();
 END IF;
 IF NOT EXISTS (SELECT 1 FROM pg_trigger WHERE tgrelid = 'access_sessions'::regclass
                 AND tgname = 'access_foundation_keep_deleted_sessions') THEN
  CREATE TRIGGER access_foundation_keep_deleted_sessions AFTER DELETE ON access_sessions
   REFERENCING OLD TABLE AS deleted_sessions
   FOR EACH STATEMENT EXECUTE FUNCTION access_foundation_keep_deleted_sessions();
 END IF;
END $$;
"#;

/// The downgrade, once every table it reads, alters or drops is held.
fn down_checks() -> String {
    let service_sources = recovered_service_sources("sandbox_access_services");
    let bundle_sources = recovered_bundle_sources("access_bundles");
    format!(
        r#"
DO $$
DECLARE
 services_recorded bigint := 0; bundles_recorded bigint := 0; memberships_recorded bigint := 0;
 sources_deleted bigint := 0; consumers_redated bigint := 0;
 services_diverged bigint := 0; bundles_diverged bigint := 0;
 services_lost bigint := 0; bundles_lost bigint := 0; vaults_lost bigint := 0;
BEGIN
 IF to_regclass('access_service_revisions') IS NOT NULL THEN
  SELECT count(*) INTO services_recorded FROM access_service_revisions r
   JOIN sandbox_access_services s ON s.id = r.service_id
   WHERE NOT r.recovered AND r.revision <> s.version;
  -- `up` would rebuild a current version's revision from its service row.
  SELECT count(*) INTO services_diverged FROM access_service_revisions r
   JOIN sandbox_access_services s ON s.id = r.service_id AND r.revision = s.version
   WHERE NOT r.recovered AND (r.policy IS DISTINCT FROM s.policy
      OR r.max_ttl_seconds IS DISTINCT FROM s.max_ttl_seconds);
  -- `up` recovers a revision from its earliest grant's snapshot, dated by
  -- that grant, so a later grant with the same snapshot would rebuild it
  -- with a different date.
  SELECT count(*) INTO services_lost FROM access_service_revisions r
   LEFT JOIN ({service_sources}) source
     ON source.service_id = r.service_id AND source.service_version = r.revision
   WHERE r.recovered AND (
    source.policy_snapshot IS DISTINCT FROM r.policy
    OR source.created_at IS DISTINCT FROM r.recorded_at
    -- `up` never knows a recovered revision's lifetime.
    OR r.max_ttl_seconds IS NOT NULL);
 END IF;
 IF to_regclass('access_bundle_revisions') IS NOT NULL THEN
  SELECT count(*) INTO bundles_recorded FROM access_bundle_revisions r
   JOIN access_bundles b ON b.id = r.bundle_id
   WHERE NOT r.recovered AND r.revision <> b.version;
  SELECT count(*) INTO bundles_diverged FROM access_bundle_revisions r
   JOIN access_bundles b ON b.id = r.bundle_id AND r.revision = b.version
   WHERE NOT r.recovered AND (r.name IS DISTINCT FROM b.name
      OR r.vault_id IS DISTINCT FROM b.vault_id
      OR r.ttl_seconds IS DISTINCT FROM b.ttl_seconds
      OR ARRAY(SELECT DISTINCT x FROM unnest(ARRAY(SELECT m FROM unnest(b.service_ids) AS m WHERE m IS NOT NULL)) AS x ORDER BY 1)
         IS DISTINCT FROM
         ARRAY(SELECT m.service_id FROM access_bundle_revision_services m
               WHERE m.bundle_id = r.bundle_id AND m.revision = r.revision ORDER BY 1));
  -- `up` recovers a revision from one session (see
  -- `recovered_bundle_sources`): its name, vault, date, and the services of
  -- its grants when it still has them all.
  SELECT count(*) INTO bundles_lost FROM access_bundle_revisions r
   LEFT JOIN ({bundle_sources}) source
     ON source.bundle_id = r.bundle_id AND source.bundle_version = r.revision
   WHERE r.recovered AND (
    source.bundle_id IS NULL
    OR r.ttl_seconds IS NOT NULL
    OR source.bundle_name IS DISTINCT FROM r.name
    OR source.vault_id IS DISTINCT FROM r.vault_id
    OR source.created_at IS DISTINCT FROM r.recorded_at
    OR source.services_known IS DISTINCT FROM r.services_known
    OR CASE WHEN source.services_known
         THEN ARRAY(SELECT DISTINCT g.service_id FROM sandbox_service_grants g
                    WHERE g.id = ANY (source.grant_ids) ORDER BY 1)
         ELSE '{{}}'::text[] END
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
   WHERE ARRAY(SELECT DISTINCT x FROM unnest(ARRAY(SELECT m FROM unnest(v.service_ids) AS m WHERE m IS NOT NULL)) AS x ORDER BY 1)
     IS DISTINCT FROM
     ARRAY(SELECT m.service_id FROM access_vault_services m WHERE m.vault_id = v.id ORDER BY 1)
   -- A vault the backfill has not reached yet has no rows to lose.
   AND EXISTS (SELECT 1 FROM access_vault_services m WHERE m.vault_id = v.id);
 END IF;
 -- Grants and sessions deleted before the backfill finished: an upgrade
 -- would rebuild without them.
 IF to_regclass('access_foundation_deleted_grants') IS NOT NULL
    AND EXISTS (SELECT 1 FROM access_foundation_backfill) THEN
  SELECT (SELECT count(*) FROM access_foundation_deleted_grants)
       + (SELECT count(*) FROM access_foundation_deleted_sessions) INTO sources_deleted;
 END IF;
 -- `up` dates a sandbox's consumer by the sandbox.
 IF to_regclass('access_consumers') IS NOT NULL THEN
  SELECT count(*) INTO consumers_redated FROM access_consumers c
   JOIN sandboxes s ON s.id = c.sandbox_id WHERE c.created_at IS DISTINCT FROM s.created_at;
 END IF;
 IF consumers_redated > 0 THEN
  RAISE EXCEPTION 'Cannot downgrade the access data model foundation: % sandbox consumers are dated differently from their sandboxes, and an upgrade would date them by the sandbox, losing their dates', consumers_redated;
 END IF;
 IF sources_deleted > 0 THEN
  RAISE EXCEPTION 'Cannot downgrade the access data model foundation: % grants and sessions deleted before its backfill finished are kept for it, and an upgrade would rebuild the history they were sources of without them; let the backfill finish first', sources_deleted;
 END IF;
 IF services_recorded > 0 OR bundles_recorded > 0 OR memberships_recorded > 0 THEN
  RAISE EXCEPTION 'Cannot downgrade the access data model foundation: % service revisions, % bundle revisions and % vault memberships were recorded since the upgrade and cannot be rebuilt', services_recorded, bundles_recorded, memberships_recorded;
 END IF;
 IF services_diverged > 0 OR bundles_diverged > 0 THEN
  RAISE EXCEPTION 'Cannot downgrade the access data model foundation: the revisions recorded for the current version of % services and % bundles no longer match them, and an upgrade would rebuild them from the current rows, losing what they hold', services_diverged, bundles_diverged;
 END IF;
 IF services_lost > 0 OR bundles_lost > 0 OR vaults_lost > 0 THEN
  RAISE EXCEPTION 'Cannot downgrade the access data model foundation: % service and % bundle revisions recovered at the upgrade, and the membership of % vaults, no longer match the grants, sessions and vaults they were rebuilt from', services_lost, bundles_lost, vaults_lost;
 END IF;
END $$;
"#
    )
}

/// Writes to these tables (and the cascades and triggers they fire) are what
/// the checks read. Held off until the tables are dropped, so a sandbox
/// deleted or a service edited mid-downgrade cannot slip in between a check
/// that passed and the drop that loses what it would have refused. Every
/// table the steps read, alter or drop is locked, in the mode the strongest
/// of them needs, all at once or not at all: waiting for one while holding
/// another (or for a stronger lock on one already held) could deadlock with
/// a writer that holds the first and wants the second, and Postgres would
/// fail one of the two. A failed attempt rolls back to the savepoint, which
/// releases what it took, and is retried.
fn down_locks() -> String {
    lock_down_relations(300)
}

/// [`down_locks`] with a given number of attempts, 100 ms apart. When none
/// succeeds the error names every relation it tried to take, since any one
/// of them, held by a running Temps process, fails the whole attempt.
fn lock_down_relations(attempts_allowed: u32) -> String {
    let seconds = f64::from(attempts_allowed) / 10.0;
    format!(
        r#"
DO $$
DECLARE
 attempts integer := 0;
 relations text;
BEGIN
 SELECT string_agg(quote_ident(name), ', ') INTO relations
  FROM unnest(ARRAY['sandboxes','sandbox_access_services','sandbox_service_grants',
   'access_vaults','access_bundles','access_sessions','access_consumers',
   'access_service_revisions','access_bundle_revisions',
   'access_bundle_revision_services','access_vault_services','access_foundation_backfill',
   'access_foundation_deleted_grants','access_foundation_deleted_sessions']) AS name
  WHERE to_regclass(name) IS NOT NULL;
 LOOP
  BEGIN
   EXECUTE 'LOCK TABLE ' || relations || ' IN ACCESS EXCLUSIVE MODE NOWAIT';
   RETURN;
  EXCEPTION WHEN lock_not_available THEN
   attempts := attempts + 1;
   IF attempts >= {attempts_allowed} THEN
    RAISE EXCEPTION 'cannot downgrade the access data model foundation: one of the tables % was still in use after {seconds} seconds; stop every Temps process using this database and run the downgrade again', relations;
   END IF;
   PERFORM pg_sleep(0.1);
  END;
 END LOOP;
END $$;
"#
    )
}

const DOWN_DROP: &str = r#"
DROP TRIGGER IF EXISTS access_foundation_keep_deleted_sessions ON access_sessions;
DROP TRIGGER IF EXISTS access_foundation_keep_deleted_grants ON sandbox_service_grants;
DROP FUNCTION IF EXISTS access_foundation_keep_deleted_sessions();
DROP FUNCTION IF EXISTS access_foundation_keep_deleted_grants();
DROP TABLE IF EXISTS access_foundation_deleted_sessions;
DROP TABLE IF EXISTS access_foundation_deleted_grants;
DROP TRIGGER IF EXISTS access_vault_services_sync ON access_vaults;
DROP TRIGGER IF EXISTS access_bundle_revision_history ON access_bundles;
DROP TRIGGER IF EXISTS access_service_revision_history ON sandbox_access_services;
DROP TRIGGER IF EXISTS access_consumer_for_sandbox ON sandboxes;
DROP FUNCTION IF EXISTS access_vault_sync_services();
DROP FUNCTION IF EXISTS access_bundle_record_revision();
DROP FUNCTION IF EXISTS access_service_record_revision();
DROP FUNCTION IF EXISTS access_consumer_for_sandbox();
DROP TABLE IF EXISTS access_foundation_backfill;
DROP TABLE IF EXISTS access_vault_services;
DROP TABLE IF EXISTS access_bundle_revision_services;
DROP TABLE IF EXISTS access_bundle_revisions;
DROP TABLE IF EXISTS access_service_revisions;
DROP TABLE IF EXISTS access_consumers;
"#;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let sql = format!("{}{UP}{KEEP_DELETED_SOURCES}", up_locks());
        manager.get_connection().execute_unprepared(&sql).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let sql = format!("{}{}{DOWN_DROP}", down_locks(), down_checks());
        manager.get_connection().execute_unprepared(&sql).await?;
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

    /// The upgrade as an installation sees it: the migration, then the
    /// post-migration backfill of the rows that predate it.
    async fn upgrade(db: &sea_orm::DatabaseConnection) {
        Migration.up(&SchemaManager::new(db)).await.unwrap();
        let summary = crate::access_foundation_backfill::backfill_access_foundation(db)
            .await
            .unwrap();
        assert!(summary.complete, "{summary:?}");
    }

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
        super::super::m20261221_000003_vault_agent_keys::roll_back_if_applied(&manager).await.unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration
            .down(&manager)
            .await
            .unwrap();
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();

        // The migration copies nothing itself: it leaves that to the
        // batched backfill, and a cursor at its start.
        Migration.up(&manager).await.unwrap();
        assert_eq!(rows(&db, CONSUMERS).await, Vec::<String>::new());
        assert_eq!(rows(&db, SERVICE_REVISIONS).await, Vec::<String>::new());
        assert_eq!(rows(&db, BUNDLE_REVISIONS).await, Vec::<String>::new());
        assert_eq!(rows(&db, VAULT_SERVICES).await, Vec::<String>::new());
        assert_eq!(
            rows(
                &db,
                "SELECT phase || ' ' || coalesce(after_key, '(none)') FROM access_foundation_backfill"
            )
            .await,
            ["consumers (none)"]
        );
        upgrade(db.as_ref()).await;
        assert_eq!(
            rows(&db, "SELECT phase FROM access_foundation_backfill").await,
            Vec::<String>::new(),
            "the cursor is gone once everything is copied"
        );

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
        upgrade(db.as_ref()).await;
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
        super::super::m20261221_000003_vault_agent_keys::roll_back_if_applied(&manager).await.unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration
            .down(&manager)
            .await
            .unwrap();
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();
        upgrade(db.as_ref()).await;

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

    /// A recovered revision never has a known lifetime after an upgrade, so
    /// one a restore filled in would come back without it: refused.
    #[tokio::test]
    async fn a_recovered_revision_with_a_known_lifetime_is_refused() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model recovered lifetimes: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        let manager = SchemaManager::new(db.as_ref());
        // Agent keys and phase 2 reference these tables, so they come off first.
        super::super::m20261221_000003_vault_agent_keys::Migration
            .down(&manager)
            .await
            .unwrap();
        super::super::m20261221_000003_vault_agent_keys::roll_back_if_applied(&manager)
            .await
            .unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration
            .down(&manager)
            .await
            .unwrap();
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();
        upgrade(db.as_ref()).await;

        db.execute_unprepared(
            "UPDATE access_service_revisions SET max_ttl_seconds = 60 \
              WHERE recovered AND service_id = 'svc_one' AND revision = 1; \
             UPDATE access_bundle_revisions SET ttl_seconds = 60 \
              WHERE recovered AND bundle_id = 'bundle_a' AND revision = 1",
        )
        .await
        .unwrap();
        let refused = Migration.down(&manager).await.unwrap_err().to_string();
        assert!(
            refused.contains("1 service and 1 bundle revisions recovered at the upgrade"),
            "{refused}"
        );

        // Unknown again, they are rebuilt exactly, and the downgrade goes through.
        db.execute_unprepared(
            "UPDATE access_service_revisions SET max_ttl_seconds = NULL WHERE recovered; \
             UPDATE access_bundle_revisions SET ttl_seconds = NULL WHERE recovered",
        )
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
        super::super::m20261221_000003_vault_agent_keys::roll_back_if_applied(&manager).await.unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration
            .down(&manager)
            .await
            .unwrap();
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();
        upgrade(db.as_ref()).await;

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
        super::super::m20261221_000003_vault_agent_keys::roll_back_if_applied(&manager).await.unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration
            .down(&manager)
            .await
            .unwrap();
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();
        upgrade(db.as_ref()).await;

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
        super::super::m20261221_000003_vault_agent_keys::roll_back_if_applied(&manager).await.unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration
            .down(&manager)
            .await
            .unwrap();
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();
        upgrade(db.as_ref()).await;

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
        super::super::m20261221_000003_vault_agent_keys::roll_back_if_applied(&manager).await.unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration
            .down(&manager)
            .await
            .unwrap();
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();
        upgrade(db.as_ref()).await;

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
        // In UTC, so the text does not depend on the session's time zone.
        const DATES: &str = "SELECT 'service ' || (recorded_at AT TIME ZONE 'UTC')::text \
             FROM access_service_revisions WHERE service_id = 'svc_dated' \
             UNION ALL SELECT 'bundle ' || (recorded_at AT TIME ZONE 'UTC')::text \
             FROM access_bundle_revisions WHERE bundle_id = 'bundle_dated' ORDER BY 1";
        let recorded = rows(&db, DATES).await;
        assert_eq!(
            recorded,
            ["bundle 2026-01-02 03:04:06", "service 2026-01-02 03:04:05"]
        );

        Migration.down(&manager).await.unwrap();
        upgrade(db.as_ref()).await;
        assert_eq!(rows(&db, DATES).await, recorded);
        test.cleanup().await;
    }

    /// A recovered bundle revision is rebuilt from the earliest session that
    /// still has every grant it was approved with, so its services are
    /// complete; when no session has them all, from the earliest session,
    /// with its services marked unknown. The downgrade applies the same rule.
    #[tokio::test]
    async fn a_recovered_bundle_revision_comes_from_a_session_with_all_its_grants() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model complete sessions: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        let manager = SchemaManager::new(db.as_ref());
        // Phase 2 references these tables, so it comes off first.
        super::super::m20261221_000003_vault_agent_keys::roll_back_if_applied(&manager).await.unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration.down(&manager).await.unwrap();
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();
        // An earlier session of bundle_a revision 1, one of whose grants is gone.
        db.execute_unprepared(
            "INSERT INTO access_sessions(id,project_id,vault_id,bundle_id,bundle_name,bundle_version,consumer_kind,consumer_id,sandbox_id,created_by,consent,grant_ids,created_at,expires_at) \
             VALUES('session_v1_early',9941,'vault_a','bundle_a','Older A',1,'sandbox','sbx_model_one',9941,9941,'{}',ARRAY['grant_v1','grant_gone'],now()-interval '1 hour',now()+interval '1 hour')",
        )
        .await
        .unwrap();
        const SOURCE: &str = "SELECT s.id || ' ' || r.services_known::text FROM access_bundle_revisions r \
             JOIN access_sessions s ON s.bundle_id = r.bundle_id AND s.bundle_version = r.revision \
              AND s.created_at = r.recorded_at AND s.bundle_name = r.name \
             WHERE r.bundle_id = 'bundle_a' AND r.revision = 1";

        upgrade(db.as_ref()).await;
        assert_eq!(
            rows(&db, BUNDLE_REVISIONS).await,
            [
                "bundle_a 1 Old A ? true svc_one",
                "bundle_a 2 A 60 false svc_one"
            ]
        );
        assert_eq!(rows(&db, SOURCE).await, ["session_v1 true"]);
        Migration.down(&manager).await.unwrap();
        upgrade(db.as_ref()).await;
        assert_eq!(rows(&db, SOURCE).await, ["session_v1 true"]);

        // No session of revision 1 has all its grants any more.
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared("DELETE FROM sandbox_service_grants WHERE id = 'grant_v1'")
            .await
            .unwrap();
        upgrade(db.as_ref()).await;
        assert_eq!(
            rows(&db, BUNDLE_REVISIONS).await,
            [
                "bundle_a 1 Older A ? true ",
                "bundle_a 2 A 60 false svc_one"
            ]
        );
        assert_eq!(rows(&db, SOURCE).await, ["session_v1_early false"]);
        // The entity reads the column, so code can tell unknown from none.
        use sea_orm::EntityTrait;
        let revision = temps_entities::access_bundle_revisions::Entity::find_by_id((
            "bundle_a".to_string(),
            1,
        ))
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
        assert!(revision.recovered && !revision.services_known, "{revision:?}");
        Migration.down(&manager).await.unwrap();
        test.cleanup().await;
    }

    /// A current version's revision that no longer matches its row (a write
    /// that bypassed the trigger: a restore, replication with triggers off)
    /// would be rebuilt from the row, so the downgrade refuses to drop it.
    /// `up` dates a sandbox's consumer by its sandbox, so a consumer dated
    /// otherwise (a restore) would lose its date: `down` refuses.
    #[tokio::test]
    async fn a_consumer_dated_unlike_its_sandbox_is_refused() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model consumer dates: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        let manager = SchemaManager::new(db.as_ref());
        // Phase 2 references these tables, so it comes off first.
        super::super::m20261221_000003_vault_agent_keys::roll_back_if_applied(&manager).await.unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration.down(&manager).await.unwrap();
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();
        upgrade(db.as_ref()).await;
        db.execute_unprepared(
            "UPDATE access_consumers SET created_at = created_at - interval '1 day' \
             WHERE id = 'consumer_sandbox_9941'",
        )
        .await
        .unwrap();
        let refused = Migration.down(&manager).await.unwrap_err().to_string();
        assert!(
            refused.contains("1 sandbox consumers are dated differently from their sandboxes"),
            "{refused}"
        );
        db.execute_unprepared(
            "UPDATE access_consumers c SET created_at = s.created_at FROM sandboxes s \
             WHERE s.id = c.sandbox_id",
        )
        .await
        .unwrap();
        Migration.down(&manager).await.unwrap();
        test.cleanup().await;
    }

    #[tokio::test]
    async fn a_current_revision_that_no_longer_matches_its_row_is_refused() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model divergent revisions: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        let manager = SchemaManager::new(db.as_ref());
        // Phase 2 references these tables, so it comes off first.
        super::super::m20261221_000003_vault_agent_keys::roll_back_if_applied(&manager).await.unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration.down(&manager).await.unwrap();
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();
        upgrade(db.as_ref()).await;

        db.execute_unprepared(
            r#"ALTER TABLE sandbox_access_services DISABLE TRIGGER access_service_revision_history;
               UPDATE sandbox_access_services SET policy = '{"v":9}' WHERE id = 'svc_two';
               ALTER TABLE sandbox_access_services ENABLE TRIGGER access_service_revision_history"#,
        )
        .await
        .unwrap();
        let refused = Migration.down(&manager).await.unwrap_err().to_string();
        assert!(
            refused.contains("the current version of 1 services and 0 bundles no longer match"),
            "{refused}"
        );
        assert_eq!(rows(&db, SERVICE_REVISIONS).await.len(), 4, "nothing was dropped");

        db.execute_unprepared(
            r#"UPDATE access_service_revisions SET policy = '{"v":9}' WHERE service_id = 'svc_two';
               ALTER TABLE access_bundles DISABLE TRIGGER access_bundle_revision_history;
               UPDATE access_bundles SET service_ids = ARRAY['svc_one','svc_two'] WHERE id = 'bundle_a';
               ALTER TABLE access_bundles ENABLE TRIGGER access_bundle_revision_history"#,
        )
        .await
        .unwrap();
        let refused = Migration.down(&manager).await.unwrap_err().to_string();
        assert!(
            refused.contains("the current version of 0 services and 1 bundles no longer match"),
            "{refused}"
        );

        db.execute_unprepared(
            "UPDATE access_bundles SET service_ids = ARRAY['svc_one'] WHERE id = 'bundle_a'; \
             ALTER TABLE access_bundles DISABLE TRIGGER access_bundle_revision_history; \
             UPDATE access_bundles SET name = 'Renamed' WHERE id = 'bundle_a'; \
             ALTER TABLE access_bundles ENABLE TRIGGER access_bundle_revision_history",
        )
        .await
        .unwrap();
        let refused = Migration.down(&manager).await.unwrap_err().to_string();
        assert!(refused.contains("0 services and 1 bundles"), "{refused}");

        db.execute_unprepared("UPDATE access_bundles SET name = 'A' WHERE id = 'bundle_a'")
            .await
            .unwrap();
        Migration.down(&manager).await.unwrap();
        test.cleanup().await;
    }

    /// A row edited after the upgrade but before the backfill reaches it ends
    /// as if the backfill had copied it first: the version it replaced is
    /// recorded, with its lifetime and date, and the vault members it kept
    /// stay members of unknown age.
    #[tokio::test]
    async fn an_edit_before_the_backfill_reaches_a_row_keeps_what_it_replaced() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model edits before the backfill: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        let manager = SchemaManager::new(db.as_ref());
        // Phase 2 references these tables, so it comes off first.
        super::super::m20261221_000003_vault_agent_keys::roll_back_if_applied(&manager).await.unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration.down(&manager).await.unwrap();
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();
        Migration.up(&manager).await.unwrap();
        const SAVED: &str = "SELECT 'service ' || updated_at::text FROM sandbox_access_services WHERE id = 'svc_one' \
             UNION ALL SELECT 'bundle ' || updated_at::text FROM access_bundles WHERE id = 'bundle_a' ORDER BY 1";
        let saved = rows(&db, SAVED).await;

        db.execute_unprepared(
            r#"UPDATE sandbox_access_services SET policy='{"v":4}', version=4, updated_at=now()+interval '1 minute' WHERE id='svc_one';
               UPDATE access_bundles SET service_ids=ARRAY['svc_one','svc_two'], version=3, updated_at=now()+interval '1 minute' WHERE id='bundle_a';
               UPDATE access_vaults SET service_ids=ARRAY['svc_two','svc_three'] WHERE id='vault_a'"#,
        )
        .await
        .unwrap();
        crate::access_foundation_backfill::backfill_access_foundation(db.as_ref())
            .await
            .unwrap();

        assert_eq!(
            rows(&db, SERVICE_REVISIONS).await,
            [
                r#"svc_one 1 {"v": 1} ? true"#,
                r#"svc_one 2 {"v": 2} ? true"#,
                r#"svc_one 3 {"v": 3} 60 false"#,
                r#"svc_one 4 {"v": 4} 60 false"#,
                r#"svc_two 1 {"v": 1} 120 false"#,
            ]
        );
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
        const REPLACED: &str = "SELECT 'service ' || recorded_at::text FROM access_service_revisions \
             WHERE service_id = 'svc_one' AND revision = 3 \
             UNION ALL SELECT 'bundle ' || recorded_at::text FROM access_bundle_revisions \
             WHERE bundle_id = 'bundle_a' AND revision = 2 ORDER BY 1";
        assert_eq!(rows(&db, REPLACED).await, saved, "dated by the saves they replaced");
        test.cleanup().await;
    }

    /// `service_ids` arrays allow NULL elements. A NULL is no member: the
    /// copy, the triggers and the downgrade's checks skip it instead of
    /// failing on it or comparing against it.
    #[tokio::test]
    async fn null_members_in_legacy_arrays_are_skipped() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model NULL members: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        let manager = SchemaManager::new(db.as_ref());
        // Phase 2 references these tables, so it comes off first.
        super::super::m20261221_000003_vault_agent_keys::roll_back_if_applied(&manager).await.unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration.down(&manager).await.unwrap();
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();
        // Rows from before the vault history trigger, which refuses any edit
        // of a vault whose array holds a NULL; bundles have no such guard.
        db.execute_unprepared(
            "ALTER TABLE access_vaults DISABLE TRIGGER USER; \
             UPDATE access_vaults SET service_ids = ARRAY['svc_one', NULL, 'svc_two'] WHERE id = 'vault_a'; \
             ALTER TABLE access_vaults ENABLE TRIGGER USER; \
             UPDATE access_bundles SET service_ids = ARRAY['svc_one', NULL] WHERE id = 'bundle_a'; \
             INSERT INTO access_bundles(id,project_id,vault_id,name,service_ids,ttl_seconds,version) \
              VALUES ('bundle_md',9941,'vault_a','Grid',ARRAY[['svc_two', NULL], ['svc_one', 'svc_two']],60,1)",
        )
        .await
        .unwrap();

        upgrade(db.as_ref()).await;
        assert_eq!(
            rows(&db, VAULT_SERVICES).await,
            ["vault_a svc_one false", "vault_a svc_two false"]
        );
        assert_eq!(
            rows(&db, BUNDLE_REVISIONS).await,
            [
                "bundle_a 1 Old A ? true svc_one",
                "bundle_a 2 A 60 false svc_one",
                "bundle_md 1 Grid 60 false svc_one,svc_two"
            ],
            "a multidimensional array is flattened"
        );
        Migration.down(&manager).await.unwrap();
        upgrade(db.as_ref()).await;

        db.execute_unprepared(
            "UPDATE access_bundles SET service_ids = ARRAY['svc_two', NULL], version = 3 WHERE id = 'bundle_a'",
        )
        .await
        .unwrap();
        assert_eq!(
            rows(&db, BUNDLE_REVISIONS).await[2],
            "bundle_a 3 A 60 false svc_two"
        );
        // A same-version edit drops the members the array no longer has,
        // NULL in it or not.
        db.execute_unprepared(
            "UPDATE access_bundles SET service_ids = ARRAY['svc_one', NULL] WHERE id = 'bundle_a'",
        )
        .await
        .unwrap();
        assert_eq!(
            rows(&db, BUNDLE_REVISIONS).await[2],
            "bundle_a 3 A 60 false svc_one"
        );
        db.execute_unprepared(
            "UPDATE access_bundles SET service_ids = ARRAY[['svc_two'], [NULL]], version = 2 \
             WHERE id = 'bundle_md'",
        )
        .await
        .unwrap();
        assert_eq!(
            rows(&db, BUNDLE_REVISIONS).await[3..],
            [
                "bundle_md 1 Grid 60 false svc_one,svc_two",
                "bundle_md 2 Grid 60 false svc_two"
            ]
        );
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
        super::super::m20261221_000003_vault_agent_keys::roll_back_if_applied(&SchemaManager::new(db.as_ref())).await.unwrap();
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
        crate::access_foundation_backfill::backfill_access_foundation(db.as_ref())
            .await
            .unwrap();
        assert_eq!(rows(&db, CONSUMERS).await.len(), 2);
        test.cleanup().await;
    }

    /// The upgrade runs while the previous binary serves: it holds writes to
    /// the tables it puts triggers on for as long as its DDL takes, and never
    /// holds reads of those a later migration of the series leaves alone.
    #[tokio::test]
    async fn the_upgrade_lets_reads_through() {
        use sea_orm::TransactionTrait;

        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model upgrade reads: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        // Phase 2 references these tables, so it comes off first.
        super::super::m20261221_000003_vault_agent_keys::roll_back_if_applied(&SchemaManager::new(db.as_ref())).await.unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration.down(&SchemaManager::new(db.as_ref())).await.unwrap();
        Migration.down(&SchemaManager::new(db.as_ref())).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();

        // The upgrade has run every statement and not committed yet.
        let upgrade = db.begin().await.unwrap();
        upgrade
            .execute_unprepared(&format!("{}{UP}{KEEP_DELETED_SOURCES}", up_locks()))
            .await
            .unwrap();
        for table in [
            "sandboxes",
            "sandbox_access_services",
            "access_bundles",
            "access_vaults",
            "sandbox_service_grants",
            "access_sessions",
        ] {
            // A later migration of the series that renames or alters a table
            // holds its reads too, by design (see `LATER_IN_SERIES`).
            if LATER_IN_SERIES
                .iter()
                .any(|later| later.contains(&format!("'{table}'")))
            {
                continue;
            }
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                db.execute_unprepared(&format!("SELECT count(*) FROM {table}")),
            )
            .await
            .unwrap_or_else(|_| panic!("a read of {table} waited for the upgrade"))
            .unwrap();
        }
        upgrade.commit().await.unwrap();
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
        // Each relation held at least in SHARE ROW EXCLUSIVE mode, and the
        // ones held in ACCESS EXCLUSIVE mode, which holds reads off too.
        let held = |tx: sea_orm::DatabaseTransaction| async move {
            tx.execute_unprepared(&up_locks()).await.unwrap();
            let locks = tx
                .query_all(Statement::from_string(
                    DbBackend::Postgres,
                    "SELECT c.relname::text, l.mode::text FROM pg_locks l \
                     JOIN pg_class c ON c.oid = l.relation \
                     WHERE l.pid = pg_backend_pid() AND l.granted \
                       AND l.mode IN ('ShareRowExclusiveLock', 'AccessExclusiveLock')",
                ))
                .await
                .unwrap()
                .iter()
                .map(|row| {
                    (
                        row.try_get_by_index::<String>(0).unwrap(),
                        row.try_get_by_index::<String>(1).unwrap(),
                    )
                })
                .collect::<Vec<_>>();
            tx.rollback().await.unwrap();
            let exclusive: Vec<String> = locks
                .iter()
                .filter(|(_, mode)| mode == "AccessExclusiveLock")
                .map(|(name, _)| name.clone())
                .collect();
            let names: Vec<String> = locks.into_iter().map(|(name, _)| name).collect();
            (names, exclusive)
        };
        let existing = [
            "sandboxes",
            "sandbox_access_services",
            "access_bundles",
            "access_vaults",
            "sandbox_service_grants",
            "access_sessions",
        ];
        let created = [
            "access_consumers",
            "access_service_revisions",
            "access_bundle_revisions",
            "access_bundle_revision_services",
            "access_vault_services",
            "access_foundation_backfill",
            "access_foundation_deleted_grants",
            "access_foundation_deleted_sessions",
        ];

        let (rerun, exclusive) = held(db.begin().await.unwrap()).await;
        let reads_held: Vec<&String> = exclusive
            .iter()
            .filter(|name| {
                !LATER_IN_SERIES
                    .iter()
                    .any(|list| list.contains(&format!("'{name}'")))
            })
            .collect();
        assert!(
            reads_held.is_empty(),
            "only a later migration's relations are held against reads: {reads_held:?}"
        );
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
        super::super::m20261221_000003_vault_agent_keys::roll_back_if_applied(&SchemaManager::new(db.as_ref())).await.unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration
            .down(&SchemaManager::new(db.as_ref()))
            .await
            .unwrap();
        Migration.down(&SchemaManager::new(db.as_ref())).await.unwrap();
        let (first, _) = held(db.begin().await.unwrap()).await;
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

    /// A table held past the retries fails the downgrade with an error that
    /// says it is still in use and names every table it tried to take.
    #[tokio::test]
    async fn the_downgrade_names_the_tables_it_could_not_lock() {
        use sea_orm::TransactionTrait;

        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model downgrade lock error: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        let holder = db.begin().await.unwrap();
        holder
            .execute_unprepared("SELECT count(*) FROM access_vaults")
            .await
            .unwrap();

        let downgrade = db.begin().await.unwrap();
        let error = downgrade
            .execute_unprepared(&lock_down_relations(1))
            .await
            .expect_err("access_vaults is read, so it cannot be locked exclusively")
            .to_string();
        downgrade.rollback().await.unwrap();
        holder.rollback().await.unwrap();

        assert!(error.contains("still in use after 0.1 seconds"), "{error}");
        for table in ["access_vaults", "access_consumers", "sandboxes"] {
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
        super::super::m20261221_000003_vault_agent_keys::roll_back_if_applied(&manager).await.unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration
            .down(&manager)
            .await
            .unwrap();
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();
        upgrade(db.as_ref()).await;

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
        super::super::m20261221_000003_vault_agent_keys::roll_back_if_applied(&manager).await.unwrap();
        super::super::m20261221_000002_access_data_model_references::Migration
            .down(&manager)
            .await
            .unwrap();
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();
        upgrade(db.as_ref()).await;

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
