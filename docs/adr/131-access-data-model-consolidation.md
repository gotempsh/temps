<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->
# ADR-131: Consolidate the vault and access data model

**Status:** Draft
**Date:** 2026-12-17

## Context

Vault access (ADR-013, ADR-103) grew in steps: first per-project services
and grants for sandboxes, then vaults, bundles and sessions, then
instance-level vaults with explicit links. Each step kept the previous
schema working, so the current tables carry four kinds of debt:

- **Relationships stored as arrays.**
  - `access_vaults.service_ids`, `access_bundles.service_ids`,
    `access_sessions.grant_ids` and
    `sandbox_access_runtime_records.applied_grant_ids` are `text[]`.
  - No foreign key protects them. Triggers and side tables make up for
    it: `access_vault_service_history`, `legacy_removed_service_ids` and the
    membership fences.
- **Version numbers without history.**
  - Services, vaults and bundles carry a `version` counter, but earlier
    versions are not kept.
  - So every grant copies the service policy into `policy_snapshot`, and
    every session copies `bundle_name` and `bundle_version`. "What exactly
    did this person approve" is answered from copies, not references.
- **Sandbox-only consumers.** `sandbox_id NOT NULL` sits on sessions,
  grants, runtimes and authorizations, next to
  `consumer_kind CHECK (= 'sandbox')`. Every new kind of consumer (ADR-132's
  API keys, and later deployments, functions, jobs or CI identities) would
  add a nullable column to each of these tables. ADR-118 asks for the
  opposite.
- **Two approval paths and transition scaffolding.**
  - Two ways to approve access exist side by side:
    - per service: `sandbox_service_assignments` and
      `sandbox_access_authorizations`;
    - per bundle: `access_sessions`.
  - Scaffolding from the move to instance-level vaults remains:
    - `legacy_approval_before`, `legacy_service_ids` and
      `legacy_project_link`;
    - the backfill tables;
    - nullable `project_id` columns on resources no longer owned by a
      project;
    - a writable view kept for older binaries.
  - The `sandbox_` prefix sits on tables that are no longer sandbox-only.

## Decision

### Target model

```mermaid
erDiagram
    access_services ||--|{ access_service_revisions : "immutable revisions"
    access_vaults ||--o{ access_vault_services : "membership"
    access_services ||--o{ access_vault_services : ""
    access_vaults ||--o{ access_bundles : ""
    access_bundles ||--|{ access_bundle_revisions : "immutable revisions"
    access_bundle_revisions ||--|{ access_bundle_revision_services : "contents"

    access_consumers ||--o{ access_vault_links : "or a project"
    access_vaults ||--o{ access_vault_links : ""
    access_consumers ||--o{ access_sessions : ""
    access_vault_links ||--o{ access_sessions : "always set"
    access_bundle_revisions ||--o{ access_sessions : "what was approved"
    access_sessions ||--|{ access_grants : "one per service"
    access_service_revisions ||--o{ access_grants : "policy in force"

    access_consumers ||--o{ access_runtimes : "placed proxies"
    access_authorities ||--o{ access_runtimes : ""
    access_runtimes ||--o{ access_runtime_grants : "applied"
    access_grants ||--o{ access_runtime_grants : ""
    access_runtimes ||--o{ access_delivery : "outbox"
```

Rules of the target model:

1. **Revisions are immutable.**
   - Editing a service or bundle writes a new revision row.
   - A session references the bundle revision it was approved for, and a
     grant references the service revision it enforces, both by foreign
     key. No policy or bundle copies remain.
   - The credential stays on the service, not on the revision, so rotating
     a credential never changes an approval.
2. **No arrays for relationships.** Vault membership, bundle contents, a
   session's grants (`access_grants.session_id`) and the grants applied to
   a runtime are rows with foreign keys.
3. **One consumer table.**
   - `access_consumers` holds one row per principal, with one nullable
     foreign key per kind and a check that exactly one matches the kind.
   - Sessions and runtimes reference the consumer. A grant gets it through
     its session, and the access log through the session as well.
   - A new kind of consumer adds a column to this one table.
4. **One approval path:** a link, then a session, then grants.
   - Every session has a link.
   - A single-service approval is a session for a one-service bundle.
   - `sandbox_service_assignments` and `sandbox_access_authorizations` are
     retired.
5. **Data plane state is separate.** `access_authorities` per node,
   `access_runtimes` per placed proxy (owned by a consumer), the
   `access_runtime_grants` join and the `access_delivery` outbox. Only
   consumers that need a placed proxy have runtimes.
6. **Projects are link targets only.** No `project_id` on services, vaults
   or bundles. All tables use the `access_` prefix.

`access_vault_service_history` stays: it answers a different question
("which services was this vault ever allowed to audit"), which current
membership cannot.

### Migration in phases

The tables hold approval history, and ADR-103 requires a downgrade to refuse
rather than lose it. So the model changes in phases. Each phase is its own
migration, compatible with the previous binary, with a guarded `down`.

**Phase 1: the new tables, mirrored from the old ones (this ADR's
migration, `m20261221_000001_access_data_model_foundation`).** Additive
only: no existing table is altered and no existing row is rewritten.

- `access_consumers`:
  - one row per sandbox, `consumer_sandbox_<id>`, filled for existing
    sandboxes and by a trigger on new ones;
  - dated by its sandbox's creation, so a downgrade and upgrade rebuild it
    as it was;
  - deleted with its sandbox.
- `access_service_revisions`:
  - each service's current version;
  - plus older versions recovered from the `policy_snapshot` that existing
    grants copied, marked `recovered` with an unknown maximum lifetime;
  - a trigger records every later version.
- `access_bundle_revisions` and `access_bundle_revision_services`:
  - each bundle's current version;
  - plus older versions recovered from the sessions approved for them,
    marked `recovered`: per version, the earliest session whose grants all
    still exist gives the name, vault, date and services (its grants'
    services). When no session of that version still has all its grants, the
    earliest session gives the name, vault and date, and the revision is
    marked `services_known = false` with no services, rather than a service
    set missing the grants that are gone;
  - a trigger records every later version.
- `access_vault_services`:
  - current membership as rows, kept in step with `service_ids` by a
    trigger;
  - `added_at` is unknown for members older than the table.

The migration only creates the tables and the triggers, plus a cursor
(`access_foundation_backfill`) for the copy of what predates it. The copy runs
after the migration commits, in committed batches of 1,000 parent rows
(`temps_migrations::access_foundation_backfill`), and an interrupted run
resumes where it stopped. Each batch locks its parent rows, which takes a
`ROW SHARE` lock on their tables for that batch's transaction: it holds off
only `EXCLUSIVE` and `ACCESS EXCLUSIVE` locks (such as the downgrade's), for
at most one batch. `temps serve` runs it
detached and gated by the self-update handoff; `temps migrate` runs it after
the other maintenance and, on Ctrl+C, lets the batch under way finish. It
cannot run inside the migration: `temps serve` usually applies every pending
migration in one Sea-ORM transaction, so a copy in the migration holds that
migration's locks until the whole upgrade commits. (With progress, or with
migrations from another build in the ledger, migrations are applied and
committed one at a time, below; the copy would still hold its own
migration's locks for its whole run.) The first version did
that, holding `ACCESS EXCLUSIVE` locks on sandboxes, services, bundles and
vaults for the whole copy, and rebuilt each recovered bundle revision with a
lookup of its own over the sessions. On PostgreSQL 18, with 100,000 sessions
and 2,500 recovered bundle revisions, that was 12.7 s of blocked reads and
writes, and the downgrade's checks another 13 s. Now the migration takes
about 10 ms and holds writes only (`SHARE ROW EXCLUSIVE`, the mode
`CREATE TRIGGER` and a new foreign key need; reads are never held), and the
copy takes about 0.5 s in batches that hold their parent rows and a
`ROW SHARE` table lock for one batch each. Recovered
revisions are found with one pass over a batch's grants or sessions
(`DISTINCT ON`), shared with the downgrade's checks, which take about 0.5 s
on the same data.

The result does not depend on when the copy reaches a row. Each insert skips
a row already there. A batch reads its parent rows `NOWAIT` (sandboxes in
`KEY SHARE` mode, the rest in `SHARE` mode), so it reads each row as it now
is, no edit lands between that read and its commit, and it never waits for a
writer while holding rows: a batch that meets a write in progress fails at
once and is retried. The triggers record what the copy would have: the first
version change of a service or bundle since the upgrade also records the
version it replaces (with its lifetime and date), and a vault edit keeps the
members it already had as members of unknown age. A NULL element of a
`service_ids` array is no member: the copy, the triggers and the downgrade's
checks skip it. Nothing reads the new tables until phase 2, which completes
the copy before relying on it: the copy is complete exactly when
`access_foundation_backfill` has no row. A `temps migrate` whose copy fails
reports it as deferred (a `maintenance_backfill_deferred` event in JSON
output) instead of complete, and leaves it to `temps serve`; the
previous binary, if restored, keeps the triggers but has no copy to resume.

A deletion does not depend on the copy's timing either. A recovered
revision is rebuilt from grants and sessions, which a sandbox deletion
cascades away. So, while the copy is unfinished, each statement that
deletes grants or sessions copies the deleted rows (its transition table)
into `access_foundation_deleted_grants` or `access_foundation_deleted_sessions`,
and the copy rebuilds from the current rows and these together: what it
recovers is what it would have recovered before the deletion. That is one
insert per deleting statement and no lookups. The copy empties both tables
when it finishes; from then on, a deletion costs one read of the empty
cursor table. The trigger reads the cursor without locking it, so a
deletion never waits for a batch: a deletion and the rows it keeps become
visible together, so a batch sees each deleted row exactly once. A deletion
that raced the last batch can leave kept rows behind; the next run, finding
no cursor, empties them. While the copy is unfinished, `down` refuses when
they hold rows, since an upgrade would rebuild without them.

Accepted limit of copying after the upgrade:
- A schema downgrade drops the triggers. A versioned service or bundle edit
  made before upgrading again leaves the version it replaced recoverable
  only from a surviving grant or session, without its lifetime, or not at
  all. Deleting a sandbox, vault or project then cascades away grants and
  sessions that recovered revisions were rebuilt from, without any edit.
  `down` cannot refuse what happens after it returns. So an operator who
  downgrades the schema makes no access service, bundle or vault edits and
  deletes no sandbox, vault or project until the upgrade is applied again
  and the copy has finished.
  Rolling back the binary only keeps the schema and its triggers. The
  previous binary does not run the copy, so an unfinished copy waits; in the
  meantime the triggers record every versioned edit and keep every deleted
  grant and session for it, and the copy resumes when a binary with it
  starts again, with the result it would have had before the rollback. The
  kept rows grow only with the deletions made in the meantime.

A change that does not move the version number only happens through manual
SQL and test fixtures: the service code bumps the version on every edit.
Such a change amends that revision instead of failing, so the previous
binary and existing tests behave exactly as before. A revision is dated by
its row's `updated_at` at the save that recorded it, the date the backfill
gives a current version, so a downgrade and upgrade rebuild it. The one
exception is a later save that changes nothing a revision records: it
moves only `updated_at`, and a rebuilt
current revision takes that later date. Refusing the downgrade for it would
refuse nearly every downgrade for a date nothing reads yet.

`down` refuses when `up` and the copy could not rebuild what it would drop:
- a revision or a vault membership recorded since the upgrade (a
  membership's `added_at` cannot be rebuilt);
- a current version's revision that no longer matches its row: the policy or
  lifetime of a service, or the name, vault, lifetime or full service set of
  a bundle. The triggers keep them equal, so this takes a write that bypassed
  them (a restore, replication with triggers off), and a rebuild would
  replace the revision with the row;
- a recovered revision that the same rule would now rebuild differently: its
  source grant or session has gone (a sandbox deletion cascades its grants
  away) or changed, a later one with the same content remains, which would
  rebuild it with a later date, or a session that was complete has lost a
  grant;
- a vault whose membership rows no longer match its `service_ids`.

A downgrade before the copy finished is allowed: what is not copied yet is
not lost. `down` locks the tables its checks read against writes first, so
nothing changes between a check and the drop. It locks every table it reads,
alters or drops in the strongest mode any step needs (`ACCESS EXCLUSIVE`),
all at once or not at all, retrying for up to 30 seconds, so it never waits
holding one and cannot deadlock with a write under way, even one that locked
a row before writing it. `up` does the same with its own mode before its
first step, because it runs while the previous binary still serves; it
creates a missing trigger rather than dropping and recreating it, since
`DROP TRIGGER` takes its table in `ACCESS EXCLUSIVE` mode. `temps serve`
usually applies every pending migration in one transaction, so each
migration of this series also takes, with its own, the relations the
series' later migrations in the same binary alter (in `ACCESS EXCLUSIVE`
mode, which their `ALTER TABLE`s need): otherwise a request of the previous
binary holding one of those and waiting on one already taken would make the
later migration give up and roll the whole upgrade back. A binary that
carries only this migration takes only its own. `temps migrate` with
progress, and `temps serve` on a database that also carries migrations from
another build, apply and commit one migration at a time instead: there the
extra locks are only held until that migration commits, and a later
migration that fails leaves the earlier ones applied.

Its stamp sorts after every migration on `main`: Sea-ORM rolls back in
registry order (file names, with `order_exceptions.txt` applied), so a
rollback must find this series' migrations after all of `main`'s.
`scripts/check_migration_order.py` works out `main`'s order and this
change's, each from its own files and exceptions, and requires `main`'s to
be a prefix of this change's. It runs for every pull request into `main`
against `main` as it is then, and again on a push to `main` against the
commit before it. `rollback_order_tests` checks the same prefix against the
generated registry, and upgrades from `main`'s schema, rolls back one step
and checks what was reverted. The push check is not a guarantee: a queued
run on `main` can be dropped when another merge arrives, and then nothing
compares the two merges; only merging branches that are up to date with
`main` rules out two green pull requests landing in the wrong order.

**Phase 2: the code reads and writes the new model
(`m20261221_000002_access_data_model_references`).**
- The service layer reads revisions, consumers and membership from the new
  tables:
  - a session approves the services, name and lifetime of the pinned bundle
    revision, and lists show the name that revision had;
  - a grant enforces, and responses show, the policy of the service
    revision it references, never its `policy_snapshot` copy. Phase 1 still
    amended a revision when a service changed without a new version, so a
    grant approved before such an amendment no longer matches its revision.
    The worker planner keeps the check the old code made: a grant is
    enforced only while its revision's policy equals its `policy_snapshot`.
    A mismatched grant is not enforced and needs fresh consent, and the
    check goes when phase 4 drops the column;
  - membership checks (bundle contents, retirement, audit scopes, project
    visibility, the standalone approval guard, linked GitHub sources) read
    `access_vault_services` and the bundle revision members once phase 1's
    copy is complete. Until then they read the `service_ids` arrays, which
    phase 2 still keeps exact: a membership row the copy has not written yet
    must never make a vault-managed service standalone or visible to a
    project the vault is not linked to, or hide a bundle from a vault edit
    or a retirement. Vault responses still list `service_ids` in their saved
    order until phase 3, since membership rows have no order and the trigger
    keeps both identical.
- Sessions and grants get a consumer reference and revision references:
  - `access_consumer_id`, a foreign key to `access_consumers`. Sessions
    already have a `consumer_id` column (the sandbox's public ID, read by the
    previous binary), hence the longer name on both tables. A trigger fills
    it for rows the previous binary writes. Existing rows are filled after
    the migration in committed batches, by `temps migrate` and at startup,
    once phase 1's copy is complete (its cursor row is gone), since that
    copy creates the consumer rows the references point at;
    until then readers derive it from `sandbox_id`.
  - The revision references are composite foreign keys on the columns the
    rows already have: `(service_id, service_version)` to
    `access_service_revisions` and `(bundle_id, bundle_version)` to
    `access_bundle_revisions`. No new columns are needed, and the previous
    binary writes them unchanged. Phase 1's copy records a revision for
    every version in use, so once it is complete they hold for all history.
  - None of the three is a foreign key when the migration commits. Phase 1's
    copy runs after the upgrade commits, so until it reaches a sandbox,
    service or bundle from before the upgrade, that record has no consumer
    or revision row: a foreign key added by the migration (even `NOT
    VALID`, which still checks every new row) would refuse every new grant
    or session for it, from either binary. The foreign keys are added `NOT
    VALID` and validated by the step that follows the copy instead: copy,
    then fill, then add the foreign keys, then validate, each once the one
    before is complete (`run_access_data_model_backfill_until`, run by
    `temps migrate` and detached at startup). The migration's `down` drops
    them by name or with their column, so it works before and after they
    are added.
  - Until the copy is complete, a missing consumer, revision or membership
    row means "not copied yet", never an answer. Readers use the legacy
    source of truth instead: the deterministic consumer ID
    `consumer_sandbox_<id>`, the arrays, the live service or bundle when it
    is still at the version asked for, and otherwise the grant's
    `policy_snapshot` or the session's copied bundle name. The worker
    planner checks a grant whose revision is not copied against its live
    service as before phase 2, so a runtime is never retired over data the
    copy has not written. Whether the copy is complete is one read of its
    cursor table, cached in the process once it is. Once the copy is
    complete, any missing consumer or revision is a broken invariant and an
    error.
  - The old schema allowed a grant or session to name a version its parent
    never reached, and phase 1 recovers only versions below the current
    one, so no revision can exist for it and its foreign key would fail to
    validate on every run. The post-copy step looks for these before it
    validates and fails with an error naming up to 20 of them. An operator
    points one at a recorded version only when the original approval names
    that revision; changing the version alone would make the record claim
    an approval nobody gave. Otherwise the record is deleted, and fresh
    consent asked for if the access is still needed. The scan walks both
    tables in batches and checks for a stop before each.
  - The post-copy step checks for a stop before each transaction and
    cancels a validation under way when asked to stop, since one can scan a
    table for minutes. The cancel goes over a connection of its own
    (`temps migrate` holds a pool of one), and a validation counts as
    stopped only once PostgreSQL confirmed the cancel; any other failure is
    reported as one. The backend a cancel was aimed at is closed rather than
    returned to the pool, since a request that got no reply in time may
    still arrive and would cancel the next statement run there. Whether the copy is complete is read before the rows it
    qualifies, so a copy finishing mid-read never makes a row look missing. `temps migrate` reports an interrupted run as
    interrupted, and `temps serve` waits up to 30 seconds at a plain
    shutdown, as it does at a handover, for the batch under way to commit
    or roll back.
  - `access_grants.session_id` is left to phase 3, with the arrays.
- `sandbox_service_grants` is renamed to `access_grants` and
  `sandbox_access_services` to `access_services`. A writable view keeps the
  old names, with the old columns, for the previous binary, as ADR-103 did
  for runtime records. Trigger functions that named the old tables are
  rewritten to the new names. Plain reads and writes work through a view,
  but table maintenance does not: the previous binary's post-migration step
  builds indexes and validates constraints under the old names, so while it
  still runs against the new schema (during a rolling upgrade, or after a
  binary-only rollback) that step logs a warning and retries. Serving is not
  affected, and the new binary builds and validates the same objects on the
  renamed tables; a binary rollback should also roll the schema back. The
  upgrade runs while the previous binary still serves, and an approval
  there locks a service before it reads the grants. The upgrade therefore
  takes every relation it renames, alters, replaces or points a foreign key
  at, in `ACCESS EXCLUSIVE` mode before its first step. It takes them all
  at once or not at all, retrying for up to 30 seconds, instead of renaming
  the grants while it waits for the services.
- Revisions become strict: a content change without a new version is
  refused (SQLSTATE 23000), from the service code and from manual SQL alike,
  whether or not the copy has recorded that version yet. The first version
  change of a service or bundle the copy has not reached still records the
  version it replaces, with its members, as phase 1's triggers do. `down`
  restores phase 1's functions from the same SQL the foundation migration
  creates them with.
- ADR-132's API key consumers land here, as a second kind in
  `access_consumers` (`api_key_id`, exactly one target per kind). Nothing
  issues one until ADR-132 phase 2. The downgrade refuses while one exists.
  It takes every table and view it alters or drops, and every table their
  foreign keys point at, in `ACCESS EXCLUSIVE` mode up front, all at once or not at all like
  phase 1's, so an approval writing a session and then its grants, or a
  writer that locked an API key first, cannot deadlock with it.
  Its refusal check goes through the partial `api_key_id` index, and it
  restores both previous checks in one `ALTER TABLE`, so it scans
  `access_consumers` once. The table has a row per sandbox, so its new
  foreign key and checks are added `NOT VALID`: every write is checked from the migration on; the
  same post-copy step validates them against existing rows, and the
  post-migration maintenance builds the `api_key_id` index concurrently. The column needs no unique
  index: the consumer ID, the primary key, is derived from it.

**Phase 3: arrays become derived.**
- The service code stops writing `service_ids` and `grant_ids`.
- The triggers run the other way, filling the arrays from the join tables,
  until the compatibility window closes.
- The membership fences and the legacy membership trigger are replaced by
  foreign keys.

**Phase 4: retire the transition scaffolding.**
- The legacy columns, the backfill tables and the per-service approval path
  are dropped once no approval made before the upgrade is still live.
  Grants last at most 24 hours, but legacy approvals that renew themselves
  have to be counted first.
- Before that drop, the same migration copies every legacy per-service
  approval, live or revoked, into `access_legacy_approvals`: every column
  the assignments table has, including `service_version` and `expires_at`,
  so the row can be rebuilt as it was. It has no foreign keys and is never
  pruned, so ADR-103's
  rule that consent history is kept still holds once the assignments
  table is gone, and that phase's `down` rebuilds the assignments from it.
  Grant rows cannot carry this: their `created_by` and `created_at` are the
  grant's, not the approval's.
- The same migration archives every row of `sandbox_access_authorizations`
  into `access_legacy_authorizations`, with every column it has (its
  `approved_by`, `approved_at`, `request_id` and `requested_ttl` among
  them), under the same rules: no foreign keys, never pruned, and restored
  by that phase's `down` before it rebuilds the authorizations table.
  Sessions and grants carry none of these fields, so without the archive
  dropping the table would lose the consent history ADR-103 keeps.
- The compatibility views and the arrays are dropped one release after
  phase 3.

## Consequences

**Positive**

- Approval history is answered by foreign keys, not by copies and
  triggers.
- A new kind of consumer is one column in one table (ADR-118).
- Phase 1 changes nothing for running code, so it can ship before the code
  that uses it.

**Negative**

- Until phase 3, the arrays and the join tables both exist, with triggers
  keeping them in step. Writes to vaults, bundles and services do slightly
  more work.
- Revisions recovered from grants and sessions are best effort: their
  lifetimes are unknown, and a bundle version none of whose sessions still
  has all its grants has unknown services. A version no grant or session
  ever used is not recovered at all.
- Until the copy finishes, the new tables hold only what was written since
  the upgrade; phase 2 waits for it before reading them.
- Four migrations, each with a guarded downgrade, are more work than one
  rewrite. A rewrite would break the downgrade guarantee ADR-103 makes.

## Required verification

- **Phase 1** (in the migration's and the copy's tests, against a real
  database):
  - the migration copies nothing and holds no reads; existing sandboxes,
    services, bundles, sessions, grants and vaults are mirrored by the copy,
    including the recovered revisions;
  - batches of any size, and a copy stopped part way and resumed, give the
    same rows as one batch per table on a larger fixture; a batch that meets
    a write fails at once and the next run completes;
  - a row edited before the copy reaches it ends as if the copy ran first,
    and so does a sandbox deleted (with its grants and sessions) before the
    copy starts or part way through the bundles; `down` refuses until the
    copy has used the deleted rows, and they are gone once it finishes;
  - a recovered bundle revision comes from the earliest session with all
    its grants, or has unknown services when none has them;
  - `down` and `up` again give the same result while nothing has been
    recorded, and `down` is allowed before the copy finishes;
  - new and deleted sandboxes, and versioned edits to services, bundles and
    vaults, are kept in step;
  - a same-version change amends its revision;
  - `down` refuses once history or a membership was recorded, when a current
    version's revision no longer matches its service or bundle, and when a
    recovered revision's source grant or session is gone or a vault's
    membership rows disagree with its array;
  - a sandbox deletion that commits while `down` runs is seen by its checks;
  - a writer holding one of the tables `down` locks finishes, and `down`
    completes after it, instead of one of them failing on a deadlock;
  - the existing vault and access test suites pass unchanged with the
    triggers in place.
- **Each later phase:** the previous binary runs against the new schema; a
  downgrade refuses instead of losing data; the backfill runs in committed
  batches.
- **Phase 2** (in the migration's test, against a real database): the old
  names read, insert (with `RETURNING`), lock and update rows; rows written
  through them get their consumer; the batched backfill fills history, and
  a second run walks no batch, and a row keyed by the empty string is
  filled; each batch reaches its rows by primary key, not a table scan; the
  revision references validate on existing history, and a reference no
  revision can record is named; a stop during validation cancels it and
  leaves the rest to the next run; a same-version content change is refused
  and a version change before the copy keeps the version it replaced; `down`
  restores phase 1's functions exactly and scans `access_consumers` once;
  until the copy is complete, reads and membership checks use the legacy
  rows and the planner keeps a grant whose revision is not copied; a downgrade refuses while an API
  key consumer exists and otherwise restores the previous schema; neither
  the upgrade nor the downgrade deadlocks with an approval under way. Starting from `main`'s schema,
  upgrading and rolling back one step reverts this phase's migration. The
  previous release's access test suite also runs against the new schema;
  the only test it fails is one whose fixture edits a bundle with manual SQL
  without moving its version, which phase 2 refuses on purpose.

## References

- [ADR-013](./013-sandbox-egress-credential-proxy.md): sandbox egress
  credential proxy.
- [ADR-103](./103-general-access-vaults.md): general access vaults with
  explicit consumer links.
- [ADR-118](./118-workload-capabilities-written-once.md): workload
  capabilities written once.
- [ADR-132](./132-agent-access-keys-for-vaults.md): vault access for
  outside agents, the first new consumer kind.
