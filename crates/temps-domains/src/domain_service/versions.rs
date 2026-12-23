// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What an ACME request was made for, and whether that still holds when it
//! answers. Ordering and finalizing take seconds to minutes, and meanwhile a
//! certificate can be imported, or the order replaced or cancelled: whatever
//! was stored or asked for since is newer and stays.

use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseTransaction, EntityTrait, QueryFilter, QuerySelect, Set,
    TransactionTrait,
};
use temps_entities::domains;
use tracing::warn;

use super::{ChallengeData, DomainLookup, DomainService, DomainServiceError};
use crate::tls::models::AcmeOrder;
use crate::tls::ChallengeType;

impl DomainServiceError {
    /// Whether the certificate asked for can no longer come from the order it
    /// was asked with, because that order or its domain is gone, the order was
    /// invalidated, or another certificate or order took its place: trying it
    /// again does nothing.
    pub(crate) fn leaves_nothing_to_retry(&self) -> bool {
        matches!(
            self,
            Self::NewerCertificateKept { .. }
                | Self::NewerOrderKept { .. }
                | Self::OrderReplaced { .. }
                | Self::ChallengeInvalidated { .. }
                | Self::NotFound(_)
                | Self::Superseded { .. }
        )
    }
}

/// The answer to an order overtaken by a certificate installed (imported, or
/// issued by another request) after it was asked for.
pub(super) fn newer_certificate_kept(domain: &domains::Model) -> DomainServiceError {
    DomainServiceError::NewerCertificateKept {
        domain: domain.domain.clone(),
        domain_id: domain.id,
    }
}

/// The certificate a domain had when it was decided to order one. Whatever waits between the decision and the order (a batch of
/// renewals, a DNS lookup) hands this on, so a certificate stored during the
/// wait is seen as the newer one.
#[derive(Clone)]
pub(crate) struct CertificateVersion {
    certificate: Option<String>,
    last_renewed: Option<DateTime<Utc>>,
}

impl From<&domains::Model> for CertificateVersion {
    fn from(row: &domains::Model) -> Self {
        Self {
            certificate: row.certificate.clone().filter(|pem| !pem.is_empty()),
            last_renewed: row.last_renewed,
        }
    }
}

impl From<&crate::tls::models::Certificate> for CertificateVersion {
    fn from(cert: &crate::tls::models::Certificate) -> Self {
        Self {
            certificate: Some(cert.certificate_pem.clone()).filter(|pem| !pem.is_empty()),
            last_renewed: cert.last_renewed,
        }
    }
}

/// How a request for a certificate differs from a person asking for one.
#[derive(Default)]
pub(super) struct ChallengeRequest<'a> {
    /// Do not report a failure as `ssl_certificate_failed` telemetry.
    pub(super) unreported: bool,
    /// Instead of the domain's own challenge preference.
    pub(super) challenge: Option<ChallengeType>,
    /// The certificate this one is to replace; what the domain has when the
    /// request arrives, unless it was decided earlier.
    pub(super) decided: Option<&'a CertificateVersion>,
    /// Called right before the provider sends the order to the CA (on-demand
    /// issuance spends its order slot there).
    pub(super) order_going_out: Option<&'a (dyn Fn() + Send + Sync)>,
}

/// The order a failed finalization was for.
pub(super) struct FailedOrder<'a> {
    pub(super) url: &'a str,
    /// Why the CA will never accept it any more, when it said so.
    pub(super) invalidated: Option<&'a str>,
}

impl DomainService {
    /// Row `domain_id` as it is now, held until `txn` ends: what a request
    /// read before it asked the certificate authority may be out of date.
    pub(super) async fn locked_domain(
        txn: &DatabaseTransaction,
        domain_id: i32,
    ) -> Result<domains::Model, DomainServiceError> {
        domains::Entity::find_by_id(domain_id)
            .lock_exclusive()
            .one(txn)
            .await?
            .ok_or_else(|| {
                DomainServiceError::NotFound(format!(
                    "Domain {domain_id} was deleted while its certificate was being ordered"
                ))
            })
    }

    /// Whether a certificate that can be served was stored on the domain since
    /// it had `read`. An import counts even when it stored the same one, for
    /// how it is to be renewed may differ.
    pub(super) fn installed_since(read: &CertificateVersion, now: &domains::Model) -> bool {
        let current = CertificateVersion::from(now);
        (current.certificate != read.certificate || current.last_renewed != read.last_renewed)
            && Self::has_usable_certificate(now)
    }

    /// Whether row `domain_id` serves a certificate right now. A failed read
    /// says no.
    pub(super) async fn serves_certificate(&self, domain_id: i32) -> bool {
        match domains::Entity::find_by_id(domain_id)
            .filter(domains::Column::SupersededAt.is_null())
            .one(self.db.as_ref())
            .await
        {
            Ok(row) => row.is_some_and(|row| Self::can_reuse_serving_certificate(&row)),
            Err(e) => {
                warn!(
                    "Could not read domain ID {} to see whether it serves a certificate: {}",
                    domain_id, e
                );
                false
            }
        }
    }

    /// Whether the certificate `read` is no longer the domain's (another took
    /// its place, or the domain was deleted): a renewal of it that failed, or
    /// was refused, leaves nothing to do. A failed read says no, so the
    /// failure is still reported.
    pub(crate) async fn replaced_since(&self, read: &crate::tls::models::Certificate) -> bool {
        match domains::Entity::find_by_id(read.id)
            .one(self.db.as_ref())
            .await
        {
            Ok(Some(now)) => Self::installed_since(&read.into(), &now),
            Ok(None) => true,
            Err(e) => {
                warn!(
                    "Could not read domain {} (id {}) to see whether its certificate was \
                     replaced: {}",
                    read.domain, read.id, e
                );
                false
            }
        }
    }

    /// Store why an ACME step for the domain, as it was `read` before the
    /// step, failed. Nothing is stored over a certificate installed
    /// meanwhile: the failure is not that one's. With `order`, the step was
    /// finalizing it: the status says so too, serving on while a usable
    /// certificate remains, and an order the CA invalidated is ended. An
    /// order replaced or cancelled meanwhile leaves the domain as it is, and
    /// the answer is `false`.
    pub(super) async fn store_acme_failure(
        &self,
        read: &domains::Model,
        error: &str,
        error_type: &str,
        challenge_type: &ChallengeType,
        order: Option<FailedOrder<'_>>,
    ) -> Result<bool, DomainServiceError> {
        use temps_entities::acme_orders;
        let txn = self.db.begin().await?;
        let current = Self::locked_domain(&txn, read.id).await?;
        if let Some(order) = &order {
            if !acme_orders::still_open(&txn, read.id, order.url).await? {
                txn.rollback().await?;
                return Ok(false);
            }
            if let Some(detail) = order.invalidated {
                acme_orders::end(&txn, read.id, order.url, detail).await?;
            }
        }
        if Self::installed_since(&read.into(), &current) {
            txn.commit().await?;
            return Ok(true);
        }
        let usable = Self::has_usable_certificate(&current);
        let mut failed: domains::ActiveModel = current.into();
        if order.is_some() {
            // A failed renewal must not take down a domain that is still
            // serving a valid certificate: STATUS_ACTIVE_RENEWAL_FAILED is
            // still served by the proxy (it is in CERT_SERVING_STATUSES), but
            // a distinct state so operators are alerted and can fix the
            // renewal before the certificate expires. With no usable one it
            // is "failed" (HTTPS is genuinely down).
            failed.status = Set(if usable {
                warn!(
                    "Renewal failed for domain {} but its existing certificate is still valid; \
                     keeping it served as '{}'. Operator action needed before expiry.",
                    read.domain,
                    domains::STATUS_ACTIVE_RENEWAL_FAILED
                );
                domains::STATUS_ACTIVE_RENEWAL_FAILED.to_string()
            } else {
                "failed".to_string()
            });
        }
        failed.last_error = Set(Some(error.to_string()));
        failed.last_error_type = Set(Some(error_type.to_string()));
        failed.failure_cause = Set(Some(
            crate::failure_cause::classify_for(error, challenge_type)
                .as_str()
                .to_string(),
        ));
        failed.update(&txn).await?;
        txn.commit().await?;
        Ok(true)
    }

    /// The domain's order that a new one, or a certificate the CA issued
    /// outright, takes the place of: as it is now, with the receipt of the
    /// DNS records published for it while the CA was answering, held until
    /// `txn` ends. One cancelled meanwhile is returned as it was `read`, for
    /// the records published for it are still there.
    ///
    /// An open order that was not there when this one was asked for (`read` is
    /// another, or none) is the newer one, and is refused as
    /// [`DomainServiceError::NewerOrderKept`]: whoever placed it was already
    /// told which challenge to answer. Requests of one process wait for each
    /// other, but the proxy orders for visitors on its own.
    pub(super) async fn order_to_replace(
        txn: &DatabaseTransaction,
        domain: &domains::Model,
        read: Option<AcmeOrder>,
    ) -> Result<Option<AcmeOrder>, DomainServiceError> {
        use temps_entities::acme_orders;
        let Some(now) = acme_orders::latest_for_update(txn, domain.id)
            .await?
            .map(AcmeOrder::from)
        else {
            return Ok(read);
        };
        // The CA can hand out one order twice, with another challenge.
        let known =
            read.is_some_and(|read| read.order_url == now.order_url && read.token == now.token);
        if !known && acme_orders::is_open(&now.status) {
            return Err(DomainServiceError::NewerOrderKept {
                domain: domain.domain.clone(),
                domain_id: domain.id,
                order_url: now.order_url,
            });
        }
        Ok(Some(now))
    }

    /// The order at `order_url` is done with, in `txn`: it is deleted, or
    /// kept as `valid` while its receipt still lists DNS records to remove.
    pub(super) async fn retire_order_on(
        txn: &DatabaseTransaction,
        domain_id: i32,
        order_url: &str,
        lists_dns_records: bool,
    ) -> Result<(), sea_orm::DbErr> {
        use temps_entities::acme_orders;
        if !lists_dns_records {
            return Self::delete_order_on(txn, domain_id, order_url).await;
        }
        acme_orders::Entity::update_many()
            .col_expr(
                acme_orders::Column::Status,
                sea_orm::sea_query::Expr::value(acme_orders::STATUS_VALID),
            )
            .filter(acme_orders::Column::DomainId.eq(domain_id))
            .filter(acme_orders::Column::OrderUrl.eq(order_url))
            .exec(txn)
            .await?;
        Ok(())
    }

    /// Finalize the order `requested` is about, and no other: one that took
    /// its place meanwhile may not have its DNS records in place yet.
    pub async fn complete_requested(
        &self,
        requested: &ChallengeData,
        user_email: &str,
    ) -> Result<domains::Model, DomainServiceError> {
        self.complete_challenge_with(
            DomainLookup::Name(&requested.domain),
            user_email,
            true,
            requested.order_url.as_deref(),
        )
        .await
    }

    /// Delete the order of domain `domain_id` at `order_url`, in `txn`.
    pub(super) async fn delete_order_on(
        txn: &DatabaseTransaction,
        domain_id: i32,
        order_url: &str,
    ) -> Result<(), sea_orm::DbErr> {
        use temps_entities::acme_orders;
        acme_orders::Entity::delete_many()
            .filter(acme_orders::Column::DomainId.eq(domain_id))
            .filter(acme_orders::Column::OrderUrl.eq(order_url))
            .exec(txn)
            .await?;
        Ok(())
    }
}
