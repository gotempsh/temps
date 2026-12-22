// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Audit records for the certificate `temps setup` obtains from a CA.
//!
//! The domain service commits each step in several writes, and can report an
//! error after the one that matters: a certificate is stored, then removing
//! its finished order fails. So what is recorded is what the service says it
//! wrote, not what it returned, and not what the database shows afterwards:
//! a running server can change the same domain meanwhile.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use sea_orm::DatabaseConnection;
use temps_domains::{AcmeWrite, DomainService};

use crate::host_audit::{self, operations as audit};

pub(super) struct AcmeAudit<'a> {
    db: &'a DatabaseConnection,
    domain: &'a str,
    /// What the watched service wrote since the current step began.
    writes: Arc<Mutex<Vec<AcmeWrite>>>,
}

/// What a step that made `writes` did. An issued certificate also closes its
/// order, and a new order replaces the previous one; neither is a
/// cancellation.
fn change(writes: &[AcmeWrite], issued: audit::DomainChange) -> Option<audit::DomainChange> {
    if writes.contains(&AcmeWrite::CertificateStored) {
        Some(issued)
    } else if writes.contains(&AcmeWrite::OrderPlaced) {
        Some(audit::DomainChange::OrderCreated)
    } else if writes.contains(&AcmeWrite::OrderRemoved) {
        Some(audit::DomainChange::OrderCancelled)
    } else {
        None
    }
}

impl<'a> AcmeAudit<'a> {
    pub(super) fn new(db: &'a DatabaseConnection, domain: &'a str) -> Self {
        Self {
            db,
            domain,
            writes: Arc::default(),
        }
    }

    /// `service`, with its writes watched by [`Self::observe`].
    pub(super) fn watch(&self, service: DomainService) -> DomainService {
        let writes = self.writes.clone();
        service.with_acme_write_observer(Arc::new(move |write| {
            writes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(write);
        }))
    }

    fn take_writes(&self) -> Vec<AcmeWrite> {
        std::mem::take(&mut *self.writes.lock().unwrap_or_else(PoisonError::into_inner))
    }

    pub(super) async fn record(&self, change: audit::DomainChange) {
        host_audit::record(
            self.db,
            &audit::DomainAudit {
                actor: audit::SETUP,
                change,
                domain: self.domain.to_string(),
            },
        )
        .await;
    }

    /// Run `step` of the watched service and record what it changed, whether
    /// it succeeded or not. `issued` is what a new certificate means for this
    /// step.
    pub(super) async fn observe<T, E>(
        &self,
        issued: audit::DomainChange,
        step: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        self.take_writes();
        let result = step.await;
        if let Some(change) = change(&self.take_writes(), issued) {
            self.record(change).await;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_audit::tests::{host_rows, test_db};

    /// Each step fails after its writes are durable, as the domain service
    /// can, and is recorded for what it wrote.
    #[tokio::test]
    async fn a_step_is_recorded_for_what_it_wrote_even_when_it_then_fails() {
        let Some(test_db) = test_db().await else {
            return;
        };
        let db = test_db.db.as_ref();
        let acme = AcmeAudit::new(db, "*.example.com");
        use AcmeWrite::{CertificateStored, OrderPlaced, OrderRemoved};
        for (issued, writes) in [
            // Nothing was written: nothing to record.
            (audit::DomainChange::Provisioned, vec![]),
            (audit::DomainChange::Provisioned, vec![OrderPlaced]),
            (audit::DomainChange::Provisioned, vec![OrderRemoved]),
            (
                audit::DomainChange::Provisioned,
                vec![OrderRemoved, CertificateStored],
            ),
            (audit::DomainChange::OrderFinalized, vec![CertificateStored]),
        ] {
            let failed: Result<(), &str> = acme
                .observe(issued, async {
                    acme.writes.lock().unwrap().extend(writes);
                    Err("could not finish")
                })
                .await;
            assert_eq!(failed, Err("could not finish"));
        }

        let rows = host_rows(db, "temps setup").await;
        let operations: Vec<&str> = rows.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            operations,
            [
                "DOMAIN_ORDER_CREATED",
                "DOMAIN_ORDER_CANCELLED",
                "DOMAIN_PROVISIONED",
                "DOMAIN_ORDER_FINALIZED",
            ]
        );
        for (_, data) in &rows {
            assert_eq!(data["domain"], "*.example.com");
        }
    }
}
