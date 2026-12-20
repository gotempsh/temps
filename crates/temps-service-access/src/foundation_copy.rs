// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether the copy of the access data from before the access data model
//! (ADR-131 phase 1) is complete.
//!
//! The copy runs after the upgrade commits, in batches. Until it is complete
//! the new tables (revisions, consumers, vault memberships) may lack rows for
//! records from before the upgrade, so a missing row there means "not copied
//! yet", never an answer: readers use the legacy source of truth instead
//! (the `service_ids` arrays, which phase 2 still keeps exact, the live
//! service or bundle, and a grant's own policy snapshot), and switch to the
//! new tables once the copy is complete. Phase 3 stops writing the arrays,
//! and requires the copy to be complete first.

use sea_orm::{ConnectionTrait, DatabaseBackend, DbErr, Statement};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

/// The copy's state, cached once it is complete: a complete copy never
/// becomes incomplete while this process runs (a downgrade and a new
/// upgrade need a restart), so after that no query is made.
#[derive(Debug, Clone, Default)]
pub(crate) struct FoundationCopy {
    complete: Arc<AtomicBool>,
}

impl FoundationCopy {
    /// A copy already known to be complete.
    #[cfg(test)]
    pub(crate) fn completed() -> Self {
        Self {
            complete: Arc::new(AtomicBool::new(true)),
        }
    }

    /// Whether the copy is complete: its cursor row is gone. One read of a
    /// one-row table until it is, then none.
    pub(crate) async fn complete<C: ConnectionTrait>(&self, db: &C) -> Result<bool, DbErr> {
        if self.complete.load(Ordering::Acquire) {
            return Ok(true);
        }
        let pending = db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT EXISTS (SELECT 1 FROM access_foundation_backfill) AS pending",
            ))
            .await?
            .map(|row| row.try_get::<bool>("", "pending"))
            .transpose()?
            .unwrap_or(true);
        if !pending {
            self.complete.store(true, Ordering::Release);
        }
        Ok(!pending)
    }
}

/// SQL true when the vault aliased `vault` has the service the SQL
/// expression `service` names as a member: from the membership rows once
/// the copy is complete, from the vault's `service_ids` until then. A
/// missing membership row must never read as "not a member" while the copy
/// runs, since that would treat a vault-managed service as standalone.
pub(crate) fn vault_has_service(copied: bool, vault: &str, service: &str) -> String {
    if copied {
        format!(
            "EXISTS (SELECT 1 FROM access_vault_services member \
             WHERE member.vault_id = {vault}.id AND member.service_id = {service})"
        )
    } else {
        format!("{vault}.service_ids @> ARRAY[{service}]::text[]")
    }
}

/// SQL true when the current version of the bundle aliased `bundle` has the
/// service `service`: from its recorded revision once the copy is complete,
/// from the bundle's `service_ids` until then.
pub(crate) fn bundle_has_service(copied: bool, bundle: &str, service: &str) -> String {
    if copied {
        format!(
            "EXISTS (SELECT 1 FROM access_bundle_revision_services member \
             WHERE member.bundle_id = {bundle}.id AND member.revision = {bundle}.version \
               AND member.service_id = {service})"
        )
    } else {
        format!("{bundle}.service_ids @> ARRAY[{service}]::text[]")
    }
}

/// SQL true when the current version of the bundle aliased `bundle` has a
/// service outside the `text[]` SQL expression `allowed`.
pub(crate) fn bundle_has_service_outside(copied: bool, bundle: &str, allowed: &str) -> String {
    if copied {
        format!(
            "EXISTS (SELECT 1 FROM access_bundle_revision_services member \
             WHERE member.bundle_id = {bundle}.id AND member.revision = {bundle}.version \
               AND member.service_id <> ALL({allowed}))"
        )
    } else {
        format!("NOT ({bundle}.service_ids <@ {allowed})")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn membership_reads_the_array_until_the_copy_is_complete() {
        assert_eq!(
            vault_has_service(false, "v", "$1"),
            "v.service_ids @> ARRAY[$1]::text[]"
        );
        assert!(vault_has_service(true, "v", "$1").contains("access_vault_services"));
        assert_eq!(
            bundle_has_service(false, "b", "$1"),
            "b.service_ids @> ARRAY[$1]::text[]"
        );
        assert!(bundle_has_service(true, "b", "$1").contains("member.revision = b.version"));
        assert_eq!(
            bundle_has_service_outside(false, "b", "$1::text[]"),
            "NOT (b.service_ids <@ $1::text[])"
        );
    }
}
