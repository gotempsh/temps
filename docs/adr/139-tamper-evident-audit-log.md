<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->
# ADR-139: A tamper-evident audit log: a sealed hash chain beside the rows, and an export that carries it

**Status:** Accepted
**Date:** 2026-12-22

## Context

`audit_logs` is the instance's history of record. Anyone who can write to the
database can edit or delete a row, and nothing shows it.

Four things already touch those rows and must keep working:

- Most rows are written by `AuditService`, but some are inserted inside another
  service's transaction, which may stay open for a while.
- Retention deletes `PERMISSION_DENIED` rows after 90 days.
- Deleting an account sets `audit_logs.user_id` to `NULL`.
- An operator may roll the binary back while the newer schema stays.

## Decision

### 1. The chain lives beside the log

`audit_chain_links` holds one entry per audit row: its position `seq`, the
SHA-256 of the row's content, the previous entry's hash, its own hash and a
seal. `audit_logs` gets no column, no index and no rewrite. The migration takes
a short lock on it to add a trigger, bounded by a 5 s `lock_timeout`, whatever
the table's size.

An entry has no foreign key to its row: an entry that outlives its row is what
shows the deletion.

### 2. Rows are queued by the writer and linked by one sealer

A trigger adds each new row to `audit_chain_pending` in the writer's own
transaction, with the operation type and date that decide whether retention
explains a row deleted before it was linked. A background task moves queued rows
into the chain, in batches of 500, holding the row lock on `audit_chain_state`.

- The chain cannot fork. Every process extends it under that one lock, and
  `seq` is the primary key.
- No writer waits for another, or for the sealer. A row inside a long
  transaction is linked when it commits.
- Every writer is covered, including direct inserts and the previous binary
  after a rollback. No call site changes.
- A failure to link never reaches the audited operation. The row stays queued
  and the failure is logged. A pass that gets no answer from the database is
  given up after 60 s and repeated. A failed audit write itself behaves as before.

`AuditService` wakes the sealer after each row, so a row is normally linked
within milliseconds. A 10 s interval picks up rows from other writers. The
price is that window: **a row changed before it is linked is linked as it is
found**. Verification reports how many rows are waiting and since when.

*Rejected: linking inside the writer's transaction.* It closes the window, but
every audited operation would hold the chain's lock until it commits. One slow
transaction would stop the others, and two could deadlock.

### 3. The encoding is canonical and versioned

A record is its domain string, then its fields in a fixed order. A field is the
byte `0` when it has no value, or the byte `1`, its length as 8 big-endian bytes
and its UTF-8 text. Integers are decimal, hashes lowercase hex, times RFC 3339
in UTC with microseconds (`2026-12-22T10:00:00.000000Z`).

| Record | Domain | Fields |
|---|---|---|
| Row content | `temps-audit-row-v1` | `id`, `operation_type`, `user_id`, `user_agent`, `ip_address`, `audit_date`, `created_at`, SHA-256 of `data` |
| Entry hash | `temps-audit-entry-v1` | `seq`, `prev_hash`, `audit_log_id`, `user_id`, `operation_type`, `audit_date`, `content_hash`, `sealed_at` |

Both are SHA-256. The first entry's `prev_hash` is 32 zero bytes. The IP address
is hashed as text, so editing the referenced row is caught too. PostgreSQL
hashes the payload, so its size does not matter to Temps. A change to the
encoding is a new version, and old entries keep theirs.

### 4. Hashes are public, seals are keyed

The hashes need no secret, so anyone can recompute an exported file. On their
own they would stop nobody: whoever edits a row could recompute every hash
after it.

So each entry also carries an HMAC-SHA256 seal over its hash, and the head of
the chain (last position, last hash, where the chain starts) carries one of its
own. The key is 32 random bytes, stored in `audit_chain_state` encrypted with
`EncryptionService`. Database access alone does not reveal it, because the
encryption key is a file on the host. It is a separate key, not the encryption
key itself, so the encryption key can be replaced by re-encrypting one column
without invalidating the seals.

The key is created once and never replaced. If it is gone or cannot be
decrypted, linking stops and verification says so. There is no reset: a button
that starts the chain again would be the easiest way to erase its evidence.

If the head was altered, the sealer keeps protecting new rows but skips a
position, so the break stays visible.

### 5. Retention and account deletion are explained, not excused

- **Retention.** The entry records the operation type and date under its hash.
  A missing row is explained if the entry says `PERMISSION_DENIED` and is past
  the retention age, and by nothing else. Retention does not have to tell the
  chain anything, so the two cannot disagree.
- **Size.** After each retention pass, runs of such entries are replaced by one
  sealed `expired` link that joins the entries on both sides. A flood of denials
  leaves at most one link between two rows that stay. An altered entry is never
  collapsed.
- **Account deletion.** The entry records the actor's ID. A row whose `user_id`
  became `NULL` checks against that ID, but only while no such account exists.

### 6. Verification in bounded pages

`GET /audit/chain/verify` walks the entries with their rows up to the sealed
head, then looks for rows written since the chain began that have no entry, then
counts the rows that predate the chain. It returns the first problem, the number
of problems, that count and how many rows are waiting. A page stops after 50,000
items or 5 seconds and returns a cursor. Each page names the last entry it
checked, so the result covers the log up to that entry and not rows linked
meanwhile. The console and `temps audit verify` follow it. Memory is one batch
of 1,000 entries without payloads. PostgreSQL ends any statement of a
verification or an export after 30 s, and a page or batch is given up after 60
s, so a slow database cannot hold the few places there are.

Rows older than the chain are counted and never judged. Linking them at upgrade
would vouch for content nobody protected until then, and would read the whole
table.

### 7. The export

`GET /audit/logs/export` streams JSON Lines: a header, the rows without an
entry, every entry with its row, and a trailer with the last position and hash.
A file without a trailer was cut short. The export ends at the entry that was
last when it began, so a slow client does not follow a busy log for ever; rows
written meanwhile are in the next export. The trailer says how many rows were
still waiting to be linked, and whether the chain ended at its sealed head and
the export reached that end: without that, an export of a log cut short, before
the export or while it ran, would look like a good copy. Batches
are bounded by rows (200) and payload (4 MB), no database connection is held
between them, and two exports may run at once. An export is itself audited; as
elsewhere, a failure to store that row is logged and does not stop the export.
If retention merges entries meanwhile, the merged run is exported whole and
overlaps the lines above it.

`temps audit export` recomputes the chain while it writes the file.
`temps audit verify --against <file>` also reads a fresh export and compares the
two entry by entry, side by side and in constant memory. An entry the log no
longer has must be one that retention removes.

*Rejected: asking the instance whether it still has the copy's last entry.* It
is one request instead of a whole export. But someone with the key can seal an
`expired` run over any entries and keep the hash after them, so the last entry
would still match.

## What the chain does not prove

- **Someone with both the database and the encryption key** can rewrite the log
  and seal it again. Root on the host is enough.
- **Someone with database access who kept an earlier state** of the chain's
  tables can put it back and remove everything since. The old head is genuine.
  Restoring an old backup looks the same.
- **Removing the chain entirely**, with its state, looks like an instance that
  has not started one.
- **Rows that predate the chain**, and rows changed in the moment before they
  were linked, are not protected.
- **That an event happened as recorded, or that every event was recorded.** A
  row inserted straight into the table is linked like any other.

The first three are caught by an export kept where that person cannot change
it, and only up to the last entry it holds. That is why the console and the
CLI say so when a verification finds nothing wrong.

## Consequences

- Each audit row costs one more insert and delete in the queue and one link of
  about 250 bytes.
- An operator who edits or deletes audit rows by hand, for example to erase
  personal data, will see that reported for good. That is the purpose.
- Restoring the database under another encryption key makes the chain
  unverifiable, as it already makes other stored secrets unreadable.
- Rolling the migration back drops the chain and keeps every audit row.
