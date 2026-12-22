// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One live certificate row (`domains`) per name, stored lowercase.
//!
//! DNS names are case-insensitive, but rows were once stored as typed, so a
//! name could have several rows differing only in case (`App.Example.com`,
//! `app.example.com`), each with its own certificate. This migration picks
//! one row per name and marks the others superseded; the database then
//! guarantees one live row per lowercase name, and every lookup is an exact
//! match on it.
//!
//! # Schema
//!
//! - `domains.superseded_at`: the permanent mark. A superseded row is never
//!   served, exported, renewed or issued for; it is listed as a duplicate so
//!   its owner can delete it. Nothing clears it implicitly.
//! - `domains.superseded_by_id`: the row chosen instead, for the "Duplicate
//!   of ..." label only. `ON DELETE SET NULL`: when that row is deleted the
//!   label falls back to the name, and the row stays superseded.
//! - `domains.original_domain`: the spelling a row had when this migration
//!   lowercased it, so the console can show it and `down` can restore it.
//! - `tls_acme_certificates.domain_id`: the row a certificate copy (with its
//!   encrypted private key) belongs to, `ON DELETE CASCADE`. Copies were
//!   keyed only by name, which stops identifying one row once two rows may
//!   share a name.
//! - The exact `UNIQUE (domain)` is replaced by a unique index on
//!   `lower(domain)` over live rows, and a check that live rows are stored
//!   lowercase. A superseded row may share its exact name with the live one
//!   (it was the lowercase row, and the live one was lowercased).
//!
//! # Which row of a name stays live
//!
//! Rows are grouped by their canonical name (trimmed, trailing dots
//! dropped, lowercased; `temps_entities::domains::normalize_name`), and the
//! first by:
//!
//! 1. a serving status (`active`, `active_renewal_failed`) with both a
//!    certificate and a private key;
//! 2. the latest expiry;
//! 3. the most recently updated;
//! 4. the lowest id.
//!
//! It is renamed to the canonical name (its old spelling kept in
//! `original_domain`); the others are marked superseded, with their data,
//! certificates and keys untouched. A name with one row is just renamed. No
//! row, certificate or key is deleted.
//!
//! Rows whose name is not ASCII are left exactly as they are, and logged by
//! id: PostgreSQL's `lower()` and the runtime's ASCII lowercasing disagree on
//! them, and no TLS client can ask for them (a hostname on the wire is ASCII;
//! international names are punycode). They are exempt from the check and the
//! unique index, and every write path now rejects such names.
//!
//! # One transaction, not batches
//!
//! The usual rule is to add columns first and backfill in committed batches.
//! Here every intermediate state is wrong: between dropping the exact
//! constraint and creating the new index nothing stops two live rows of one
//! name, and a row not yet lowercased is not found by the exact lookup. The
//! tables hold one row per hostname, and the locks last as long as the whole
//! migration: about 60 ms for 1,000 names and 1.5 s for 100,000, each with a
//! certificate and its copy. `lock_timeout` bounds the wait to take them.
//!
//! # What else names a domain row
//!
//! - Certificate copies (`tls_acme_certificates`): linked to the row whose
//!   name they carry exactly, before any row is renamed (names were unique
//!   then, so the name proves the row). A copy no row carries is left
//!   unlinked (`domain_id` NULL), counted in a log line, and never read for
//!   serving. Copies keep their names.
//! - References by row id that say which certificate serves a hostname
//!   (`project_custom_domains.certificate_id`, `custom_routes.domain_id`):
//!   moved from a superseded row to the live one only when the referencing
//!   hostname, canonicalized, is that row's name, so it now names the row
//!   that serves it. Any other reference (a wildcard row, another name)
//!   stays where it was.
//! - A status page binding (`status_page_domains.domain_id`) owns its row:
//!   detaching the page deletes that row. Moving the binding to the live row
//!   would hand it a row someone else created, to delete on detach, so it
//!   stays on its own row. A binding whose row was superseded is logged by
//!   id; its owner deletes the duplicate or the binding.
//! - A Traefik route's claim (`traefik_route_certificates.certificate_id`)
//!   names the row that route may overwrite with an imported or newly
//!   ordered certificate. Moving it to the live row would let the route
//!   replace a certificate someone else added, so it stays on its own row,
//!   and the route is refused the name while another row holds it. A claim
//!   left unlinked by a first order that failed before this release is linked
//!   to the row that attempt made, told by its state and time: from now on a
//!   route owns only the row its claim links.
//! - `release_status_page_certificate` deleted certificate copies by
//!   lowercase name, which now also matches the live row's copies. It now
//!   deletes the binding's row only, and the row's copies go with it
//!   (`domain_id ON DELETE CASCADE`). `down` restores the old body.
//! - History and settings by row id (`acme_orders`, `renewal_attempts`,
//!   `domain_certificate_settings`) stay with their own row: they describe
//!   it, and a superseded row is never renewed.
//! - On-demand backoff and failure streak are columns of the row and stay
//!   with it; a superseded row's are never read.
//! - DNS records, edge and worker certificate exports and the proxy's caches
//!   are keyed by hostname at runtime and store nothing per row.
//!
//! # Down
//!
//! Restores every renamed row's spelling from `original_domain`, on its
//! certificate copies too, then the exact `UNIQUE (domain)`, and drops the
//! new columns and indexes. It fails,
//! changing nothing, when two rows would share an exact name (a row created
//! after this migration next to a superseded one): delete one, then run it
//! again. References moved to the live row stay on it.

use sea_orm::{ConnectionTrait, DbBackend, Statement};
use sea_orm_migration::prelude::*;

/// The canonical form of `domain` in SQL, as
/// `temps_entities::domains::normalize_name` computes it for an ASCII name.
/// (`btrim` alone strips only spaces, not a leading tab or newline.)
const CANONICAL: &str = "lower(regexp_replace(domain, '^[[:space:]]+|[.[:space:]]+$', '', 'g'))";

/// Whether the row's name is ASCII (one byte per character in UTF-8).
const ASCII: &str = "octet_length(domain) = length(domain)";

/// Releasing a status page's row deletes that row; its certificate copies
/// go with it through `tls_acme_certificates.domain_id`.
const RELEASE_BY_ROW: &str = "
CREATE OR REPLACE FUNCTION release_status_page_certificate(certificate_id INTEGER)
RETURNS void AS $$
BEGIN
    DELETE FROM domains WHERE id = certificate_id;
END;
$$ LANGUAGE plpgsql;";

/// The body `m20261012_000002_create_status_page_domains` defined, restored
/// by `down` (copies were keyed by name then).
const RELEASE_BY_NAME: &str = "
CREATE OR REPLACE FUNCTION release_status_page_certificate(certificate_id INTEGER)
RETURNS void AS $$
DECLARE
    released_hostname TEXT;
BEGIN
    DELETE FROM domains WHERE id = certificate_id RETURNING domain INTO released_hostname;
    IF released_hostname IS NOT NULL THEN
        DELETE FROM tls_acme_certificates WHERE lower(domain) = lower(released_hostname);
    END IF;
END;
$$ LANGUAGE plpgsql;";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared("SET LOCAL lock_timeout = '5s'")
            .await?;
        db.execute_unprepared(
            "ALTER TABLE domains
                 ADD COLUMN IF NOT EXISTS superseded_at TIMESTAMPTZ NULL,
                 ADD COLUMN IF NOT EXISTS superseded_by_id INTEGER NULL
                     REFERENCES domains(id) ON DELETE SET NULL,
                 ADD COLUMN IF NOT EXISTS original_domain TEXT NULL;
             ALTER TABLE tls_acme_certificates
                 ADD COLUMN IF NOT EXISTS domain_id INTEGER NULL
                     REFERENCES domains(id) ON DELETE CASCADE;
             CREATE INDEX IF NOT EXISTS idx_tls_acme_certificates_domain_id
                 ON tls_acme_certificates (domain_id);",
        )
        .await?;

        // Copies first, while each name still means one row.
        db.execute_unprepared(
            "UPDATE tls_acme_certificates AS copy SET domain_id = row.id
               FROM domains AS row
              WHERE copy.domain_id IS NULL AND copy.domain = row.domain",
        )
        .await?;
        let unlinked = count(
            db,
            "SELECT count(*) AS n FROM tls_acme_certificates WHERE domain_id IS NULL",
        )
        .await?;
        if unlinked > 0 {
            tracing::warn!(
                unlinked,
                "Certificate copies whose name matches no domain row were left unlinked; \
                 they are never read for serving"
            );
        }

        let non_ascii = ids(db, &format!("SELECT id FROM domains WHERE NOT ({ASCII})")).await?;
        if !non_ascii.is_empty() {
            tracing::warn!(
                ids = ?non_ascii,
                "Domain rows with non-ASCII names were left unchanged; no TLS client can ask \
                 for them, and new ones are rejected (use punycode)"
            );
        }

        // Every unique constraint on `domains (domain)` alone, whatever it
        // was named when the table was created.
        db.execute_unprepared(
            "DO $$
             DECLARE c record;
             BEGIN
               FOR c IN
                 SELECT conname FROM pg_constraint
                  WHERE conrelid = 'domains'::regclass AND contype = 'u'
                    AND conkey = ARRAY[(SELECT attnum FROM pg_attribute
                                         WHERE attrelid = 'domains'::regclass
                                           AND attname = 'domain')]::smallint[]
               LOOP
                 EXECUTE format('ALTER TABLE domains DROP CONSTRAINT %I', c.conname);
               END LOOP;
             END $$;
             DROP INDEX IF EXISTS idx_domains_lower_domain;",
        )
        .await?;

        let superseded = db
            .execute_unprepared(&format!(
                "WITH named AS (
                   SELECT id, {CANONICAL} AS name,
                          (status IN ('active', 'active_renewal_failed')
                             AND certificate IS NOT NULL AND private_key IS NOT NULL) AS serving,
                          expiration_time, updated_at
                     FROM domains
                    WHERE {ASCII} AND {CANONICAL} <> ''
                 ),
                 ranked AS (
                   SELECT id,
                          row_number() OVER pick AS rank,
                          first_value(id) OVER pick AS live_id
                     FROM named
                   WINDOW pick AS (PARTITION BY name
                                   ORDER BY serving DESC, expiration_time DESC NULLS LAST,
                                            updated_at DESC, id ASC)
                 )
                 UPDATE domains AS d
                    SET superseded_at = now(), superseded_by_id = ranked.live_id
                   FROM ranked
                  WHERE d.id = ranked.id AND ranked.rank > 1 AND d.superseded_at IS NULL"
            ))
            .await?
            .rows_affected();
        let renamed = db
            .execute_unprepared(&format!(
                "UPDATE domains SET original_domain = domain, domain = {CANONICAL}
                  WHERE superseded_at IS NULL AND {ASCII} AND {CANONICAL} <> ''
                    AND domain <> {CANONICAL}"
            ))
            .await?
            .rows_affected();
        if superseded > 0 || renamed > 0 {
            tracing::info!(
                superseded,
                renamed,
                "Domain rows: one live row per lowercase name"
            );
        }

        // References that say which row serves a hostname follow the live
        // row only when the hostname is that row's name.
        for (table, column, host) in [
            ("project_custom_domains", "certificate_id", "domain"),
            ("custom_routes", "domain_id", "domain"),
        ] {
            db.execute_unprepared(&format!(
                "UPDATE {table} AS r SET {column} = live.id
                   FROM domains AS old, domains AS live
                  WHERE r.{column} = old.id AND old.superseded_at IS NOT NULL
                    AND live.id = old.superseded_by_id AND live.superseded_at IS NULL
                    AND lower(regexp_replace(r.{host}, '^[[:space:]]+|[.[:space:]]+$', '', 'g'))
                        = live.domain"
            ))
            .await?;
        }

        // A first order that failed before this release left the route's claim
        // and the row it made unlinked; the claim now has to link its row.
        // Only that attempt's: the claim was never authorized, and the row,
        // made right after it, still holds nothing.
        let resumed = db
            .execute_unprepared(
                "UPDATE traefik_route_certificates AS claim SET certificate_id = row.id
                   FROM domains AS row
                  WHERE claim.certificate_id IS NULL AND NOT claim.cert_authorized
                    AND claim.authorized_at IS NULL AND claim.source = 'acme'
                    AND row.domain = claim.host AND row.superseded_at IS NULL
                    AND row.original_domain IS NULL
                    AND row.certificate IS NULL AND row.private_key IS NULL
                    AND row.verification_method = claim.renewal_method
                    AND row.created_at BETWEEN claim.created_at
                                           AND claim.created_at + interval '1 minute'",
            )
            .await?
            .rows_affected();
        if resumed > 0 {
            tracing::info!(
                resumed,
                "Traefik route claims linked to the domain their failed first order made"
            );
        }

        let orphaned_bindings = ids(
            db,
            "SELECT spd.id FROM status_page_domains spd
               JOIN domains d ON d.id = spd.domain_id
              WHERE d.superseded_at IS NOT NULL ORDER BY spd.id",
        )
        .await?;
        if !orphaned_bindings.is_empty() {
            tracing::warn!(
                status_page_domain_ids = ?orphaned_bindings,
                "Status page bindings whose certificate row was superseded by another row for \
                 the same name keep their own row; delete the duplicate or the binding"
            );
        }
        db.execute_unprepared(RELEASE_BY_ROW).await?;

        db.execute_unprepared(&format!(
            "CREATE UNIQUE INDEX uq_domains_live_name ON domains (lower(domain))
               WHERE superseded_at IS NULL AND {ASCII};
             ALTER TABLE domains ADD CONSTRAINT ck_domains_live_name_lowercase
               CHECK (superseded_at IS NOT NULL OR NOT ({ASCII}) OR domain = lower(domain));"
        ))
        .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared("SET LOCAL lock_timeout = '5s'")
            .await?;
        db.execute_unprepared(
            "ALTER TABLE domains DROP CONSTRAINT IF EXISTS ck_domains_live_name_lowercase;
             DROP INDEX IF EXISTS uq_domains_live_name;
             UPDATE domains SET domain = original_domain WHERE original_domain IS NOT NULL;",
        )
        .await?;
        let shared = db
            .query_all(Statement::from_string(
                DbBackend::Postgres,
                "SELECT domain, string_agg(id::text, ', ' ORDER BY id) AS ids
                   FROM domains GROUP BY domain HAVING count(*) > 1 ORDER BY domain"
                    .to_string(),
            ))
            .await?;
        if !shared.is_empty() {
            let mut names = Vec::with_capacity(shared.len());
            for row in shared {
                let domain: String = row.try_get("", "domain")?;
                let ids: String = row.try_get("", "ids")?;
                names.push(format!("{domain} (rows {ids})"));
            }
            return Err(DbErr::Migration(format!(
                "Cannot restore the exact UNIQUE (domain) on domains: these names are each \
                 held by several rows, at least one created after this migration next to a \
                 superseded row: {}. Delete the duplicate rows, then run this down migration \
                 again. Nothing was changed.",
                names.join("; ")
            )));
        }
        db.execute_unprepared(RELEASE_BY_NAME).await?;
        // Copies are found by name again, and linked by it when upgraded once
        // more: one made since carries the lowercase name, which may now be
        // another row's.
        db.execute_unprepared(
            "UPDATE tls_acme_certificates AS copy SET domain = row.domain
               FROM domains AS row
              WHERE copy.domain_id = row.id AND copy.domain <> row.domain",
        )
        .await?;
        db.execute_unprepared(
            "ALTER TABLE domains ADD CONSTRAINT domains_domain_key UNIQUE (domain);
             DROP INDEX IF EXISTS idx_tls_acme_certificates_domain_id;
             ALTER TABLE tls_acme_certificates DROP COLUMN IF EXISTS domain_id;
             ALTER TABLE domains
                 DROP COLUMN IF EXISTS superseded_by_id,
                 DROP COLUMN IF EXISTS superseded_at,
                 DROP COLUMN IF EXISTS original_domain;",
        )
        .await?;
        Ok(())
    }
}

async fn count<C: ConnectionTrait>(db: &C, sql: &str) -> Result<i64, DbErr> {
    let row = db
        .query_one(Statement::from_string(DbBackend::Postgres, sql.to_string()))
        .await?;
    match row {
        Some(row) => row.try_get("", "n"),
        None => Ok(0),
    }
}

async fn ids<C: ConnectionTrait>(db: &C, sql: &str) -> Result<Vec<i32>, DbErr> {
    let rows = db
        .query_all(Statement::from_string(DbBackend::Postgres, sql.to_string()))
        .await?;
    rows.iter().map(|row| row.try_get("", "id")).collect()
}
