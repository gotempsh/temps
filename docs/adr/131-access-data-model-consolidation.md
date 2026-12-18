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
  - plus older versions recovered from the sessions approved for them (the
    session's bundle name, and its grants' services), marked `recovered`;
  - a trigger records every later version.
- `access_vault_services`:
  - current membership as rows, kept in step with `service_ids` by a
    trigger;
  - `added_at` is unknown for members older than the table.

A change that does not move the version number only happens through manual
SQL and test fixtures: the service code bumps the version on every edit.
Such a change amends that revision instead of failing, so the previous
binary and existing tests behave exactly as before. A revision is dated by
its row's `updated_at` at the save that recorded it, the date the backfill
gives a current version, so a downgrade and upgrade rebuild it. The one
exception is a later save that changes nothing a revision records: it
moves only `updated_at`, and a rebuilt
current revision takes that later date. Refusing the downgrade for it would
refuse nearly every downgrade for a date nothing reads yet. `down` refuses when
`up` could not rebuild what it would drop: a revision or a vault membership
recorded since the upgrade (a membership's `added_at` cannot be rebuilt); a
recovered revision whose source grant or session has gone (a sandbox
deletion cascades its grants away) or changed, including when a later one
with the same content remains, which would rebuild it with a later date; or a vault whose membership
rows no longer match its `service_ids`. It locks the tables its checks read
against writes first, so nothing changes between a check and the drop. It
locks every table it reads, alters or drops in the strongest mode any step
needs (`ACCESS EXCLUSIVE`), all at once or not at all, retrying for up to 30
seconds, so it never waits holding one and cannot deadlock with a write
under way, even one that locked a row before writing it. `up` does the
same before its first step, because it runs while the previous binary
still serves and dropping a trigger takes its table in `ACCESS EXCLUSIVE`
mode. `temps serve` usually applies every pending migration in one
transaction, so each migration of this series also takes, with its own,
the relations the series' later migrations in the same binary alter:
otherwise a request of the previous binary holding one of those and
waiting on one already taken would make the later migration give up and
roll the whole upgrade back. A binary that carries only this migration
takes only its own. `temps migrate` with progress, and `temps serve` on a
database that also carries migrations from another build, apply and
commit one migration at a time instead: there the extra locks are only
held until that migration commits, and a later migration that fails
leaves the earlier ones applied. Its stamp sorts
after every migration on `main`: Sea-ORM rolls back in registry order, so a
one-step rollback must find it last. `scripts/check_migration_order.py`
checks that for every pull request into `main` against `main` as it is
then, and again on a push to `main` against the commit before it, and
`rollback_order_tests` upgrades from `main`'s schema, rolls back one step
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
    visibility) read `access_vault_services`. Vault responses still list
    `service_ids` in their saved order until phase 3, since membership rows
    have no order and the trigger keeps both identical.
- Sessions and grants get a consumer reference and revision references:
  - `access_consumer_id`, a foreign key to `access_consumers`. Sessions
    already have a `consumer_id` column (the sandbox's public ID, read by the
    previous binary), hence the longer name on both tables. A trigger fills
    it for rows the previous binary writes. Existing rows are filled after
    the migration in committed batches, by `temps migrate` and at startup;
    until then readers derive it from `sandbox_id`.
  - The revision references are composite foreign keys on the columns the
    rows already have: `(service_id, service_version)` to
    `access_service_revisions` and `(bundle_id, bundle_version)` to
    `access_bundle_revisions`. No new columns are needed, and the previous
    binary writes them unchanged. Phase 1 recorded a revision for every
    version in use, so they hold for all history; they are added `NOT VALID`
    and validated by the post-migration maintenance.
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
  refused (SQLSTATE 23000), from the service code and from manual SQL alike.
- ADR-132's API key consumers land here, as a second kind in
  `access_consumers` (`api_key_id`, exactly one target per kind). Nothing
  issues one until ADR-132 phase 2. The downgrade refuses while one exists.
  It takes every table and view it alters or drops, and every table their
  foreign keys point at, in `ACCESS EXCLUSIVE` mode up front, all at once or not at all like
  phase 1's, so an approval writing a session and then its grants, or a
  writer that locked an API key first, cannot deadlock with it.
  The table has a row per sandbox, so its new foreign key and checks are
  added `NOT VALID`: every write is checked from the migration on, and the
  post-migration maintenance validates them against existing rows and
  builds the `api_key_id` index concurrently. The column needs no unique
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
  lifetimes are unknown. A version no grant or session ever used is not
  recovered at all.
- Four migrations, each with a guarded downgrade, are more work than one
  rewrite. A rewrite would break the downgrade guarantee ADR-103 makes.

## Required verification

- **Phase 1** (in the migration's test, against a real database):
  - existing sandboxes, services, bundles, sessions, grants and vaults are
    mirrored, including the recovered revisions;
  - `down` and `up` again give the same result while nothing has been
    recorded;
  - new and deleted sandboxes, and versioned edits to services, bundles and
    vaults, are kept in step;
  - a same-version change amends its revision;
  - `down` refuses once history or a membership was recorded, and when a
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
  a second run walks no batch; the revision references validate on existing history; a
  same-version content change is refused; a downgrade refuses while an API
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
