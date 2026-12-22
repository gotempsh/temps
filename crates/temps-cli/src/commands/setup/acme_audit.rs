// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Audit records for the certificate `temps setup` obtains from a CA.
//!
//! The domain service commits each step in several writes, and can report an
//! error after the one that matters: a certificate is stored, then removing
//! its finished order fails. So what is recorded is what the database says
//! changed, not what the service returned.

use std::collections::BTreeSet;
use std::future::Future;

use sea_orm::{
    ColumnTrait, DatabaseConnection, DbErr, EntityTrait, FromQueryResult, QueryFilter, QuerySelect,
};
use temps_entities::{acme_orders, domains};

use crate::host_audit::{self, operations as audit};

pub(super) struct AcmeAudit<'a> {
    db: &'a DatabaseConnection,
    domain: &'a str,
}

/// The stored certificate and open orders of a domain.
#[derive(Debug, Default, PartialEq, Eq)]
struct AcmeState {
    certificate: Option<String>,
    order_urls: BTreeSet<String>,
}

#[derive(FromQueryResult)]
struct StoredDomain {
    id: i32,
    certificate: Option<String>,
}

impl AcmeState {
    async fn load(db: &DatabaseConnection, domain: &str) -> Result<Self, DbErr> {
        let Some(stored) = domains::Entity::find()
            .select_only()
            .columns([domains::Column::Id, domains::Column::Certificate])
            .filter(domains::Column::Domain.eq(domain))
            .into_model::<StoredDomain>()
            .one(db)
            .await?
        else {
            return Ok(Self::default());
        };
        let order_urls: Vec<String> = acme_orders::Entity::find()
            .select_only()
            .column(acme_orders::Column::OrderUrl)
            .filter(acme_orders::Column::DomainId.eq(stored.id))
            .into_tuple()
            .all(db)
            .await?;
        Ok(Self {
            certificate: stored.certificate,
            order_urls: order_urls.into_iter().collect(),
        })
    }

    /// What happened between `before` and now. An issued certificate also
    /// closes its order, and a new order replaces the previous one; neither
    /// is a cancellation.
    fn change_since(
        &self,
        before: &Self,
        issued: audit::DomainChange,
    ) -> Option<audit::DomainChange> {
        if self.certificate.is_some() && self.certificate != before.certificate {
            Some(issued)
        } else if !self.order_urls.is_subset(&before.order_urls) {
            Some(audit::DomainChange::OrderCreated)
        } else if self.order_urls != before.order_urls {
            Some(audit::DomainChange::OrderCancelled)
        } else {
            None
        }
    }
}

impl<'a> AcmeAudit<'a> {
    pub(super) fn new(db: &'a DatabaseConnection, domain: &'a str) -> Self {
        Self { db, domain }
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

    /// Run `step` and record what it changed, whether it succeeded or not.
    /// `issued` is what a new certificate means for this step.
    pub(super) async fn observe<T, E>(
        &self,
        issued: audit::DomainChange,
        step: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        let before = AcmeState::load(self.db, self.domain).await;
        let result = step.await;
        let after = AcmeState::load(self.db, self.domain).await;
        match (before, after) {
            (Ok(before), Ok(after)) => {
                if let Some(change) = after.change_since(&before, issued) {
                    self.record(change).await;
                }
            }
            (Err(error), _) | (_, Err(error)) => {
                host_audit::not_written("DOMAIN_ORDER_*", error).report();
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_audit::tests::{host_rows, test_db};
    use sea_orm::{ActiveModelTrait, IntoActiveModel, ModelTrait, Set};

    async fn order(
        db: &DatabaseConnection,
        domain: &domains::Model,
        url: &str,
    ) -> acme_orders::Model {
        let now = chrono::Utc::now();
        acme_orders::ActiveModel {
            order_url: Set(url.to_string()),
            domain_id: Set(domain.id),
            email: Set("certs@example.com".to_string()),
            status: Set("pending".to_string()),
            identifiers: Set(serde_json::json!([])),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap()
    }

    /// Each step fails after its write is durable, as the domain service can,
    /// and is recorded for what it wrote.
    #[tokio::test]
    async fn a_step_is_recorded_for_what_it_stored_even_when_it_then_fails() {
        let Some(test_db) = test_db().await else {
            return;
        };
        let db = test_db.db.as_ref();
        let domain = domains::ActiveModel {
            domain: Set("*.example.com".to_string()),
            status: Set("pending".to_string()),
            is_wildcard: Set(true),
            verification_method: Set("dns-01".to_string()),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        let acme = AcmeAudit::new(db, "*.example.com");
        let provisioned = audit::DomainChange::Provisioned;

        // Nothing was written: nothing to record.
        let nothing: Result<(), &str> = acme.observe(provisioned, async { Err("refused") }).await;
        assert_eq!(nothing, Err("refused"));
        let first = acme
            .observe(provisioned, async {
                Ok::<_, ()>(order(db, &domain, "https://ca.example/order/1").await)
            })
            .await
            .unwrap();
        // Placing a new order removes the one it replaces.
        let second = acme
            .observe(provisioned, async {
                first.delete(db).await.unwrap();
                Ok::<_, ()>(order(db, &domain, "https://ca.example/order/2").await)
            })
            .await
            .unwrap();
        acme.observe(provisioned, second.delete(db)).await.unwrap();
        order(db, &domain, "https://ca.example/order/3").await;
        let failed = acme
            .observe(audit::DomainChange::OrderFinalized, async {
                let mut issued = domain.clone().into_active_model();
                issued.certificate = Set(Some("certificate-pem".to_string()));
                issued.update(db).await.unwrap();
                Err::<(), _>("the finished order could not be removed")
            })
            .await;
        assert!(failed.is_err());

        let rows = host_rows(db, "temps setup").await;
        let operations: Vec<&str> = rows.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            operations,
            [
                "DOMAIN_ORDER_CREATED",
                "DOMAIN_ORDER_CREATED",
                "DOMAIN_ORDER_CANCELLED",
                "DOMAIN_ORDER_FINALIZED",
            ]
        );
        for (_, data) in &rows {
            assert_eq!(data["domain"], "*.example.com");
            assert!(!data.to_string().contains("certificate-pem"), "{data}");
        }
    }
}
