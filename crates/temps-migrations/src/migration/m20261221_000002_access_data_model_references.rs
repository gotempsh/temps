// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Phase 2 of ADR-131: sessions and grants reference the consolidated access
//! model, and the tables lose their `sandbox_` prefix.
//!
//! - `sandbox_service_grants` becomes `access_grants` and
//!   `sandbox_access_services` becomes `access_services`. The old names stay as
//!   automatically updatable views with the previous column list, so the
//!   previous binary keeps reading, writing and locking rows through them
//!   (ADR-103 did the same for runtime records). Triggers, indexes and foreign
//!   keys follow the renamed tables; the trigger functions that named the old
//!   tables are rewritten to the new names.
//! - `access_grants` and `access_sessions` get `access_consumer_id`, which
//!   references `access_consumers`. Sessions already have a `consumer_id`
//!   column (the sandbox's public ID, still read by the previous binary),
//!   hence the longer name. A trigger fills it for rows the previous binary
//!   inserts; existing rows are filled afterwards in committed batches
//!   (`backfill_access_consumer_references`), never under this migration's
//!   locks.
//! - A grant's `(service_id, service_version)` references the service
//!   revision it enforces and a session's `(bundle_id, bundle_version)` the
//!   bundle revision it was approved for.
//! - None of these three references is a foreign key yet when this migration
//!   commits. The consumers and revisions they point at are written by the
//!   foundation copy, which runs after the upgrade commits, so a foreign key
//!   added here would refuse a new grant or session for a sandbox, service
//!   or bundle the copy has not reached. The step that follows the copy adds
//!   them `NOT VALID` and validates them ([`add_post_copy_foreign_keys`]);
//!   until then the readers fall back to the deterministic consumer ID and
//!   the live service or bundle.
//! - Revisions become strict: a content change without a new version is
//!   refused instead of amending the recorded revision.
//! - `access_consumers` gains the `api_key` kind (ADR-132). Nothing issues
//!   one yet. The table holds one row per sandbox, so its new foreign key and
//!   checks are also added `NOT VALID` and validated afterwards; the column
//!   needs no unique index, because `access_consumer_id` derives the primary
//!   key from it. Its lookup index is built concurrently by the maintenance.
//!
//! `down` restores the previous schema. It refuses while a consumer of kind
//! `api_key` exists, since that history has no place in the old schema.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// Constraints added `NOT VALID`, here or by [`add_post_copy_foreign_keys`],
/// and validated after the foundation copy completes, as (constraint, table).
pub const ACCESS_REFERENCE_CONSTRAINTS: &[(&str, &str)] = &[
    ("access_grants_access_consumer_id_fkey", "access_grants"),
    ("access_sessions_access_consumer_id_fkey", "access_sessions"),
    ("access_grants_service_revision", "access_grants"),
    ("access_grants_consumer_matches", "access_grants"),
    ("access_sessions_bundle_revision", "access_sessions"),
    ("access_sessions_consumer_matches", "access_sessions"),
    ("access_consumers_api_key_id_fkey", "access_consumers"),
    ("access_consumer_target", "access_consumers"),
    ("access_consumer_id", "access_consumers"),
];

/// The foreign keys added once the foundation copy is complete, as
/// (constraint, table, definition). `down` drops each with its column or by
/// name, so it is correct whether or not they were added yet.
pub const POST_COPY_FOREIGN_KEYS: &[(&str, &str, &str)] = &[
    (
        "access_grants_access_consumer_id_fkey",
        "access_grants",
        "FOREIGN KEY (access_consumer_id) REFERENCES access_consumers(id) ON DELETE CASCADE",
    ),
    (
        "access_sessions_access_consumer_id_fkey",
        "access_sessions",
        "FOREIGN KEY (access_consumer_id) REFERENCES access_consumers(id) ON DELETE CASCADE",
    ),
    (
        "access_grants_service_revision",
        "access_grants",
        "FOREIGN KEY (service_id, service_version) \
         REFERENCES access_service_revisions(service_id, revision)",
    ),
    (
        "access_sessions_bundle_revision",
        "access_sessions",
        "FOREIGN KEY (bundle_id, bundle_version) \
         REFERENCES access_bundle_revisions(bundle_id, revision)",
    ),
];

/// What [`add_post_copy_foreign_keys`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostCopyForeignKeys {
    /// The schema has no reference columns (older, or downgraded): nothing
    /// to add.
    NotApplicable,
    /// Asked to stop before adding them all; a rerun adds the rest.
    Stopped,
    /// Every one is present.
    Added,
}

/// Add the [`POST_COPY_FOREIGN_KEYS`] missing from the schema, `NOT VALID`:
/// enforced for every write from then on, and validated separately against
/// existing rows. Call only once the foundation copy is complete. Each is one
/// short transaction (`SHARE ROW EXCLUSIVE` on both tables, which lets reads
/// through) bounded by a lock timeout; a rerun skips what is there. Checks
/// `stop` before each transaction.
pub async fn add_post_copy_foreign_keys(
    db: &sea_orm::DatabaseConnection,
    stop: &(dyn Fn() -> bool + Send + Sync),
) -> Result<PostCopyForeignKeys, DbErr> {
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement, TransactionTrait};
    if !crate::access_consumer_backfill::references_present(db).await? {
        return Ok(PostCopyForeignKeys::NotApplicable);
    }
    for &(constraint, table, definition) in POST_COPY_FOREIGN_KEYS {
        if stop() {
            return Ok(PostCopyForeignKeys::Stopped);
        }
        let tx = db.begin().await?;
        tx.execute_unprepared("SET LOCAL lock_timeout='5s'; SET LOCAL statement_timeout='60s'")
            .await?;
        let present = tx
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT EXISTS (SELECT 1 FROM pg_constraint \
                  WHERE conrelid = to_regclass($1) AND conname = $2) AS present",
                [table.into(), constraint.into()],
            ))
            .await?
            .map(|row| row.try_get::<bool>("", "present"))
            .transpose()?
            .unwrap_or(false);
        if !present {
            tx.execute_unprepared(&format!(
                "ALTER TABLE {table} ADD CONSTRAINT {constraint} {definition} NOT VALID"
            ))
            .await?;
        }
        tx.commit().await?;
    }
    Ok(PostCopyForeignKeys::Added)
}

/// Grants and sessions whose service or bundle version has no recorded
/// revision once the foundation copy is complete, so the revision references
/// cannot be validated. The previous schema let a grant or session name a
/// version newer than its service's or bundle's current one (or zero), which
/// no revision records: the copy rebuilds older versions from history, and a
/// later version change would collide with one invented now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnrecordedReferences {
    /// Up to [`UNRECORDED_LISTED`] grant IDs, in ID order.
    pub grants: Vec<String>,
    /// Up to [`UNRECORDED_LISTED`] session IDs, in ID order.
    pub sessions: Vec<String>,
}

impl UnrecordedReferences {
    pub fn is_empty(&self) -> bool {
        self.grants.is_empty() && self.sessions.is_empty()
    }
}

/// How many IDs of each kind [`unrecorded_references`] lists.
pub const UNRECORDED_LISTED: i64 = 20;

/// Rows of a table read per batch of [`unrecorded_references`].
const UNRECORDED_BATCH: i64 = 5_000;

/// What [`unrecorded_references`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnrecordedScan {
    /// Asked to stop before the scan reached the end of both tables; a
    /// rerun scans them again.
    Stopped,
    /// Both tables were scanned.
    Scanned(UnrecordedReferences),
}

/// Each table, with the statement that reads one batch after a key: the last
/// key of the batch (none once the table is walked) and, in ID order, up to
/// `$3` IDs in it whose reference no revision records. The batch is read by
/// primary key and each of its rows looked up through the revisions' primary
/// key. Rows with a NULL in the reference are skipped, as the foreign keys
/// skip them.
const UNRECORDED_TABLES: [(&str, &str); 2] = [
    (
        "access_grants",
        "WITH batch AS MATERIALIZED (\
          SELECT id, service_id, service_version FROM access_grants \
          WHERE ($1::text IS NULL OR id > $1) ORDER BY id LIMIT $2) \
         SELECT (SELECT max(id) FROM batch) AS last_id, ARRAY(\
          SELECT b.id FROM batch b WHERE NOT EXISTS (\
           SELECT 1 FROM access_service_revisions r \
           WHERE r.service_id = b.service_id AND r.revision = b.service_version) \
          ORDER BY b.id LIMIT $3) AS unrecorded",
    ),
    (
        "access_sessions",
        "WITH batch AS MATERIALIZED (\
          SELECT id, bundle_id, bundle_version FROM access_sessions \
          WHERE ($1::text IS NULL OR id > $1) ORDER BY id LIMIT $2) \
         SELECT (SELECT max(id) FROM batch) AS last_id, ARRAY(\
          SELECT b.id FROM batch b \
          WHERE b.bundle_id IS NOT NULL AND b.bundle_version IS NOT NULL AND NOT EXISTS (\
           SELECT 1 FROM access_bundle_revisions r \
           WHERE r.bundle_id = b.bundle_id AND r.revision = b.bundle_version) \
          ORDER BY b.id LIMIT $3) AS unrecorded",
    ),
];

/// The [`UnrecordedReferences`] of the schema. Walks each table by primary
/// key in batches of its own short transaction, bounded by a lock and a
/// statement timeout, and checks `stop` before each: a scan of a large
/// table can take longer than a shutdown or handover waits. A table stops
/// being read once [`UNRECORDED_LISTED`] of its IDs are found.
pub async fn unrecorded_references(
    db: &sea_orm::DatabaseConnection,
    stop: &(dyn Fn() -> bool + Send + Sync),
) -> Result<UnrecordedScan, DbErr> {
    unrecorded_references_in_batches(db, UNRECORDED_BATCH, stop).await
}

pub(crate) async fn unrecorded_references_in_batches(
    db: &sea_orm::DatabaseConnection,
    batch_size: i64,
    stop: &(dyn Fn() -> bool + Send + Sync),
) -> Result<UnrecordedScan, DbErr> {
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement, TransactionTrait};
    let mut found = UnrecordedReferences::default();
    for (table, sql) in UNRECORDED_TABLES {
        let listed = match table {
            "access_grants" => &mut found.grants,
            _ => &mut found.sessions,
        };
        // None until a batch has run: '' is a valid key.
        let mut after: Option<String> = None;
        while (listed.len() as i64) < UNRECORDED_LISTED {
            if stop() {
                return Ok(UnrecordedScan::Stopped);
            }
            let tx = db.begin().await?;
            tx.execute_unprepared("SET LOCAL lock_timeout='5s'; SET LOCAL statement_timeout='60s'")
                .await?;
            let wanted = UNRECORDED_LISTED - listed.len() as i64;
            let row = tx
                .query_one(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    sql,
                    [after.clone().into(), batch_size.into(), wanted.into()],
                ))
                .await?
                .ok_or_else(|| {
                    DbErr::Custom(format!(
                        "Looking for unrecorded revisions in {table} after id {after:?} returned no row"
                    ))
                })?;
            let last: Option<String> = row.try_get("", "last_id")?;
            let unrecorded: Vec<String> = row.try_get("", "unrecorded")?;
            tx.commit().await?;
            listed.extend(unrecorded);
            let Some(last) = last else { break };
            after = Some(last);
        }
    }
    Ok(UnrecordedScan::Scanned(found))
}

/// The columns of the old tables, exactly as the previous binary knows them.
const GRANT_COLUMNS: &str = "id, project_id, service_id, sandbox_id, service_version, \
     policy_snapshot, created_by, version, created_at, expires_at, revoked_at, assignment_id";
const SERVICE_COLUMNS: &str = "id, project_id, name, policy, max_ttl_seconds, enabled, \
     credential_encrypted, version, created_at, updated_at, retired_at";

/// Functions whose bodies named the old tables. Renaming leaves their text
/// untouched, so they are rewritten to the storage tables.
const RENAMED_IN_FUNCTIONS: &str = "'access_vault_link_revoked','sandbox_access_service_changed',\
     'revoke_legacy_vault_standalone_consent','fence_vault_membership_consent',\
     'access_vault_audit_attribute'";

/// The grant columns whose change wakes the workers. Every column except
/// `access_consumer_id`, so the backfill does not replan every worker.
const GRANT_CHANGE_COLUMNS: &str = "project_id, service_id, sandbox_id, service_version, \
     policy_snapshot, created_by, version, created_at, expires_at, revoked_at, assignment_id";

/// Every relation `up_sql` alters, renames or replaces, or points a new
/// foreign key at, under the names it may have when the upgrade starts (a
/// first run finds the old tables, a rerun the new ones and the views).
/// The foundation upgrade takes them too, for an upgrade that applies both
/// in one transaction.
pub(super) const UP_RELATIONS: &str = "'access_consumers','api_keys','access_sessions',\
     'access_service_revisions','access_bundle_revisions','sandbox_service_grants',\
     'sandbox_access_services','access_grants','access_services'";

/// The relations the series' later migrations in this binary take. An
/// upgrade applies every pending migration in one transaction, so without
/// them a request of the previous binary holding one and waiting on one of
/// this migration's would make the later migration give up and roll the
/// whole upgrade back. The foundation takes these as well, for an upgrade
/// that starts there.
const LATER_IN_SERIES: &[&str] = &[super::m20261221_000003_vault_agent_keys::UP_RELATIONS];

/// The upgrade's locks, taken before any of its steps. The upgrade runs while
/// the previous binary still serves: an approval there locks a service, then
/// reads and writes grants. An upgrade that renamed the grants table and then
/// waited for the services one would deadlock with it, and Postgres would
/// fail one of the two. So every relation is taken at once or not at all,
/// and a failed attempt rolls back to the savepoint, releasing what it took,
/// and is retried.
fn up_locks() -> String {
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
   IF attempts >= 300 THEN
    RAISE EXCEPTION 'cannot upgrade the access data model references: one of the tables % was still in use after 30 seconds; run the upgrade again when the previous Temps process is idle or stopped', relations;
   END IF;
   PERFORM pg_sleep(0.1);
  END;
 END LOOP;
END $$;
"#
    )
}

fn up_sql() -> String {
    let up_locks = up_locks();
    format!(
        r#"
{up_locks}
ALTER TABLE access_consumers ADD COLUMN IF NOT EXISTS api_key_id integer;
ALTER TABLE access_consumers DROP CONSTRAINT IF EXISTS access_consumers_api_key_id_fkey;
ALTER TABLE access_consumers ADD CONSTRAINT access_consumers_api_key_id_fkey
 FOREIGN KEY (api_key_id) REFERENCES api_keys(id) ON DELETE CASCADE NOT VALID;
ALTER TABLE access_consumers DROP CONSTRAINT IF EXISTS access_consumer_target;
ALTER TABLE access_consumers ADD CONSTRAINT access_consumer_target CHECK (
 (kind = 'sandbox' AND sandbox_id IS NOT NULL AND api_key_id IS NULL)
 OR (kind = 'api_key' AND api_key_id IS NOT NULL AND sandbox_id IS NULL)) NOT VALID;
ALTER TABLE access_consumers DROP CONSTRAINT IF EXISTS access_consumer_id;
ALTER TABLE access_consumers ADD CONSTRAINT access_consumer_id
 CHECK (id = 'consumer_' || kind || '_' || COALESCE(sandbox_id, api_key_id)) NOT VALID;

DO $$ BEGIN
 IF to_regclass('access_grants') IS NULL THEN
  ALTER TABLE sandbox_service_grants RENAME TO access_grants;
 END IF;
 IF to_regclass('access_services') IS NULL THEN
  ALTER TABLE sandbox_access_services RENAME TO access_services;
 END IF;
END $$;
CREATE OR REPLACE VIEW sandbox_service_grants AS SELECT {GRANT_COLUMNS} FROM access_grants;
CREATE OR REPLACE VIEW sandbox_access_services AS SELECT {SERVICE_COLUMNS} FROM access_services;
DO $$ DECLARE definition text; BEGIN
 FOR definition IN SELECT pg_get_functiondef(p.oid) FROM pg_proc p
  JOIN pg_namespace n ON n.oid = p.pronamespace
  WHERE n.nspname = current_schema() AND p.proname IN ({RENAMED_IN_FUNCTIONS})
 LOOP
  EXECUTE replace(replace(definition, 'sandbox_service_grants', 'access_grants'),
                  'sandbox_access_services', 'access_services');
 END LOOP;
END $$;

-- The foreign keys of this column and of the revision references point at
-- rows the foundation copy writes after the upgrade commits, so they are
-- added by the step that follows that copy (`POST_COPY_FOREIGN_KEYS`).
ALTER TABLE access_grants ADD COLUMN IF NOT EXISTS access_consumer_id text;
ALTER TABLE access_sessions ADD COLUMN IF NOT EXISTS access_consumer_id text;
ALTER TABLE access_grants DROP CONSTRAINT IF EXISTS access_grants_consumer_matches;
ALTER TABLE access_grants ADD CONSTRAINT access_grants_consumer_matches CHECK (
 access_consumer_id IS NULL OR sandbox_id IS NULL
 OR access_consumer_id = 'consumer_sandbox_' || sandbox_id) NOT VALID;
ALTER TABLE access_sessions DROP CONSTRAINT IF EXISTS access_sessions_consumer_matches;
ALTER TABLE access_sessions ADD CONSTRAINT access_sessions_consumer_matches CHECK (
 access_consumer_id IS NULL OR sandbox_id IS NULL
 OR access_consumer_id = 'consumer_sandbox_' || sandbox_id) NOT VALID;

-- Rows the previous binary inserts name only their sandbox.
CREATE OR REPLACE FUNCTION access_fill_consumer() RETURNS trigger
LANGUAGE plpgsql AS $$ BEGIN
 IF NEW.access_consumer_id IS NULL AND NEW.sandbox_id IS NOT NULL THEN
  NEW.access_consumer_id := 'consumer_sandbox_' || NEW.sandbox_id;
 END IF;
 RETURN NEW;
END $$;
DROP TRIGGER IF EXISTS access_grants_fill_consumer ON access_grants;
CREATE TRIGGER access_grants_fill_consumer BEFORE INSERT ON access_grants
 FOR EACH ROW EXECUTE FUNCTION access_fill_consumer();
DROP TRIGGER IF EXISTS access_sessions_fill_consumer ON access_sessions;
CREATE TRIGGER access_sessions_fill_consumer BEFORE INSERT ON access_sessions
 FOR EACH ROW EXECUTE FUNCTION access_fill_consumer();

-- Filling the consumer reference changes nothing a worker enforces.
DROP TRIGGER IF EXISTS sandbox_access_grant_revision ON access_grants;
CREATE TRIGGER sandbox_access_grant_revision AFTER UPDATE OF {GRANT_CHANGE_COLUMNS} ON access_grants
 FOR EACH ROW EXECUTE FUNCTION sandbox_access_grant_changed();

-- A recorded revision never changes: new content needs a new version. A
-- content change that keeps the version is refused whether or not the
-- revision is recorded yet (the foundation copy may not have reached the
-- row), and the first version change of a row the copy has not reached
-- still records the version it replaces, as phase 1's functions do. NULL
-- members of `service_ids` are no members.
CREATE OR REPLACE FUNCTION access_service_record_revision() RETURNS trigger
LANGUAGE plpgsql AS $$ BEGIN
 IF TG_OP = 'UPDATE' AND OLD.version IS NOT DISTINCT FROM NEW.version
    AND (OLD.policy IS DISTINCT FROM NEW.policy OR OLD.max_ttl_seconds IS DISTINCT FROM NEW.max_ttl_seconds)
 THEN
  RAISE EXCEPTION 'Access service % version % changed its policy or lifetime without a new version; save the change as a new version', NEW.id, NEW.version
   USING ERRCODE = 'integrity_constraint_violation';
 END IF;
 IF TG_OP = 'UPDATE' AND OLD.version IS DISTINCT FROM NEW.version THEN
  INSERT INTO access_service_revisions(service_id, revision, policy, max_ttl_seconds, recorded_at)
   VALUES (OLD.id, OLD.version, OLD.policy, OLD.max_ttl_seconds, OLD.updated_at)
   ON CONFLICT (service_id, revision) DO NOTHING;
 END IF;
 INSERT INTO access_service_revisions(service_id, revision, policy, max_ttl_seconds, recorded_at)
  VALUES (NEW.id, NEW.version, NEW.policy, NEW.max_ttl_seconds, NEW.updated_at)
  ON CONFLICT (service_id, revision) DO NOTHING;
 IF NOT FOUND AND EXISTS (
  SELECT 1 FROM access_service_revisions r
  WHERE r.service_id = NEW.id AND r.revision = NEW.version
    AND (r.policy IS DISTINCT FROM NEW.policy OR r.max_ttl_seconds IS DISTINCT FROM NEW.max_ttl_seconds))
 THEN
  RAISE EXCEPTION 'Access service % revision % is already recorded with a different policy or lifetime; save the change as a new version', NEW.id, NEW.version
   USING ERRCODE = 'integrity_constraint_violation';
 END IF;
 RETURN NULL;
END $$;

CREATE OR REPLACE FUNCTION access_bundle_record_revision() RETURNS trigger
LANGUAGE plpgsql AS $$ BEGIN
 IF TG_OP = 'UPDATE' AND OLD.version IS NOT DISTINCT FROM NEW.version
    AND (OLD.vault_id IS DISTINCT FROM NEW.vault_id OR OLD.name IS DISTINCT FROM NEW.name
         OR OLD.ttl_seconds IS DISTINCT FROM NEW.ttl_seconds
         OR ARRAY(SELECT DISTINCT m FROM unnest(OLD.service_ids) AS m WHERE m IS NOT NULL ORDER BY 1)
            IS DISTINCT FROM ARRAY(SELECT DISTINCT m FROM unnest(NEW.service_ids) AS m WHERE m IS NOT NULL ORDER BY 1))
 THEN
  RAISE EXCEPTION 'Access bundle % version % changed its name, lifetime or services without a new version; save the change as a new version', NEW.id, NEW.version
   USING ERRCODE = 'integrity_constraint_violation';
 END IF;
 IF TG_OP = 'UPDATE' AND OLD.version IS DISTINCT FROM NEW.version THEN
  INSERT INTO access_bundle_revisions(bundle_id, revision, vault_id, name, ttl_seconds, recorded_at)
   VALUES (OLD.id, OLD.version, OLD.vault_id, OLD.name, OLD.ttl_seconds, OLD.updated_at)
   ON CONFLICT (bundle_id, revision) DO NOTHING;
  IF FOUND THEN
   INSERT INTO access_bundle_revision_services(bundle_id, revision, service_id)
    SELECT OLD.id, OLD.version, m FROM unnest(OLD.service_ids) AS m WHERE m IS NOT NULL
    ON CONFLICT DO NOTHING;
  END IF;
 END IF;
 INSERT INTO access_bundle_revisions(bundle_id, revision, vault_id, name, ttl_seconds, recorded_at)
  VALUES (NEW.id, NEW.version, NEW.vault_id, NEW.name, NEW.ttl_seconds, NEW.updated_at)
  ON CONFLICT (bundle_id, revision) DO NOTHING;
 IF FOUND THEN
  INSERT INTO access_bundle_revision_services(bundle_id, revision, service_id)
   SELECT NEW.id, NEW.version, m FROM unnest(NEW.service_ids) AS m WHERE m IS NOT NULL
   ON CONFLICT DO NOTHING;
 ELSIF EXISTS (
  SELECT 1 FROM access_bundle_revisions r
  WHERE r.bundle_id = NEW.id AND r.revision = NEW.version
    AND (r.vault_id IS DISTINCT FROM NEW.vault_id OR r.name IS DISTINCT FROM NEW.name
         OR r.ttl_seconds IS DISTINCT FROM NEW.ttl_seconds))
  OR ARRAY(SELECT s.service_id FROM access_bundle_revision_services s
           WHERE s.bundle_id = NEW.id AND s.revision = NEW.version ORDER BY 1)
     IS DISTINCT FROM ARRAY(SELECT DISTINCT m FROM unnest(NEW.service_ids) AS m WHERE m IS NOT NULL ORDER BY 1)
 THEN
  RAISE EXCEPTION 'Access bundle % revision % is already recorded with a different name, lifetime or services; save the change as a new version', NEW.id, NEW.version
   USING ERRCODE = 'integrity_constraint_violation';
 END IF;
 RETURN NULL;
END $$;
"#
    )
}

/// The downgrade's locks, taken before any of its steps. A view the
/// downgrade drops is locked too: a query through it would otherwise take the
/// view, wait for a locked table, and deadlock with the `DROP VIEW`.
const DOWN_LOCKS: &str = r#"
-- Take every table and view the steps below alter or drop, and every table
-- their foreign keys point at, before any of them, so no new consumer is created between
-- the check and the drop of the column it needs. The locks are taken all at
-- once or not at all: holding one table while waiting for another could
-- deadlock with a write under way (an approval writes a session, then its
-- grants; a key change locks its row, then writes), and Postgres would fail
-- one of the two. A failed attempt rolls back to the savepoint, which
-- releases what it took, and is retried.
DO $$
DECLARE
 attempts integer := 0;
BEGIN
 LOOP
  BEGIN
   LOCK TABLE access_consumers, access_sessions, access_grants, access_services,
    api_keys, access_service_revisions, access_bundle_revisions,
    sandbox_service_grants, sandbox_access_services
    IN ACCESS EXCLUSIVE MODE NOWAIT;
   RETURN;
  EXCEPTION WHEN lock_not_available THEN
   attempts := attempts + 1;
   IF attempts >= 300 THEN
    RAISE EXCEPTION 'cannot downgrade the access data model references: access consumers, sessions, grants or services were still in use after 30 seconds; stop every Temps process using this database and run the downgrade again';
   END IF;
   PERFORM pg_sleep(0.1);
  END;
 END LOOP;
END $$;
"#;

/// Every relation `down_sql` alters or drops, or points a dropped foreign key
/// at: `DOWN_LOCKS` must hold each of them.
#[cfg(test)]
const DOWN_TOUCHES: &[&str] = &[
    "access_consumers",
    "access_sessions",
    "access_grants",
    "access_services",
    "api_keys",
    "access_service_revisions",
    "access_bundle_revisions",
    "sandbox_service_grants",
    "sandbox_access_services",
];

fn down_sql() -> String {
    let phase1_revision_functions =
        super::m20261221_000001_access_data_model_foundation::RECORD_REVISION_FUNCTIONS;
    format!(
        r#"
{DOWN_LOCKS}-- Through the partial `api_key_id` index, not a scan of one row per sandbox;
-- every API key consumer has `api_key_id` (`access_consumer_target`). The
-- count runs only to word the refusal.
DO $$ DECLARE agents bigint; BEGIN
 IF EXISTS (SELECT 1 FROM access_consumers WHERE api_key_id IS NOT NULL) THEN
  SELECT count(*) INTO agents FROM access_consumers WHERE api_key_id IS NOT NULL;
  RAISE EXCEPTION 'Cannot downgrade the access data model references: % API key consumers exist and the previous schema has no place for them', agents;
 END IF;
END $$;

-- Phase 1's amending revision triggers, exactly as phase 1 creates them.
{phase1_revision_functions}
DROP TRIGGER IF EXISTS sandbox_access_grant_revision ON access_grants;
CREATE TRIGGER sandbox_access_grant_revision AFTER UPDATE ON access_grants
 FOR EACH ROW EXECUTE FUNCTION sandbox_access_grant_changed();
DROP TRIGGER IF EXISTS access_grants_fill_consumer ON access_grants;
DROP TRIGGER IF EXISTS access_sessions_fill_consumer ON access_sessions;
DROP FUNCTION IF EXISTS access_fill_consumer();
ALTER TABLE access_sessions DROP CONSTRAINT IF EXISTS access_sessions_bundle_revision;
ALTER TABLE access_grants DROP CONSTRAINT IF EXISTS access_grants_service_revision;
ALTER TABLE access_sessions DROP CONSTRAINT IF EXISTS access_sessions_consumer_matches;
ALTER TABLE access_grants DROP CONSTRAINT IF EXISTS access_grants_consumer_matches;
DROP INDEX IF EXISTS access_sessions_consumer;
DROP INDEX IF EXISTS access_grants_consumer;
DROP INDEX IF EXISTS access_sessions_consumer_unfilled;
DROP INDEX IF EXISTS access_grants_consumer_unfilled;
ALTER TABLE access_sessions DROP COLUMN IF EXISTS access_consumer_id;
ALTER TABLE access_grants DROP COLUMN IF EXISTS access_consumer_id;

DO $$ DECLARE definition text; BEGIN
 FOR definition IN SELECT pg_get_functiondef(p.oid) FROM pg_proc p
  JOIN pg_namespace n ON n.oid = p.pronamespace
  WHERE n.nspname = current_schema() AND p.proname IN ({RENAMED_IN_FUNCTIONS})
 LOOP
  EXECUTE replace(replace(definition, 'access_grants', 'sandbox_service_grants'),
                  'access_services', 'sandbox_access_services');
 END LOOP;
END $$;
DROP VIEW IF EXISTS sandbox_service_grants;
DROP VIEW IF EXISTS sandbox_access_services;
ALTER TABLE access_grants RENAME TO sandbox_service_grants;
ALTER TABLE access_services RENAME TO sandbox_access_services;

-- One command, so both restored checks are validated in a single pass over
-- the table rather than one each.
ALTER TABLE access_consumers
 DROP CONSTRAINT IF EXISTS access_consumer_id,
 DROP CONSTRAINT IF EXISTS access_consumer_target,
 DROP COLUMN IF EXISTS api_key_id,
 ADD CONSTRAINT access_consumer_target CHECK (kind = 'sandbox' AND sandbox_id IS NOT NULL),
 ADD CONSTRAINT access_consumer_id CHECK (id = 'consumer_' || kind || '_' || sandbox_id);
"#
    )
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(&up_sql())
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(&down_sql())
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, DbBackend, Statement};

    /// Written by the previous binary before the upgrade: a service at version
    /// 2 whose older grant still holds version 1, a bundle with a session, and
    /// the grants of that session.
    const PRE_UPGRADE: &str = r#"
INSERT INTO users(id,name,email) VALUES(9951,'Fixture','access-references-fixture@example.com');
INSERT INTO projects(id,name,repo_name,repo_owner,directory,main_branch,preset,slug,created_at,updated_at)
 VALUES(9951,'Fixture','repo','owner','/','main','nodejs','access-references-fixture',now(),now());
INSERT INTO sandboxes(id,public_id,name,user_id,project_id,status,backend) VALUES
 (9951,'sbx_refs_one','One',9951,9951,'running','docker'),
 (9952,'sbx_refs_two','Two',9951,9951,'running','docker');
INSERT INTO sandbox_access_services(id,project_id,name,policy,max_ttl_seconds,enabled,credential_encrypted,version)
 VALUES('svc_refs',9951,'Refs','{"v":1}',600,true,'encrypted-fixture',1);
UPDATE sandbox_access_services SET policy='{"v":2}', version=2 WHERE id='svc_refs';
INSERT INTO access_vaults(id,name,service_ids) VALUES('vault_refs','Refs',ARRAY['svc_refs']);
INSERT INTO access_bundles(id,vault_id,name,service_ids,ttl_seconds,version)
 VALUES('bundle_refs','vault_refs','Refs',ARRAY['svc_refs'],600,1);
INSERT INTO sandbox_service_grants(id,project_id,service_id,sandbox_id,service_version,policy_snapshot,created_by,expires_at) VALUES
 ('grant_refs_a',9951,'svc_refs',9951,1,'{"v":1}',9951,now()+interval '1 hour'),
 ('grant_refs_b',9951,'svc_refs',9952,2,'{"v":2}',9951,now()+interval '1 hour'),
 ('grant_refs_c',9951,'svc_refs',9952,2,'{"v":2}',9951,now()+interval '1 hour');
INSERT INTO access_sessions(id,vault_id,bundle_id,bundle_name,bundle_version,consumer_kind,consumer_id,sandbox_id,created_by,consent,grant_ids,created_at,expires_at)
 VALUES('session_refs','vault_refs','bundle_refs','Refs',1,'sandbox','sbx_refs_two',9952,9951,'{}',ARRAY['grant_refs_b'],now(),now()+interval '1 hour');
"#;

    async fn strings(db: &sea_orm::DatabaseConnection, sql: &str) -> Vec<String> {
        db.query_all(Statement::from_string(DbBackend::Postgres, sql))
            .await
            .unwrap()
            .iter()
            .map(|row| row.try_get_by_index::<String>(0).unwrap())
            .collect()
    }

    async fn relkind(db: &sea_orm::DatabaseConnection, name: &str) -> String {
        strings(
            db,
            &format!("SELECT coalesce((SELECT relkind::text FROM pg_class WHERE oid = to_regclass('{name}')), '-')"),
        )
        .await
        .remove(0)
    }

    /// The scan for versions no revision records reads its tables in
    /// batches: any batch size lists the same IDs, and a stop between two
    /// batches ends it before the tables are walked.
    #[tokio::test]
    async fn the_unrecorded_scan_lists_the_same_ids_in_any_batch_and_stops_between_them() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model unrecorded scan: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        db.execute_unprepared(
            r#"INSERT INTO users(id,name,email) VALUES(9971,'Fixture','unrecorded-scan@example.com');
               INSERT INTO projects(id,name,repo_name,repo_owner,directory,main_branch,preset,slug,created_at,updated_at)
                VALUES(9971,'Fixture','repo','owner','/','main','nodejs','unrecorded-scan',now(),now());
               INSERT INTO sandboxes(id,public_id,name,user_id,project_id,status,backend)
                VALUES(9971,'sbx_unrecorded','Scan',9971,9971,'running','docker');
               INSERT INTO access_services(id,project_id,name,policy,max_ttl_seconds,enabled,credential_encrypted,version)
                VALUES('svc_unrecorded',9971,'Scan','{"v":1}',600,true,'encrypted-fixture',1);
               INSERT INTO access_vaults(id,project_id,name,service_ids)
                VALUES('vault_unrecorded',9971,'Scan',ARRAY['svc_unrecorded']);
               INSERT INTO access_bundles(id,project_id,vault_id,name,service_ids,ttl_seconds,version)
                VALUES('bundle_unrecorded',9971,'vault_unrecorded','Scan',ARRAY['svc_unrecorded'],60,1);
               INSERT INTO access_grants(id,project_id,service_id,sandbox_id,service_version,policy_snapshot,created_by,expires_at)
                SELECT 'grant_scan_' || n, 9971, 'svc_unrecorded', 9971, v, '{"v":1}', 9971, now()+interval '1 hour'
                FROM (VALUES (1, 1), (2, 5), (3, 1), (4, 7), (5, 1)) AS g(n, v);
               INSERT INTO access_sessions(id,project_id,vault_id,bundle_id,bundle_name,bundle_version,consumer_kind,consumer_id,sandbox_id,created_by,consent,grant_ids,created_at,expires_at)
                SELECT 'session_scan_' || n, 9971, 'vault_unrecorded', 'bundle_unrecorded', 'Scan', v, 'sandbox',
                       'sbx_unrecorded', 9971, 9971, '{}', ARRAY['grant_scan_1'], now(), now()+interval '1 hour'
                FROM (VALUES (1, 1), (2, 9), (3, 1)) AS s(n, v);"#,
        )
        .await
        .unwrap();

        let expected = UnrecordedScan::Scanned(UnrecordedReferences {
            grants: vec!["grant_scan_2".into(), "grant_scan_4".into()],
            sessions: vec!["session_scan_2".into()],
        });
        for batch_size in [1, 2, UNRECORDED_BATCH] {
            assert_eq!(
                unrecorded_references_in_batches(db.as_ref(), batch_size, &|| false)
                    .await
                    .unwrap(),
                expected,
                "batches of {batch_size}"
            );
        }

        // Asked to stop after two batches of one grant, with three grants
        // and every session still to read.
        let checks = AtomicUsize::new(0);
        let after_two = || checks.fetch_add(1, Ordering::SeqCst) >= 2;
        assert_eq!(
            unrecorded_references_in_batches(db.as_ref(), 1, &after_two)
                .await
                .unwrap(),
            UnrecordedScan::Stopped
        );
        assert_eq!(checks.load(Ordering::SeqCst), 3, "no batch after the stop");
        drop(db);
        test.cleanup().await;
    }

    #[tokio::test]
    async fn previous_binary_keeps_working_and_references_hold() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model references: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        let manager = SchemaManager::new(db.as_ref());

        // Start from the schema before this migration, with existing history.
        // Agent keys build on it, so they come off first.
        super::super::m20261221_000003_vault_agent_keys::Migration
            .down(&manager)
            .await
            .unwrap();
        Migration.down(&manager).await.unwrap();
        assert_eq!(relkind(&db, "sandbox_service_grants").await, "r");
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();
        Migration.up(&manager).await.unwrap();

        // The tables moved; the old names are views over them.
        assert_eq!(relkind(&db, "access_grants").await, "r");
        assert_eq!(relkind(&db, "access_services").await, "r");
        assert_eq!(relkind(&db, "sandbox_service_grants").await, "v");
        assert_eq!(relkind(&db, "sandbox_access_services").await, "v");

        // History is not rewritten under the migration's locks: the batched
        // backfill fills it, one committed batch per row here.
        let unfilled = "SELECT id FROM access_grants WHERE access_consumer_id IS NULL \
             UNION ALL SELECT id FROM access_sessions WHERE access_consumer_id IS NULL ORDER BY 1";
        assert_eq!(strings(&db, unfilled).await.len(), 4);
        // Nothing is filled while the foundation copy is still under way: the
        // consumers the references point at may not all exist yet.
        assert!(crate::access_foundation_copy_pending(&db).await.unwrap());
        let waiting = crate::access_consumer_backfill::backfill_in_batches(&db, 1, &|| false)
            .await
            .unwrap();
        assert!(waiting.foundation_pending, "{waiting:?}");
        assert_eq!((waiting.batches, waiting.sessions, waiting.grants), (0, 0, 0));
        assert_eq!(strings(&db, unfilled).await.len(), 4);
        let copied = crate::backfill_access_foundation(&db).await.unwrap();
        assert!(copied.complete, "{copied:?}");
        assert!(!crate::access_foundation_copy_pending(&db).await.unwrap());
        // Asked to stop after one batch, it commits that batch and returns
        // before starting another.
        let checks = std::sync::atomic::AtomicUsize::new(0);
        let after_one = || checks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 1;
        let summary = crate::access_consumer_backfill::backfill_in_batches(&db, 1, &after_one)
            .await
            .unwrap();
        assert_eq!(
            (summary.sessions, summary.grants, summary.batches, summary.stopped),
            (1, 0, 1, true)
        );
        assert_eq!(strings(&db, unfilled).await.len(), 3);
        let summary = crate::access_consumer_backfill::backfill_in_batches(&db, 1, &|| false)
            .await
            .unwrap();
        assert_eq!(
            (summary.sessions, summary.grants, summary.batches, summary.stopped),
            (0, 3, 3, false)
        );
        assert!(strings(&db, unfilled).await.is_empty());
        assert_eq!(
            strings(&db, "SELECT id || ' ' || access_consumer_id FROM access_grants ORDER BY 1").await,
            [
                "grant_refs_a consumer_sandbox_9951",
                "grant_refs_b consumer_sandbox_9952",
                "grant_refs_c consumer_sandbox_9952",
            ]
        );
        // A second run finds nothing to do, and walks no batch of the
        // history already filled.
        let again = crate::access_consumer_backfill::backfill_in_batches(&db, 1000, &|| false)
            .await
            .unwrap();
        assert_eq!((again.sessions, again.grants, again.batches), (0, 0, 0));

        // The consumer table is not scanned under the migration's locks: its
        // new key and checks wait for the maintenance, like the references.
        assert_eq!(
            strings(&db, "SELECT conname::text FROM pg_constraint WHERE conrelid='access_consumers'::regclass AND NOT convalidated ORDER BY 1").await,
            ["access_consumer_id", "access_consumer_target", "access_consumers_api_key_id_fkey"]
        );
        // The references hold for all history, so once the foreign keys are
        // added the maintenance can validate them.
        let added = add_post_copy_foreign_keys(&db, &|| false).await.unwrap();
        assert_eq!(added, PostCopyForeignKeys::Added);
        let again = add_post_copy_foreign_keys(&db, &|| false).await.unwrap();
        assert_eq!(again, PostCopyForeignKeys::Added, "a rerun skips them");
        for (constraint, table) in ACCESS_REFERENCE_CONSTRAINTS {
            db.execute_unprepared(&format!("ALTER TABLE {table} VALIDATE CONSTRAINT {constraint}"))
                .await
                .unwrap();
        }

        // The previous binary writes through the old names, without the new
        // column; its rows get their consumer, and RETURNING and row locks work.
        let returned = strings(
            &db,
            r#"INSERT INTO sandbox_service_grants(id,project_id,service_id,sandbox_id,service_version,policy_snapshot,created_by,version,created_at,expires_at)
               VALUES('grant_refs_new',9951,'svc_refs',9951,2,'{"v":2}',9951,1,now(),now()+interval '1 hour') RETURNING id"#,
        )
        .await;
        assert_eq!(returned, ["grant_refs_new"]);
        assert_eq!(
            strings(&db, "SELECT access_consumer_id FROM access_grants WHERE id='grant_refs_new'").await,
            ["consumer_sandbox_9951"]
        );
        db.execute_unprepared(
            "BEGIN; SELECT id FROM sandbox_service_grants WHERE id='grant_refs_new' FOR UPDATE; \
             UPDATE sandbox_service_grants SET revoked_at=now(), version=version+1 WHERE id='grant_refs_new'; COMMIT",
        )
        .await
        .unwrap();
        db.execute_unprepared(
            r#"INSERT INTO access_sessions(id,vault_id,bundle_id,bundle_name,bundle_version,consumer_kind,consumer_id,sandbox_id,created_by,consent,grant_ids,created_at,expires_at)
               VALUES('session_refs_new','vault_refs','bundle_refs','Refs',1,'sandbox','sbx_refs_one',9951,9951,'{}',ARRAY['grant_refs_new'],now(),now()+interval '1 hour')"#,
        )
        .await
        .unwrap();
        assert_eq!(
            strings(&db, "SELECT access_consumer_id FROM access_sessions WHERE id='session_refs_new'").await,
            ["consumer_sandbox_9951"]
        );
        let service = strings(
            &db,
            r#"INSERT INTO sandbox_access_services(id,name,policy,max_ttl_seconds) VALUES('svc_refs_new','New','{"n":1}',60) RETURNING id || ' ' || enabled::text || ' ' || version"#,
        )
        .await;
        assert_eq!(service, ["svc_refs_new true 1"]);
        assert_eq!(
            strings(&db, "SELECT service_id || ' ' || revision FROM access_service_revisions WHERE service_id='svc_refs_new'").await,
            ["svc_refs_new 1"]
        );
        // The trigger functions follow the renamed tables.
        assert!(strings(
            &db,
            "SELECT proname::text FROM pg_proc WHERE prosrc LIKE '%sandbox_service_grants%' OR prosrc LIKE '%sandbox_access_services%'"
        )
        .await
        .is_empty());

        // A grant must enforce a recorded revision, and a session be approved
        // for one.
        let unrecorded = db
            .execute_unprepared(
                r#"INSERT INTO access_grants(id,project_id,service_id,sandbox_id,service_version,policy_snapshot,expires_at)
                   VALUES('grant_refs_bad',9951,'svc_refs',9951,7,'{}',now()+interval '1 hour')"#,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(unrecorded.contains("access_grants_service_revision"), "{unrecorded}");
        // A consumer reference must name the grant's own sandbox.
        let mismatched = db
            .execute_unprepared(
                r#"INSERT INTO access_grants(id,project_id,service_id,sandbox_id,service_version,policy_snapshot,expires_at,access_consumer_id)
                   VALUES('grant_refs_bad',9951,'svc_refs',9951,2,'{}',now()+interval '1 hour','consumer_sandbox_9952')"#,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(mismatched.contains("access_grants_consumer_matches"), "{mismatched}");

        // Revisions are strict: changed content needs a new version.
        for refused in [
            r#"UPDATE sandbox_access_services SET policy='{"v":"edited"}' WHERE id='svc_refs'"#,
            "UPDATE access_services SET max_ttl_seconds=300 WHERE id='svc_refs'",
            "UPDATE access_bundles SET name='Renamed' WHERE id='bundle_refs'",
            "UPDATE access_bundles SET service_ids=ARRAY['svc_refs','svc_refs_new'] WHERE id='bundle_refs'",
        ] {
            let error = db.execute_unprepared(refused).await.unwrap_err().to_string();
            assert!(error.contains("save the change as a new version"), "{refused}: {error}");
        }
        // Rewriting identical content, and every versioned edit, still works.
        db.execute_unprepared(
            r#"UPDATE access_services SET policy='{"v":2}', updated_at=now() WHERE id='svc_refs';
               UPDATE access_bundles SET service_ids=ARRAY['svc_refs'] WHERE id='bundle_refs';
               UPDATE access_services SET policy='{"v":3}', version=3 WHERE id='svc_refs';
               UPDATE access_bundles SET name='Renamed', version=2 WHERE id='bundle_refs'"#,
        )
        .await
        .unwrap();
        assert_eq!(
            strings(&db, "SELECT revision || ' ' || policy::text FROM access_service_revisions WHERE service_id='svc_refs' ORDER BY revision").await,
            [r#"1 {"v": 1}"#, r#"2 {"v": 2}"#, r#"3 {"v": 3}"#]
        );

        // An API key is a second kind of consumer, with exactly one target.
        db.execute_unprepared(
            "INSERT INTO api_keys(id,name,key_hash,key_prefix,user_id,role_type) VALUES(9951,'Agent','hash-refs-fixture','tk_refs',9951,'admin'); \
             INSERT INTO access_consumers(id,kind,api_key_id) VALUES('consumer_api_key_9951','api_key',9951)",
        )
        .await
        .unwrap();
        for invalid in [
            "INSERT INTO access_consumers(id,kind,api_key_id,sandbox_id) VALUES('consumer_api_key_9951','api_key',9951,9951)",
            "INSERT INTO access_consumers(id,kind,api_key_id) VALUES('consumer_api_key_1','api_key',9951)",
            "INSERT INTO access_consumers(id,kind,sandbox_id) VALUES('consumer_api_key_9952','api_key',9952)",
        ] {
            assert!(db.execute_unprepared(invalid).await.is_err(), "{invalid}");
        }

        // The previous schema has no place for it, so the downgrade refuses.
        let refused = Migration.down(&manager).await.unwrap_err().to_string();
        assert!(refused.contains("1 API key consumers exist"), "{refused}");

        // Without it, down restores the previous schema and up is repeatable.
        db.execute_unprepared("DELETE FROM api_keys WHERE id=9951").await.unwrap();
        assert!(strings(&db, "SELECT id FROM access_consumers WHERE kind='api_key'").await.is_empty());

        // One created while the downgrade runs is seen by its check, not
        // left behind without the column that names its key.
        {
            use sea_orm::TransactionTrait;
            let creation = db.begin().await.unwrap();
            creation
                .execute_unprepared(
                    "INSERT INTO api_keys(id,name,key_hash,key_prefix,user_id,role_type) VALUES(9952,'Racing agent','hash-refs-race','tk_race',9951,'admin'); \
                     INSERT INTO access_consumers(id,kind,api_key_id) VALUES('consumer_api_key_9952','api_key',9952)",
                )
                .await
                .unwrap();
            let downgrade = tokio::spawn({
                let db = db.clone();
                async move { Migration.down(&SchemaManager::new(db.as_ref())).await }
            });
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            assert!(!downgrade.is_finished(), "the downgrade waits for the new consumer");
            creation.commit().await.unwrap();
            let refused = downgrade.await.unwrap().unwrap_err().to_string();
            assert!(refused.contains("1 API key consumers exist"), "{refused}");
            db.execute_unprepared("DELETE FROM api_keys WHERE id=9952").await.unwrap();
        }
        Migration.down(&manager).await.unwrap();
        assert_eq!(relkind(&db, "sandbox_service_grants").await, "r");
        assert_eq!(relkind(&db, "access_grants").await, "-");
        assert_eq!(
            strings(&db, "SELECT count(*)::text FROM sandbox_service_grants").await,
            ["4"]
        );
        // Phase 1's amending triggers are back.
        db.execute_unprepared("UPDATE access_bundles SET name='Amended' WHERE id='bundle_refs'")
            .await
            .unwrap();
        Migration.up(&manager).await.unwrap();
        Migration.up(&manager).await.unwrap();
        assert_eq!(relkind(&db, "sandbox_access_services").await, "v");

        test.cleanup().await;
    }

    /// Both the strict revision triggers and the amending ones the downgrade
    /// restores date a revision by its row's save, the date the foundation's
    /// backfill gives it, so a rollback through the foundation keeps it.
    /// Records from before the foundation upgrade have no consumer or revision
    /// row until the copy reaches them. A grant or session written for one
    /// meanwhile, by either binary, is not refused; the foreign keys come once
    /// the copy is complete, and both downgrades work before and after.
    #[tokio::test]
    async fn writes_before_the_foundation_copy_completes_are_not_refused() {
        use super::super::m20261221_000001_access_data_model_foundation::Migration as Foundation;
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model writes before the copy: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        let manager = SchemaManager::new(db.as_ref());
        super::super::m20261221_000003_vault_agent_keys::roll_back_if_applied(&manager).await.unwrap();
        Migration.down(&manager).await.unwrap();
        Foundation.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();
        let foreign_keys = format!(
            "SELECT conname::text FROM pg_constraint WHERE contype = 'f' AND conname IN ({}) ORDER BY 1",
            POST_COPY_FOREIGN_KEYS
                .iter()
                .map(|(name, _, _)| format!("'{name}'"))
                .collect::<Vec<_>>()
                .join(",")
        );

        for round in ["before the copy", "after the copy"] {
            Foundation.up(&manager).await.unwrap();
            Migration.up(&manager).await.unwrap();
            assert!(crate::access_foundation_copy_pending(&db).await.unwrap());
            assert!(
                strings(&db, "SELECT id FROM access_consumers WHERE sandbox_id = 9951").await.is_empty(),
                "the copy has not reached the sandbox"
            );
            assert!(strings(&db, &foreign_keys).await.is_empty(), "{round}");

            // The previous binary approves through the old names, at the
            // service's current version, for a sandbox and a bundle the copy
            // has not reached; the new binary writes the consumer reference.
            db.execute_unprepared(&format!(
                r#"INSERT INTO sandbox_service_grants(id,project_id,service_id,sandbox_id,service_version,policy_snapshot,created_by,expires_at)
                   VALUES('grant_early_{0}',9951,'svc_refs',9951,2,'{{"v":2}}',9951,now()+interval '1 hour');
                   INSERT INTO access_sessions(id,vault_id,bundle_id,bundle_name,bundle_version,consumer_kind,consumer_id,sandbox_id,created_by,consent,grant_ids,created_at,expires_at)
                   VALUES('session_early_{0}','vault_refs','bundle_refs','Refs',1,'sandbox','sbx_refs_one',9951,9951,'{{}}',ARRAY['grant_early_{0}'],now(),now()+interval '1 hour');
                   INSERT INTO access_grants(id,project_id,service_id,sandbox_id,service_version,policy_snapshot,expires_at,access_consumer_id)
                   VALUES('grant_new_{0}',9951,'svc_refs',9952,2,'{{"v":2}}',now()+interval '1 hour','consumer_sandbox_9952')"#,
                round.len()
            ))
            .await
            .unwrap_or_else(|e| panic!("a write {round} was refused: {e}"));

            if round == "after the copy" {
                assert!(crate::backfill_access_foundation(&db).await.unwrap().complete);
                crate::backfill_access_consumer_references(&db).await.unwrap();
                assert_eq!(
                    add_post_copy_foreign_keys(&db, &|| false).await.unwrap(),
                    PostCopyForeignKeys::Added
                );
                for (constraint, table) in ACCESS_REFERENCE_CONSTRAINTS {
                    db.execute_unprepared(&format!(
                        "ALTER TABLE {table} VALIDATE CONSTRAINT {constraint}"
                    ))
                    .await
                    .unwrap_or_else(|e| panic!("{constraint} does not hold: {e}"));
                }
                assert_eq!(
                    strings(&db, &foreign_keys).await.len(),
                    POST_COPY_FOREIGN_KEYS.len()
                );
                // Now enforced: a grant for a version never recorded is refused.
                assert!(db
                    .execute_unprepared(
                        r#"INSERT INTO access_grants(id,project_id,service_id,sandbox_id,service_version,policy_snapshot,expires_at)
                           VALUES('grant_unrecorded',9951,'svc_refs',9951,7,'{}',now()+interval '1 hour')"#,
                    )
                    .await
                    .is_err());
            }

            // Both downgrades work with the foreign keys added or not.
            super::super::m20261221_000003_vault_agent_keys::roll_back_if_applied(&manager).await.unwrap();
            Migration.down(&manager).await.unwrap();
            Foundation.down(&manager).await.unwrap();
            assert!(strings(&db, &foreign_keys).await.is_empty(), "{round}");
        }
        test.cleanup().await;
    }

    /// While the foundation copy is under way the strict revision triggers
    /// keep phase 1's guarantee: the first version change of a row the copy
    /// has not reached records the version it replaces, with its members,
    /// and a content change that keeps the version is refused whether or not
    /// any revision is recorded yet.
    #[tokio::test]
    async fn edits_before_the_copy_keep_the_version_they_replace() {
        use super::super::m20261221_000001_access_data_model_foundation::Migration as Foundation;
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model edits before the copy: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        let manager = SchemaManager::new(db.as_ref());
        super::super::m20261221_000003_vault_agent_keys::roll_back_if_applied(&manager).await.unwrap();
        Migration.down(&manager).await.unwrap();
        Foundation.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();
        Foundation.up(&manager).await.unwrap();
        Migration.up(&manager).await.unwrap();
        assert!(crate::access_foundation_copy_pending(&db).await.unwrap());
        const SERVICE_REVISIONS: &str = "SELECT service_id || ' ' || revision || ' ' || policy::text \
             FROM access_service_revisions WHERE service_id = 'svc_refs' ORDER BY revision";
        const BUNDLE_REVISIONS: &str = "SELECT r.bundle_id || ' ' || r.revision || ' ' || r.name || ' ' \
             || coalesce((SELECT string_agg(service_id, ',' ORDER BY service_id) FROM access_bundle_revision_services m \
                          WHERE m.bundle_id = r.bundle_id AND m.revision = r.revision), '') \
             FROM access_bundle_revisions r WHERE r.bundle_id = 'bundle_refs' ORDER BY r.revision";
        assert!(strings(&db, SERVICE_REVISIONS).await.is_empty(), "not copied yet");
        assert!(strings(&db, BUNDLE_REVISIONS).await.is_empty(), "not copied yet");

        for edit in [
            r#"UPDATE access_services SET policy = '{"v":9}' WHERE id = 'svc_refs'"#,
            "UPDATE access_services SET max_ttl_seconds = 60 WHERE id = 'svc_refs'",
            "UPDATE access_bundles SET name = 'Changed' WHERE id = 'bundle_refs'",
            "UPDATE access_bundles SET ttl_seconds = 60 WHERE id = 'bundle_refs'",
        ] {
            let refused = db.execute_unprepared(edit).await.expect_err(edit);
            assert!(refused.to_string().contains("without a new version"), "{edit}: {refused}");
        }
        db.execute_unprepared(
            r#"UPDATE access_services SET policy = '{"v":3}', version = 3 WHERE id = 'svc_refs';
               UPDATE access_bundles SET name = 'Renamed', service_ids = ARRAY['svc_refs', NULL], version = 2 WHERE id = 'bundle_refs'"#,
        )
        .await
        .unwrap();
        assert_eq!(
            strings(&db, SERVICE_REVISIONS).await,
            [r#"svc_refs 2 {"v": 2}"#, r#"svc_refs 3 {"v": 3}"#]
        );
        assert_eq!(
            strings(&db, BUNDLE_REVISIONS).await,
            ["bundle_refs 1 Refs svc_refs", "bundle_refs 2 Renamed svc_refs"]
        );

        // The copy then fills in only what came before.
        assert!(crate::backfill_access_foundation(&db).await.unwrap().complete);
        assert_eq!(
            strings(&db, SERVICE_REVISIONS).await,
            [
                r#"svc_refs 1 {"v": 1}"#,
                r#"svc_refs 2 {"v": 2}"#,
                r#"svc_refs 3 {"v": 3}"#
            ]
        );
        assert_eq!(
            strings(&db, BUNDLE_REVISIONS).await,
            ["bundle_refs 1 Refs svc_refs", "bundle_refs 2 Renamed svc_refs"]
        );
        test.cleanup().await;
    }

    /// The downgrade restores phase 1's revision functions exactly as the
    /// foundation migration creates them, not an older copy of them.
    #[tokio::test]
    async fn the_downgrade_restores_phase_one_revision_functions_exactly() {
        use super::super::m20261221_000001_access_data_model_foundation::Migration as Foundation;
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model function restore: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        let manager = SchemaManager::new(db.as_ref());
        const DEFINITIONS: &str = "SELECT p.proname::text || E'\\n' || pg_get_functiondef(p.oid) FROM pg_proc p \
             JOIN pg_namespace n ON n.oid = p.pronamespace \
             WHERE n.nspname = current_schema() \
               AND p.proname IN ('access_service_record_revision', 'access_bundle_record_revision') \
             ORDER BY 1";
        super::super::m20261221_000003_vault_agent_keys::roll_back_if_applied(&manager).await.unwrap();
        Migration.down(&manager).await.unwrap();
        Foundation.down(&manager).await.unwrap();
        Foundation.up(&manager).await.unwrap();
        let phase_one = strings(&db, DEFINITIONS).await;
        assert_eq!(phase_one.len(), 2);
        Migration.up(&manager).await.unwrap();
        assert_ne!(strings(&db, DEFINITIONS).await, phase_one, "phase 2 replaces them");
        Migration.down(&manager).await.unwrap();
        assert_eq!(strings(&db, DEFINITIONS).await, phase_one);
        test.cleanup().await;
    }

    /// The downgrade reads `access_consumers` once: its refusal check goes
    /// through the partial `api_key_id` index, and both restored checks are
    /// validated in the same pass.
    #[tokio::test]
    async fn the_downgrade_scans_consumers_once() {
        use sea_orm::TransactionTrait;
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model downgrade scans: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        // Built after the migrations by the schema maintenance.
        db.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS access_consumers_api_key ON access_consumers (api_key_id) \
             WHERE api_key_id IS NOT NULL",
        )
        .await
        .unwrap();
        let tx = db.begin().await.unwrap();
        // Any sequential scan left is one the downgrade cannot avoid.
        tx.execute_unprepared("SET LOCAL enable_seqscan = off").await.unwrap();
        tx.execute_unprepared(&down_sql()).await.unwrap();
        let scans = tx
            .query_one(Statement::from_string(
                DbBackend::Postgres,
                "SELECT seq_scan FROM pg_stat_xact_user_tables \
                 WHERE schemaname = current_schema() AND relname = 'access_consumers'",
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get_by_index::<i64>(0)
            .unwrap();
        tx.rollback().await.unwrap();
        assert_eq!(scans, 1, "one pass validates both restored checks");
        test.cleanup().await;
    }

    #[tokio::test]
    async fn revisions_are_dated_by_their_row_save_before_and_after_the_downgrade() {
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
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();
        Migration.up(&manager).await.unwrap();

        const DATES: &str = "SELECT service_id || ' ' || recorded_at::text FROM access_service_revisions \
             WHERE service_id LIKE 'svc_dated%' \
             UNION ALL SELECT bundle_id || ' ' || recorded_at::text FROM access_bundle_revisions \
             WHERE bundle_id LIKE 'bundle_dated%' ORDER BY 1";
        // Saved with their own `updated_at`, well before the transaction.
        db.execute_unprepared(
            r#"INSERT INTO access_services(id,project_id,name,policy,max_ttl_seconds,enabled,credential_encrypted,version,updated_at)
                 VALUES ('svc_dated',9951,'Dated','{"v":1}',60,true,'encrypted-fixture',1,'2026-01-02T03:04:05Z');
               INSERT INTO access_bundles(id,vault_id,name,service_ids,ttl_seconds,version,updated_at)
                 VALUES ('bundle_dated','vault_refs','Dated',ARRAY['svc_refs'],60,1,'2026-01-02T03:04:06Z')"#,
        )
        .await
        .unwrap();
        assert_eq!(
            strings(&db, DATES).await,
            [
                "bundle_dated 2026-01-02 03:04:06+00",
                "svc_dated 2026-01-02 03:04:05+00"
            ]
        );

        Migration.down(&manager).await.unwrap();
        db.execute_unprepared(
            r#"UPDATE sandbox_access_services SET policy='{"v":2}', version=2,
                 updated_at='2026-01-03T03:04:05Z' WHERE id='svc_dated';
               UPDATE access_bundles SET name='Dated again', version=2,
                 updated_at='2026-01-03T03:04:06Z' WHERE id='bundle_dated'"#,
        )
        .await
        .unwrap();
        assert_eq!(
            strings(&db, DATES).await,
            [
                "bundle_dated 2026-01-02 03:04:06+00",
                "bundle_dated 2026-01-03 03:04:06+00",
                "svc_dated 2026-01-02 03:04:05+00",
                "svc_dated 2026-01-03 03:04:05+00"
            ]
        );
        test.cleanup().await;
    }

    /// The upgrade runs while the previous binary serves. An approval there
    /// locks its service, then reads the grants; the upgrade renames the grants
    /// table before the services one.
    #[tokio::test]
    async fn the_upgrade_never_deadlocks_with_an_approval_in_the_previous_binary() {
        use sea_orm::TransactionTrait;

        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model references upgrade lock order: database unavailable");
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
        Migration.down(&SchemaManager::new(db.as_ref())).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();

        let approval = db.begin().await.unwrap();
        approval
            .execute_unprepared("SELECT id FROM sandbox_access_services WHERE id = 'svc_refs' FOR UPDATE")
            .await
            .unwrap();
        let upgrade = tokio::spawn({
            let db = db.clone();
            async move { Migration.up(&SchemaManager::new(db.as_ref())).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!upgrade.is_finished(), "the upgrade waits for the approval");
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            approval.execute_unprepared(
                "SELECT count(*) FROM sandbox_service_grants WHERE service_id = 'svc_refs'",
            ),
        )
        .await
        .expect("the approval is not held up by a lock the upgrade took")
        .unwrap();
        approval.commit().await.unwrap();

        upgrade.await.unwrap().unwrap();
        assert_eq!(relkind(&db, "sandbox_service_grants").await, "v");
        test.cleanup().await;
    }

    /// Before its first step the upgrade holds every relation it touches, under
    /// the names they have on a first run and on a rerun.
    #[tokio::test]
    async fn the_upgrade_locks_every_relation_it_touches_before_any_step() {
        use sea_orm::TransactionTrait;

        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model references upgrade lock list: database unavailable");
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
        let common = [
            "access_consumers",
            "api_keys",
            "access_sessions",
            "access_service_revisions",
            "access_bundle_revisions",
            "sandbox_service_grants",
            "sandbox_access_services",
        ];

        // A rerun: the renamed tables and the views over them.
        let rerun = held(db.begin().await.unwrap()).await;
        let missing: Vec<&str> = common
            .iter()
            .chain(["access_grants", "access_services"].iter())
            .copied()
            .filter(|name| !rerun.iter().any(|held| held == name))
            .collect();
        assert!(missing.is_empty(), "not locked on a rerun: {missing:?}");

        // A first run: the old tables, before the rename.
        super::super::m20261221_000003_vault_agent_keys::Migration
            .down(&SchemaManager::new(db.as_ref()))
            .await
            .unwrap();
        Migration.down(&SchemaManager::new(db.as_ref())).await.unwrap();
        let first = held(db.begin().await.unwrap()).await;
        let missing: Vec<&str> = common
            .iter()
            .copied()
            .filter(|name| !first.iter().any(|held| held == name))
            .collect();
        assert!(missing.is_empty(), "not locked on a first run: {missing:?}");
        test.cleanup().await;
    }

    /// `temps serve` applies every pending migration in one transaction (here
    /// all three of this series). A request of the previous binary that has read the grants and then reads
    /// a service must finish, not hold the grants while it waits on the
    /// foundation's lock until this migration gives up on them.
    #[tokio::test]
    async fn a_batched_upgrade_lets_a_previous_binary_request_finish() {
        use sea_orm::TransactionTrait;
        use super::super::m20261221_000001_access_data_model_foundation as foundation;

        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model batched upgrade: database unavailable");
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
        Migration.down(&manager).await.unwrap();
        foundation::Migration.down(&manager).await.unwrap();
        db.execute_unprepared(PRE_UPGRADE).await.unwrap();

        let request = db.begin().await.unwrap();
        request
            .execute_unprepared("SELECT count(*) FROM sandbox_service_grants")
            .await
            .unwrap();
        let upgrade = tokio::spawn({
            let db = db.clone();
            async move {
                let tx = db.begin().await?;
                let manager = SchemaManager::new(&tx);
                foundation::Migration.up(&manager).await?;
                Migration.up(&manager).await?;
                super::super::m20261221_000003_vault_agent_keys::Migration
                    .up(&manager)
                    .await?;
                tx.commit().await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!upgrade.is_finished(), "the upgrade waits for the request");
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            request.execute_unprepared("SELECT count(*) FROM sandbox_access_services"),
        )
        .await
        .expect("the request is not held up by a lock the upgrade took")
        .unwrap();
        request.commit().await.unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(60), upgrade)
            .await
            .expect("the upgrade completes once the request has finished")
            .unwrap()
            .unwrap();
        assert_eq!(relkind(&db, "sandbox_service_grants").await, "v");
        test.cleanup().await;
    }

    /// A release after the foundation's applies this migration and the agent
    /// keys one in one transaction. A request of the previous binary that has
    /// read the vault links and then reads the sessions must finish, not hold
    /// the links while it waits on this migration's lock until the agent keys
    /// migration gives up on them.
    #[tokio::test]
    async fn a_batched_upgrade_after_the_foundation_lets_a_previous_binary_request_finish() {
        use sea_orm::TransactionTrait;
        use super::super::m20261221_000003_vault_agent_keys as agent_keys;

        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model batched upgrade after the foundation: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        let manager = SchemaManager::new(db.as_ref());
        agent_keys::Migration.down(&manager).await.unwrap();
        Migration.down(&manager).await.unwrap();

        let request = db.begin().await.unwrap();
        request
            .execute_unprepared("SELECT count(*) FROM access_vault_links")
            .await
            .unwrap();
        let upgrade = tokio::spawn({
            let db = db.clone();
            async move {
                let tx = db.begin().await?;
                let manager = SchemaManager::new(&tx);
                Migration.up(&manager).await?;
                agent_keys::Migration.up(&manager).await?;
                tx.commit().await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!upgrade.is_finished(), "the upgrade waits for the request");
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            request.execute_unprepared("SELECT count(*) FROM access_sessions"),
        )
        .await
        .expect("the request is not held up by a lock the upgrade took")
        .unwrap();
        request.commit().await.unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(60), upgrade)
            .await
            .expect("the upgrade completes once the request has finished")
            .unwrap()
            .unwrap();
        assert_eq!(relkind(&db, "sandbox_service_grants").await, "v");
        test.cleanup().await;
    }

    #[tokio::test]
    async fn the_downgrade_never_deadlocks_with_an_approval_under_way() {
        use sea_orm::TransactionTrait;

        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model references lock order: database unavailable");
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

        // An approval writes its session, then its grants. The downgrade
        // alters the grants before the sessions.
        let approval = db.begin().await.unwrap();
        approval
            .execute_unprepared("UPDATE access_sessions SET id = id WHERE false")
            .await
            .unwrap();
        let downgrade = tokio::spawn({
            let db = db.clone();
            async move { Migration.down(&SchemaManager::new(db.as_ref())).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!downgrade.is_finished(), "the downgrade waits for the approval");
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            approval.execute_unprepared("UPDATE access_grants SET id = id WHERE false"),
        )
        .await
        .expect("the approval is not held up by a lock the downgrade took")
        .unwrap();
        approval.commit().await.unwrap();

        downgrade.await.unwrap().unwrap();
        assert_eq!(relkind(&db, "sandbox_service_grants").await, "r");
        test.cleanup().await;
    }

    #[tokio::test]
    async fn the_downgrade_locks_every_relation_it_touches_before_any_step() {
        use sea_orm::TransactionTrait;

        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model references lock list: database unavailable");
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
    async fn the_downgrade_never_deadlocks_with_a_writer_holding_a_referenced_table() {
        use sea_orm::TransactionTrait;

        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access data model references referenced lock: database unavailable");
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

        // The downgrade drops a foreign key to api_keys, which needs a lock
        // on api_keys too. A writer that share-locked a key and then writes
        // a grant must not meet a downgrade holding the grants.
        let writer = db.begin().await.unwrap();
        writer
            .execute_unprepared("SELECT id FROM api_keys WHERE false FOR SHARE")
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
            writer.execute_unprepared("UPDATE access_grants SET id = id WHERE false"),
        )
        .await
        .expect("the writer is not held up by a lock the downgrade took")
        .unwrap();
        writer.commit().await.unwrap();

        downgrade.await.unwrap().unwrap();
        test.cleanup().await;
    }
}
