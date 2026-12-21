// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use async_trait::async_trait;
use chrono::{Duration, Utc};
use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::*;
use std::sync::Arc;
use temps_core::{EncryptionService, UtcDateTime};
use temps_database::DbConnection;

use super::errors::RepositoryError;
use super::models::*;

/// What a write conditioned on an order's stored authorizations did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConditionalOrderWrite {
    Applied,
    /// No order at that URL any more: cancelled or replaced meanwhile.
    Missing,
    /// The order's authorizations no longer equal the expected value: someone
    /// else saved a newer DNS cleanup receipt, so nothing was written.
    Changed,
}

#[async_trait]
pub trait CertificateRepository: Send + Sync {
    // Certificate operations
    async fn save_certificate(&self, cert: Certificate) -> Result<Certificate, RepositoryError>;
    async fn find_certificate_by_id(&self, id: i32)
        -> Result<Option<Certificate>, RepositoryError>;
    async fn find_certificate(&self, domain: &str) -> Result<Option<Certificate>, RepositoryError>;
    async fn find_certificate_for_sni(
        &self,
        sni: &str,
    ) -> Result<Option<Certificate>, RepositoryError>;
    async fn list_certificates(
        &self,
        filter: CertificateFilter,
    ) -> Result<Vec<Certificate>, RepositoryError>;
    async fn update_certificate_status(
        &self,
        domain: &str,
        status: CertificateStatus,
    ) -> Result<(), RepositoryError>;
    async fn delete_certificate(&self, domain: &str) -> Result<(), RepositoryError>;
    async fn find_expiring_certificates(
        &self,
        days: i32,
    ) -> Result<Vec<Certificate>, RepositoryError>;

    /// Bounded keyset page for the renewal scheduler. Production implementations
    /// must page in the database; the default supports in-memory repositories.
    async fn expiring_certificate_page(
        &self,
        days: i32,
        after_id: i32,
    ) -> Result<Vec<Certificate>, RepositoryError> {
        let mut certs = self.find_expiring_certificates(days).await?;
        certs.retain(|cert| cert.id > after_id);
        certs.sort_by_key(|cert| cert.id);
        certs.truncate(100);
        Ok(certs)
    }

    // DNS challenge operations
    async fn save_dns_challenge(&self, data: DnsChallengeData) -> Result<(), RepositoryError>;
    async fn find_dns_challenge(
        &self,
        domain: &str,
    ) -> Result<Option<DnsChallengeData>, RepositoryError>;
    async fn delete_dns_challenge(&self, domain: &str) -> Result<(), RepositoryError>;

    // HTTP challenge operations
    async fn save_http_challenge(&self, data: HttpChallengeData) -> Result<(), RepositoryError>;
    async fn find_http_challenge(
        &self,
        domain: &str,
    ) -> Result<Option<HttpChallengeData>, RepositoryError>;
    async fn delete_http_challenge(&self, domain: &str) -> Result<(), RepositoryError>;

    // ACME account operations
    async fn save_acme_account(&self, account: AcmeAccount) -> Result<(), RepositoryError>;
    async fn find_acme_account(
        &self,
        email: &str,
        environment: &str,
    ) -> Result<Option<AcmeAccount>, RepositoryError>;

    // ACME order operations
    async fn save_acme_order(&self, order: AcmeOrder) -> Result<AcmeOrder, RepositoryError>;
    async fn find_acme_order_by_domain(
        &self,
        domain_id: i32,
    ) -> Result<Option<AcmeOrder>, RepositoryError>;
    async fn find_acme_order_by_url(
        &self,
        order_url: &str,
    ) -> Result<Option<AcmeOrder>, RepositoryError>;
    async fn list_all_orders(&self) -> Result<Vec<AcmeOrder>, RepositoryError>;
    async fn list_all_orders_paginated(
        &self,
        page: u64,
        page_size: u64,
    ) -> Result<Vec<AcmeOrder>, RepositoryError>;
    async fn update_acme_order_status(
        &self,
        order_url: &str,
        status: &str,
        error: Option<String>,
    ) -> Result<(), RepositoryError>;
    /// Replace the authorizations of the order at `order_url`, never creating
    /// it and never writing its status: a caller's copy of the order can be
    /// older than an issuance or invalidation stored meanwhile. With
    /// `expected`, the write applies only while the stored authorizations
    /// still equal it, so a caller holding an older copy cannot overwrite a
    /// DNS cleanup receipt saved since.
    async fn update_acme_order_authorizations(
        &self,
        order_url: &str,
        expected: Option<&serde_json::Value>,
        authorizations: Option<serde_json::Value>,
    ) -> Result<ConditionalOrderWrite, RepositoryError>;
    async fn delete_acme_order(&self, order_url: &str) -> Result<(), RepositoryError>;
    /// Delete the order at `order_url` only while its authorizations still
    /// equal `expected`; see [`Self::update_acme_order_authorizations`].
    async fn delete_acme_order_if_unchanged(
        &self,
        order_url: &str,
        expected: &serde_json::Value,
    ) -> Result<ConditionalOrderWrite, RepositoryError>;

    // TLS ACME certificate operations (for TLS-ALPN challenges)
    async fn save_tls_acme_certificate(
        &self,
        domain: &str,
        cert_pem: &str,
        key_pem: &str,
        expires_at: UtcDateTime,
    ) -> Result<(), RepositoryError>;
    async fn find_tls_acme_certificate(
        &self,
        domain: &str,
    ) -> Result<Option<(String, String)>, RepositoryError>;
    async fn delete_tls_acme_certificate(&self, domain: &str) -> Result<(), RepositoryError>;
}

pub struct DefaultCertificateRepository {
    db: Arc<DbConnection>,
    encryption_service: Arc<EncryptionService>,
}

impl DefaultCertificateRepository {
    pub fn new(db: Arc<DbConnection>, encryption_service: Arc<EncryptionService>) -> Self {
        Self {
            db,
            encryption_service,
        }
    }

    /// [`ConditionalOrderWrite`] for a conditional write on the order at
    /// `order_url` that touched `rows_affected` rows.
    async fn conditional_write_outcome(
        &self,
        order_url: &str,
        rows_affected: u64,
    ) -> Result<ConditionalOrderWrite, RepositoryError> {
        use temps_entities::acme_orders;

        if rows_affected > 0 {
            return Ok(ConditionalOrderWrite::Applied);
        }
        let exists = acme_orders::Entity::find()
            .filter(acme_orders::Column::OrderUrl.eq(order_url))
            .one(self.db.as_ref())
            .await?
            .is_some();
        Ok(if exists {
            ConditionalOrderWrite::Changed
        } else {
            ConditionalOrderWrite::Missing
        })
    }

    /// Decrypt the private key from an encrypted certificate
    fn decrypt_certificate(&self, mut cert: Certificate) -> Result<Certificate, RepositoryError> {
        if !cert.private_key_pem.is_empty() {
            cert.private_key_pem = self
                .encryption_service
                .decrypt_string(&cert.private_key_pem)
                .map_err(|e| {
                    RepositoryError::Internal(format!("Failed to decrypt private key: {}", e))
                })?;
        }
        Ok(cert)
    }
}

#[async_trait]
impl CertificateRepository for DefaultCertificateRepository {
    async fn save_certificate(&self, cert: Certificate) -> Result<Certificate, RepositoryError> {
        use temps_entities::domains;

        // ADR-041 §7a step (b): guard against downgrading a correct verification_method.
        //
        // Before this fix, `generate_certificate_from_order` hardcoded "acme" and
        // `save_certificate`'s upsert unconditionally overwrote `verification_method`,
        // so a provisioning run could turn a correctly-set `"http-01"` row into `"acme"`.
        // Reject the alias values here so any code path that still produces them is caught
        // immediately rather than silently producing an unrenewable certificate.
        //
        // The backfill migration (m20260831_000002) corrects existing rows; this guard
        // prevents regression after the backfill.
        if matches!(cert.verification_method.as_str(), "acme" | "http") {
            return Err(RepositoryError::Internal(format!(
                "save_certificate: verification_method '{}' is a legacy alias — \
                 use 'http-01' or 'dns-01'. Check generate_certificate_from_order \
                 for the code path that produced this value.",
                cert.verification_method
            )));
        }

        // Encrypt the private key before saving
        let encrypted_private_key = if !cert.private_key_pem.is_empty() {
            self.encryption_service
                .encrypt_string(&cert.private_key_pem)
                .map_err(|e| {
                    RepositoryError::Internal(format!("Failed to encrypt private key: {}", e))
                })?
        } else {
            String::new()
        };

        // Create a modified certificate with encrypted key
        let mut cert_with_encrypted_key = cert.clone();
        cert_with_encrypted_key.private_key_pem = encrypted_private_key.clone();
        // Stored under its canonical name, the one live row of that name.
        cert_with_encrypted_key.domain = domains::normalize_name(&cert.domain);
        if !domains::is_storable_name(&cert_with_encrypted_key.domain) {
            return Err(RepositoryError::InvalidData(format!(
                "Domain {} is not ASCII; enter an international name as punycode (xn--...)",
                cert.domain
            )));
        }

        let mut active_model: domains::ActiveModel = (&cert_with_encrypted_key).into();

        let mut update_columns = vec![
            domains::Column::Certificate,
            domains::Column::PrivateKey,
            domains::Column::ExpirationTime,
            domains::Column::LastRenewed,
            domains::Column::Status,
            domains::Column::UpdatedAt,
            // ADR-041 §7a step (b): VerificationMethod is still updated on
            // conflict so that import (Path B) can set it to the declared
            // renewal_method. The alias guard above ensures only valid values
            // ("http-01", "dns-01", "manual") reach this point.
            domains::Column::VerificationMethod,
            domains::Column::IsWildcard,
            domains::Column::LastError,
            domains::Column::LastErrorType,
        ];
        // Installing a certificate ends whatever failed before it, as on every
        // other installation path: without this a renewed or imported row
        // kept its on-demand backoff and streak, and the next failure started
        // high on the ladder (or a future deadline blocked retries).
        if matches!(cert.status, CertificateStatus::Active) {
            active_model.clear_certificate_failure();
            update_columns.extend([
                domains::Column::OnDemandBackoffUntil,
                domains::Column::OnDemandFailureStreak,
                domains::Column::OnDemandLastFailureAt,
                domains::Column::FailureCause,
            ]);
        }

        let result = domains::Entity::insert(active_model.clone())
            .on_conflict(
                domains::live_name_conflict()
                    .update_columns(update_columns)
                    .to_owned(),
            )
            .exec_with_returning(self.db.as_ref())
            .await?;

        // Return the original certificate with unencrypted key (for immediate use)
        let mut returned_cert: Certificate = result.into();
        returned_cert.private_key_pem = cert.private_key_pem;
        Ok(returned_cert)
    }

    async fn find_certificate(&self, domain: &str) -> Result<Option<Certificate>, RepositoryError> {
        use temps_entities::domains;

        let result = domains::Entity::find()
            .filter(domains::live_named([domain]))
            .one(self.db.as_ref())
            .await?;

        match result {
            Some(entity) => {
                let cert: Certificate = entity.into();
                Ok(Some(self.decrypt_certificate(cert)?))
            }
            None => Ok(None),
        }
    }

    async fn find_certificate_by_id(
        &self,
        id: i32,
    ) -> Result<Option<Certificate>, RepositoryError> {
        use temps_entities::domains;

        let result = domains::Entity::find()
            .filter(domains::Column::Id.eq(id))
            .one(self.db.as_ref())
            .await?;

        match result {
            Some(entity) => {
                let cert: Certificate = entity.into();
                Ok(Some(self.decrypt_certificate(cert)?))
            }
            None => Ok(None),
        }
    }

    /// The certificate served for `sni`, by the proxy's rule: the row named
    /// exactly `sni`, then the one-label wildcard covering it, then the
    /// wildcard named after `sni` when its certificate lists `sni`
    /// (`temps_entities::domains::{wildcard_covering, base_name_wildcard}`).
    async fn find_certificate_for_sni(
        &self,
        sni: &str,
    ) -> Result<Option<Certificate>, RepositoryError> {
        let servable = |cert: &Certificate| {
            !cert.certificate_pem.is_empty() && !cert.private_key_pem.is_empty()
        };

        if let Some(cert) = self.find_certificate(sni).await? {
            if servable(&cert) {
                return Ok(Some(cert));
            }
        }

        if let Some(wildcard) = temps_entities::domains::wildcard_covering(sni) {
            if let Some(cert) = self.find_certificate(&wildcard).await? {
                if servable(&cert) {
                    return Ok(Some(cert));
                }
            }
        }

        if let Some(wildcard) = temps_entities::domains::base_name_wildcard(sni) {
            if let Some(cert) = self.find_certificate(&wildcard).await? {
                if servable(&cert)
                    && temps_core::certificate_names::pem_leaf_lists_dns_name(
                        &cert.certificate_pem,
                        sni,
                    )
                {
                    return Ok(Some(cert));
                }
            }
        }

        Ok(None)
    }

    async fn list_certificates(
        &self,
        filter: CertificateFilter,
    ) -> Result<Vec<Certificate>, RepositoryError> {
        use temps_entities::domains;

        // Live rows: a superseded duplicate is never served or renewed.
        let mut query = domains::Entity::find().filter(domains::live());

        // Apply status filter
        if let Some(status) = &filter.status {
            let status_str = match status {
                CertificateStatus::Active => "active",
                CertificateStatus::Pending => "pending",
                CertificateStatus::PendingDns => "pending_dns",
                CertificateStatus::PendingValidation => "pending_validation",
                CertificateStatus::Failed { .. } => "failed",
                CertificateStatus::Expired => "expired",
            };
            query = query.filter(domains::Column::Status.eq(status_str));
        }

        // Apply wildcard filter
        if let Some(is_wildcard) = filter.is_wildcard {
            query = query.filter(domains::Column::IsWildcard.eq(is_wildcard));
        }

        // Apply expiring filter
        if let Some(days) = filter.expiring_within_days {
            let expiry_date = Utc::now() + Duration::days(days as i64);
            query = query.filter(
                Condition::all()
                    .add(domains::Column::ExpirationTime.is_not_null())
                    .add(domains::Column::ExpirationTime.lte(expiry_date)),
            );
        }

        // Apply domain pattern filter
        if let Some(pattern) = &filter.domain_pattern {
            query = query.filter(domains::Column::Domain.contains(pattern));
        }

        let results = query.all(self.db.as_ref()).await?;

        // Decrypt all certificates
        let certs: Vec<Certificate> = results.into_iter().map(Into::into).collect();
        certs
            .into_iter()
            .map(|cert| self.decrypt_certificate(cert))
            .collect()
    }

    async fn update_certificate_status(
        &self,
        domain: &str,
        status: CertificateStatus,
    ) -> Result<(), RepositoryError> {
        use temps_entities::domains;

        let (status_str, last_error, last_error_type) = match &status {
            CertificateStatus::Active => ("active", None, None),
            CertificateStatus::Pending => ("pending", None, None),
            CertificateStatus::PendingDns => ("pending_dns", None, None),
            CertificateStatus::PendingValidation => ("pending_validation", None, None),
            CertificateStatus::Failed { error, error_type } => {
                ("failed", Some(error.as_str()), Some(error_type.as_str()))
            }
            CertificateStatus::Expired => ("expired", None, None),
        };

        let result = domains::Entity::update_many()
            .filter(domains::live_named([domain]))
            .set(domains::ActiveModel {
                status: Set(status_str.to_string()),
                last_error: Set(last_error.map(String::from)),
                last_error_type: Set(last_error_type.map(String::from)),
                updated_at: Set(Utc::now()),
                ..Default::default()
            })
            .exec(self.db.as_ref())
            .await?;

        if result.rows_affected == 0 {
            return Err(RepositoryError::NotFound(format!(
                "Domain '{}' not found",
                domain
            )));
        }

        Ok(())
    }

    async fn delete_certificate(&self, domain: &str) -> Result<(), RepositoryError> {
        use temps_entities::domains;

        let result = domains::Entity::delete_many()
            .filter(domains::live_named([domain]))
            .exec(self.db.as_ref())
            .await?;

        if result.rows_affected == 0 {
            return Err(RepositoryError::NotFound(format!(
                "Domain '{}' not found",
                domain
            )));
        }

        Ok(())
    }

    async fn find_expiring_certificates(
        &self,
        days: i32,
    ) -> Result<Vec<Certificate>, RepositoryError> {
        use temps_entities::domains;

        let expiry_date = Utc::now() + Duration::days(days as i64);
        // Include any domain with an expiring certificate, regardless of current status.
        // Previously this was filtered to `status = "active"`, which meant a single failed
        // renewal attempt would leave the domain stuck in `pending_http`/`challenge_requested`
        // and it would never be retried — the cert would silently expire.
        //
        // We now include all domains with a stored certificate that's about to expire and
        // let `check_and_renew_certificates` decide what to do with each row. Domains that
        // have no certificate (truly never-provisioned) still get filtered out by the
        // `expiration_time IS NOT NULL` clause.
        let results = domains::Entity::find()
            .filter(domains::live())
            .filter(
                Condition::all()
                    .add(domains::Column::ExpirationTime.is_not_null())
                    .add(domains::Column::ExpirationTime.lte(expiry_date)),
            )
            .all(self.db.as_ref())
            .await?;

        // Decrypt all certificates
        let certs: Vec<Certificate> = results.into_iter().map(Into::into).collect();
        certs
            .into_iter()
            .map(|cert| self.decrypt_certificate(cert))
            .collect()
    }

    async fn expiring_certificate_page(
        &self,
        days: i32,
        after_id: i32,
    ) -> Result<Vec<Certificate>, RepositoryError> {
        use temps_entities::domains;
        // Live rows only: a superseded duplicate is never renewed.
        let results = domains::Entity::find()
            .filter(domains::live())
            .filter(domains::Column::Id.gt(after_id))
            .filter(
                domains::Column::ExpirationTime.lte(Utc::now() + Duration::days(i64::from(days))),
            )
            .order_by_asc(domains::Column::Id)
            .limit(100)
            .all(self.db.as_ref())
            .await?;
        results
            .into_iter()
            .map(|row| self.decrypt_certificate(row.into()))
            .collect()
    }

    async fn save_dns_challenge(&self, data: DnsChallengeData) -> Result<(), RepositoryError> {
        use temps_entities::domains;

        let result = domains::Entity::update_many()
            .filter(domains::live_named([&data.domain]))
            .set(domains::ActiveModel {
                status: Set("pending_dns".to_string()),
                dns_challenge_token: Set(Some(data.txt_record_name.clone())),
                dns_challenge_value: Set(Some(data.txt_record_value.clone())),
                last_error: Set(data.order_url.clone()), // Store order URL in last_error temporarily
                updated_at: Set(Utc::now()),
                ..Default::default()
            })
            .exec(self.db.as_ref())
            .await?;

        // If domain doesn't exist, create it
        if result.rows_affected == 0 {
            let new_domain = domains::ActiveModel {
                domain: Set(domains::normalize_name(&data.domain)),
                status: Set("pending_dns".to_string()),
                dns_challenge_token: Set(Some(data.txt_record_name)),
                dns_challenge_value: Set(Some(data.txt_record_value)),
                last_error: Set(data.order_url),
                created_at: Set(data.created_at),
                updated_at: Set(Utc::now()),
                verification_method: Set("dns-01".to_string()),
                is_wildcard: Set(data.domain.starts_with("*.")),
                ..Default::default()
            };
            domains::Entity::insert(new_domain)
                .exec(self.db.as_ref())
                .await?;
        }

        Ok(())
    }

    async fn find_dns_challenge(
        &self,
        domain: &str,
    ) -> Result<Option<DnsChallengeData>, RepositoryError> {
        use temps_entities::domains;

        let result = domains::Entity::find()
            .filter(domains::live_named([domain]))
            .filter(domains::Column::Status.eq("pending_dns"))
            .one(self.db.as_ref())
            .await?;

        Ok(result.and_then(|r| {
            match (r.dns_challenge_token, r.dns_challenge_value) {
                (Some(token), Some(value)) => Some(DnsChallengeData {
                    domain: r.domain,
                    txt_record_name: token,
                    txt_record_value: value,
                    order_url: r.last_error, // Order URL stored in last_error
                    created_at: r.created_at,
                }),
                _ => None,
            }
        }))
    }

    async fn delete_dns_challenge(&self, domain: &str) -> Result<(), RepositoryError> {
        use temps_entities::domains;

        domains::Entity::update_many()
            .filter(domains::live_named([domain]))
            .set(domains::ActiveModel {
                dns_challenge_token: Set(None),
                dns_challenge_value: Set(None),
                updated_at: Set(Utc::now()),
                ..Default::default()
            })
            .exec(self.db.as_ref())
            .await?;

        Ok(())
    }

    async fn save_http_challenge(&self, data: HttpChallengeData) -> Result<(), RepositoryError> {
        use temps_entities::domains;

        let result = domains::Entity::update_many()
            .filter(domains::live_named([&data.domain]))
            .set(domains::ActiveModel {
                status: Set("pending_http".to_string()),
                http_challenge_token: Set(Some(data.token.clone())),
                http_challenge_key_authorization: Set(Some(data.key_authorization.clone())),
                last_error: Set(data.validation_url.clone()), // Store validation URL in last_error temporarily
                last_error_type: Set(data.order_url.clone()), // Store order URL in last_error_type temporarily
                updated_at: Set(Utc::now()),
                ..Default::default()
            })
            .exec(self.db.as_ref())
            .await?;

        // If domain doesn't exist, create it
        if result.rows_affected == 0 {
            let new_domain = domains::ActiveModel {
                domain: Set(domains::normalize_name(&data.domain)),
                status: Set("pending_http".to_string()),
                http_challenge_token: Set(Some(data.token)),
                http_challenge_key_authorization: Set(Some(data.key_authorization)),
                last_error: Set(data.validation_url),
                last_error_type: Set(data.order_url), // Store order URL in last_error_type temporarily
                created_at: Set(data.created_at),
                updated_at: Set(Utc::now()),
                verification_method: Set("http-01".to_string()),
                is_wildcard: Set(data.domain.starts_with("*.")),
                ..Default::default()
            };
            domains::Entity::insert(new_domain)
                .exec(self.db.as_ref())
                .await?;
        }

        Ok(())
    }

    async fn find_http_challenge(
        &self,
        domain: &str,
    ) -> Result<Option<HttpChallengeData>, RepositoryError> {
        use temps_entities::domains;

        let result = domains::Entity::find()
            .filter(domains::live_named([domain]))
            .filter(domains::Column::Status.eq("pending_http"))
            .one(self.db.as_ref())
            .await?;

        Ok(result.and_then(|r| {
            match (r.http_challenge_token, r.http_challenge_key_authorization) {
                (Some(token), Some(key_auth)) => Some(HttpChallengeData {
                    domain: r.domain,
                    token,
                    key_authorization: key_auth,
                    validation_url: r.last_error, // Validation URL stored in last_error
                    order_url: r.last_error_type, // Order URL stored in last_error_type
                    created_at: r.created_at,
                }),
                _ => None,
            }
        }))
    }

    async fn delete_http_challenge(&self, domain: &str) -> Result<(), RepositoryError> {
        use temps_entities::domains;

        domains::Entity::update_many()
            .filter(domains::live_named([domain]))
            .set(domains::ActiveModel {
                http_challenge_token: Set(None),
                http_challenge_key_authorization: Set(None),
                updated_at: Set(Utc::now()),
                ..Default::default()
            })
            .exec(self.db.as_ref())
            .await?;

        Ok(())
    }

    async fn save_acme_account(&self, account: AcmeAccount) -> Result<(), RepositoryError> {
        use temps_entities::acme_accounts;

        let new_account = acme_accounts::ActiveModel {
            email: Set(account.email),
            environment: Set(account.environment),
            url: Set("https://acme-v02.api.letsencrypt.org/directory".to_string()), // Default URL
            account_data: Set(account.credentials),
            created_at: Set(account.created_at),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };

        acme_accounts::Entity::insert(new_account)
            .exec(self.db.as_ref())
            .await?;

        Ok(())
    }

    async fn find_acme_account(
        &self,
        email: &str,
        environment: &str,
    ) -> Result<Option<AcmeAccount>, RepositoryError> {
        use temps_entities::acme_accounts;

        let result = acme_accounts::Entity::find()
            .filter(acme_accounts::Column::Email.eq(email))
            .filter(acme_accounts::Column::Environment.eq(environment))
            .one(self.db.as_ref())
            .await?;

        Ok(result.map(|r| AcmeAccount {
            email: r.email,
            environment: r.environment,
            credentials: r.account_data,
            created_at: r.created_at,
        }))
    }

    async fn save_acme_order(&self, order: AcmeOrder) -> Result<AcmeOrder, RepositoryError> {
        use temps_entities::acme_orders;

        let new_order = acme_orders::ActiveModel {
            order_url: Set(order.order_url),
            domain_id: Set(order.domain_id),
            email: Set(order.email),
            status: Set(order.status),
            identifiers: Set(order.identifiers),
            authorizations: Set(order.authorizations),
            finalize_url: Set(order.finalize_url),
            certificate_url: Set(order.certificate_url),
            error: Set(order.error),
            error_type: Set(order.error_type),
            token: Set(order.token),
            key_authorization: Set(order.key_authorization),
            expires_at: Set(order.expires_at),
            ..Default::default()
        };

        let result = acme_orders::Entity::insert(new_order)
            .on_conflict(
                OnConflict::column(acme_orders::Column::OrderUrl)
                    .update_columns([
                        acme_orders::Column::Status,
                        acme_orders::Column::Authorizations,
                        acme_orders::Column::FinalizeUrl,
                        acme_orders::Column::CertificateUrl,
                        acme_orders::Column::Error,
                        acme_orders::Column::ErrorType,
                        acme_orders::Column::Token,
                        acme_orders::Column::KeyAuthorization,
                        acme_orders::Column::UpdatedAt,
                    ])
                    .to_owned(),
            )
            .exec_with_returning(self.db.as_ref())
            .await?;

        Ok(AcmeOrder {
            id: result.id,
            order_url: result.order_url,
            domain_id: result.domain_id,
            email: result.email,
            status: result.status,
            identifiers: result.identifiers,
            authorizations: result.authorizations,
            finalize_url: result.finalize_url,
            certificate_url: result.certificate_url,
            error: result.error,
            error_type: result.error_type,
            token: result.token,
            key_authorization: result.key_authorization,
            created_at: result.created_at,
            updated_at: result.updated_at,
            expires_at: result.expires_at,
        })
    }

    async fn find_acme_order_by_domain(
        &self,
        domain_id: i32,
    ) -> Result<Option<AcmeOrder>, RepositoryError> {
        use temps_entities::acme_orders;

        let result = acme_orders::Entity::find()
            .filter(acme_orders::Column::DomainId.eq(domain_id))
            .order_by_desc(acme_orders::Column::CreatedAt)
            .one(self.db.as_ref())
            .await?;

        Ok(result.map(|r| AcmeOrder {
            id: r.id,
            order_url: r.order_url,
            domain_id: r.domain_id,
            email: r.email,
            status: r.status,
            identifiers: r.identifiers,
            authorizations: r.authorizations,
            finalize_url: r.finalize_url,
            certificate_url: r.certificate_url,
            error: r.error,
            error_type: r.error_type,
            token: r.token,
            key_authorization: r.key_authorization,
            created_at: r.created_at,
            updated_at: r.updated_at,
            expires_at: r.expires_at,
        }))
    }

    async fn find_acme_order_by_url(
        &self,
        order_url: &str,
    ) -> Result<Option<AcmeOrder>, RepositoryError> {
        use temps_entities::acme_orders;

        let result = acme_orders::Entity::find()
            .filter(acme_orders::Column::OrderUrl.eq(order_url))
            .one(self.db.as_ref())
            .await?;

        Ok(result.map(|r| AcmeOrder {
            id: r.id,
            order_url: r.order_url,
            domain_id: r.domain_id,
            email: r.email,
            status: r.status,
            identifiers: r.identifiers,
            authorizations: r.authorizations,
            finalize_url: r.finalize_url,
            certificate_url: r.certificate_url,
            error: r.error,
            error_type: r.error_type,
            token: r.token,
            key_authorization: r.key_authorization,
            created_at: r.created_at,
            updated_at: r.updated_at,
            expires_at: r.expires_at,
        }))
    }

    async fn list_all_orders(&self) -> Result<Vec<AcmeOrder>, RepositoryError> {
        use temps_entities::acme_orders;

        let results = acme_orders::Entity::find()
            .order_by_desc(acme_orders::Column::CreatedAt)
            .all(self.db.as_ref())
            .await?;

        Ok(results
            .into_iter()
            .map(|r| AcmeOrder {
                id: r.id,
                order_url: r.order_url,
                domain_id: r.domain_id,
                email: r.email,
                status: r.status,
                identifiers: r.identifiers,
                authorizations: r.authorizations,
                finalize_url: r.finalize_url,
                certificate_url: r.certificate_url,
                error: r.error,
                error_type: r.error_type,
                token: r.token,
                key_authorization: r.key_authorization,
                created_at: r.created_at,
                updated_at: r.updated_at,
                expires_at: r.expires_at,
            })
            .collect())
    }

    async fn list_all_orders_paginated(
        &self,
        page: u64,
        page_size: u64,
    ) -> Result<Vec<AcmeOrder>, RepositoryError> {
        use temps_entities::acme_orders;

        let results = acme_orders::Entity::find()
            .order_by_desc(acme_orders::Column::CreatedAt)
            .paginate(self.db.as_ref(), page_size)
            .fetch_page(temps_core::config::page_index(page))
            .await?;

        Ok(results
            .into_iter()
            .map(|r| AcmeOrder {
                id: r.id,
                order_url: r.order_url,
                domain_id: r.domain_id,
                email: r.email,
                status: r.status,
                identifiers: r.identifiers,
                authorizations: r.authorizations,
                finalize_url: r.finalize_url,
                certificate_url: r.certificate_url,
                error: r.error,
                error_type: r.error_type,
                token: r.token,
                key_authorization: r.key_authorization,
                created_at: r.created_at,
                updated_at: r.updated_at,
                expires_at: r.expires_at,
            })
            .collect())
    }

    async fn update_acme_order_status(
        &self,
        order_url: &str,
        status: &str,
        error: Option<String>,
    ) -> Result<(), RepositoryError> {
        use temps_entities::acme_orders;

        acme_orders::Entity::update_many()
            .col_expr(acme_orders::Column::Status, Expr::value(status))
            .col_expr(acme_orders::Column::Error, Expr::value(error.clone()))
            .col_expr(
                acme_orders::Column::UpdatedAt,
                Expr::current_timestamp().into(),
            )
            .filter(acme_orders::Column::OrderUrl.eq(order_url))
            .exec(self.db.as_ref())
            .await?;

        Ok(())
    }

    async fn update_acme_order_authorizations(
        &self,
        order_url: &str,
        expected: Option<&serde_json::Value>,
        authorizations: Option<serde_json::Value>,
    ) -> Result<ConditionalOrderWrite, RepositoryError> {
        use temps_entities::acme_orders;

        let mut update = acme_orders::Entity::update_many()
            .col_expr(
                acme_orders::Column::Authorizations,
                Expr::value(authorizations),
            )
            .col_expr(
                acme_orders::Column::UpdatedAt,
                Expr::current_timestamp().into(),
            )
            .filter(acme_orders::Column::OrderUrl.eq(order_url));
        if let Some(expected) = expected {
            update = update.filter(acme_orders::Column::Authorizations.eq(expected.clone()));
        }
        let updated = update.exec(self.db.as_ref()).await?;
        self.conditional_write_outcome(order_url, updated.rows_affected)
            .await
    }

    async fn delete_acme_order(&self, order_url: &str) -> Result<(), RepositoryError> {
        use temps_entities::acme_orders;

        acme_orders::Entity::delete_many()
            .filter(acme_orders::Column::OrderUrl.eq(order_url))
            .exec(self.db.as_ref())
            .await?;

        Ok(())
    }

    async fn delete_acme_order_if_unchanged(
        &self,
        order_url: &str,
        expected: &serde_json::Value,
    ) -> Result<ConditionalOrderWrite, RepositoryError> {
        use temps_entities::acme_orders;

        let deleted = acme_orders::Entity::delete_many()
            .filter(acme_orders::Column::OrderUrl.eq(order_url))
            .filter(acme_orders::Column::Authorizations.eq(expected.clone()))
            .exec(self.db.as_ref())
            .await?;
        self.conditional_write_outcome(order_url, deleted.rows_affected)
            .await
    }

    async fn save_tls_acme_certificate(
        &self,
        domain: &str,
        cert_pem: &str,
        key_pem: &str,
        expires_at: UtcDateTime,
    ) -> Result<(), RepositoryError> {
        use temps_entities::{domains, tls_acme_certificates};

        // A copy belongs to the live row of its name, by id: a name alone no
        // longer identifies one row once a superseded duplicate shares it.
        let row = domains::find_live(self.db.as_ref(), domain)
            .await?
            .ok_or_else(|| {
                RepositoryError::NotFound(format!(
                    "No domain row named {domain} to keep a certificate copy for"
                ))
            })?;
        tls_acme_certificates::ActiveModel {
            domain_id: Set(Some(row.id)),
            domain: Set(row.domain),
            certificate: Set(cert_pem.to_string()),
            private_key: Set(key_pem.to_string()),
            expires_at: Set(expires_at),
            issued_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await?;
        Ok(())
    }

    async fn find_tls_acme_certificate(
        &self,
        domain: &str,
    ) -> Result<Option<(String, String)>, RepositoryError> {
        use temps_entities::{domains, tls_acme_certificates};

        let Some(row) = domains::find_live(self.db.as_ref(), domain).await? else {
            return Ok(None);
        };
        let result = tls_acme_certificates::Entity::find()
            .filter(tls_acme_certificates::Column::DomainId.eq(row.id))
            .order_by_desc(tls_acme_certificates::Column::IssuedAt)
            .one(self.db.as_ref())
            .await?;

        Ok(result.map(|r| (r.certificate, r.private_key)))
    }

    async fn delete_tls_acme_certificate(&self, domain: &str) -> Result<(), RepositoryError> {
        use temps_entities::{domains, tls_acme_certificates};

        let Some(row) = domains::find_live(self.db.as_ref(), domain).await? else {
            return Ok(());
        };
        tls_acme_certificates::Entity::delete_many()
            .filter(tls_acme_certificates::Column::DomainId.eq(row.id))
            .exec(self.db.as_ref())
            .await?;

        Ok(())
    }
}

#[cfg(test)]
pub mod test_utils {
    use super::*;
    use std::collections::HashMap;
    use tokio::sync::RwLock;

    pub struct MockCertificateRepository {
        certificates: Arc<RwLock<HashMap<String, Certificate>>>,
        challenges: Arc<RwLock<HashMap<String, DnsChallengeData>>>,
        http_challenges: Arc<RwLock<HashMap<String, HttpChallengeData>>>,
        accounts: Arc<RwLock<HashMap<String, AcmeAccount>>>,
    }

    impl Default for MockCertificateRepository {
        fn default() -> Self {
            Self::new()
        }
    }

    impl MockCertificateRepository {
        pub fn new() -> Self {
            Self {
                certificates: Arc::new(RwLock::new(HashMap::new())),
                challenges: Arc::new(RwLock::new(HashMap::new())),
                http_challenges: Arc::new(RwLock::new(HashMap::new())),
                accounts: Arc::new(RwLock::new(HashMap::new())),
            }
        }
    }

    #[async_trait]
    impl CertificateRepository for MockCertificateRepository {
        async fn find_certificate_by_id(
            &self,
            id: i32,
        ) -> Result<Option<Certificate>, RepositoryError> {
            let certs = self.certificates.read().await;
            Ok(certs.values().find(|c| c.id == id).cloned())
        }

        async fn save_certificate(
            &self,
            cert: Certificate,
        ) -> Result<Certificate, RepositoryError> {
            let mut certs = self.certificates.write().await;
            certs.insert(cert.domain.clone(), cert.clone());
            Ok(cert)
        }

        async fn find_certificate(
            &self,
            domain: &str,
        ) -> Result<Option<Certificate>, RepositoryError> {
            let certs = self.certificates.read().await;
            Ok(certs.get(domain).cloned())
        }

        async fn find_certificate_for_sni(
            &self,
            sni: &str,
        ) -> Result<Option<Certificate>, RepositoryError> {
            self.find_certificate(sni).await
        }

        async fn list_certificates(
            &self,
            _filter: CertificateFilter,
        ) -> Result<Vec<Certificate>, RepositoryError> {
            let certs = self.certificates.read().await;
            Ok(certs.values().cloned().collect())
        }

        async fn update_certificate_status(
            &self,
            domain: &str,
            status: CertificateStatus,
        ) -> Result<(), RepositoryError> {
            let mut certs = self.certificates.write().await;
            if let Some(cert) = certs.get_mut(domain) {
                cert.status = status;
                Ok(())
            } else {
                Err(RepositoryError::NotFound(format!(
                    "Domain '{}' not found",
                    domain
                )))
            }
        }

        async fn delete_certificate(&self, domain: &str) -> Result<(), RepositoryError> {
            let mut certs = self.certificates.write().await;
            certs.remove(domain).ok_or_else(|| {
                RepositoryError::NotFound(format!("Domain '{}' not found", domain))
            })?;
            Ok(())
        }

        async fn find_expiring_certificates(
            &self,
            days: i32,
        ) -> Result<Vec<Certificate>, RepositoryError> {
            let certs = self.certificates.read().await;
            Ok(certs
                .values()
                .filter(|c| c.days_until_expiry() <= days as i64)
                .cloned()
                .collect())
        }

        async fn save_dns_challenge(&self, data: DnsChallengeData) -> Result<(), RepositoryError> {
            let mut challenges = self.challenges.write().await;
            challenges.insert(data.domain.clone(), data);
            Ok(())
        }

        async fn find_dns_challenge(
            &self,
            domain: &str,
        ) -> Result<Option<DnsChallengeData>, RepositoryError> {
            let challenges = self.challenges.read().await;
            Ok(challenges.get(domain).cloned())
        }

        async fn delete_dns_challenge(&self, domain: &str) -> Result<(), RepositoryError> {
            let mut challenges = self.challenges.write().await;
            challenges.remove(domain);
            Ok(())
        }

        async fn save_http_challenge(
            &self,
            data: HttpChallengeData,
        ) -> Result<(), RepositoryError> {
            let mut challenges = self.http_challenges.write().await;
            challenges.insert(data.domain.clone(), data);
            Ok(())
        }

        async fn find_http_challenge(
            &self,
            domain: &str,
        ) -> Result<Option<HttpChallengeData>, RepositoryError> {
            let challenges = self.http_challenges.read().await;
            Ok(challenges.get(domain).cloned())
        }

        async fn delete_http_challenge(&self, domain: &str) -> Result<(), RepositoryError> {
            let mut challenges = self.http_challenges.write().await;
            challenges.remove(domain);
            Ok(())
        }

        async fn save_acme_account(&self, account: AcmeAccount) -> Result<(), RepositoryError> {
            let mut accounts = self.accounts.write().await;
            let key = format!("{}:{}", account.email, account.environment);
            accounts.insert(key, account);
            Ok(())
        }

        async fn find_acme_account(
            &self,
            email: &str,
            environment: &str,
        ) -> Result<Option<AcmeAccount>, RepositoryError> {
            let accounts = self.accounts.read().await;
            let key = format!("{}:{}", email, environment);
            Ok(accounts.get(&key).cloned())
        }

        async fn save_acme_order(&self, order: AcmeOrder) -> Result<AcmeOrder, RepositoryError> {
            // For mock, just return the order with an ID if it doesn't have one
            Ok(order)
        }

        async fn find_acme_order_by_domain(
            &self,
            _domain_id: i32,
        ) -> Result<Option<AcmeOrder>, RepositoryError> {
            Ok(None)
        }

        async fn find_acme_order_by_url(
            &self,
            _order_url: &str,
        ) -> Result<Option<AcmeOrder>, RepositoryError> {
            Ok(None)
        }

        async fn list_all_orders(&self) -> Result<Vec<AcmeOrder>, RepositoryError> {
            Ok(vec![])
        }

        async fn list_all_orders_paginated(
            &self,
            _page: u64,
            _page_size: u64,
        ) -> Result<Vec<AcmeOrder>, RepositoryError> {
            Ok(vec![])
        }

        async fn update_acme_order_status(
            &self,
            _order_url: &str,
            _status: &str,
            _error: Option<String>,
        ) -> Result<(), RepositoryError> {
            Ok(())
        }

        async fn update_acme_order_authorizations(
            &self,
            _order_url: &str,
            _expected: Option<&serde_json::Value>,
            _authorizations: Option<serde_json::Value>,
        ) -> Result<ConditionalOrderWrite, RepositoryError> {
            Ok(ConditionalOrderWrite::Applied)
        }

        async fn delete_acme_order(&self, _order_url: &str) -> Result<(), RepositoryError> {
            Ok(())
        }

        async fn delete_acme_order_if_unchanged(
            &self,
            _order_url: &str,
            _expected: &serde_json::Value,
        ) -> Result<ConditionalOrderWrite, RepositoryError> {
            Ok(ConditionalOrderWrite::Applied)
        }

        async fn save_tls_acme_certificate(
            &self,
            _domain: &str,
            _cert_pem: &str,
            _key_pem: &str,
            _expires_at: UtcDateTime,
        ) -> Result<(), RepositoryError> {
            Ok(())
        }

        async fn find_tls_acme_certificate(
            &self,
            _domain: &str,
        ) -> Result<Option<(String, String)>, RepositoryError> {
            Ok(None)
        }

        async fn delete_tls_acme_certificate(&self, _domain: &str) -> Result<(), RepositoryError> {
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[tokio::test]
        async fn test_mock_repository_save_and_find() {
            let repo = MockCertificateRepository::new();

            let cert = Certificate {
                id: 1,
                domain: "test.example.com".to_string(),
                certificate_pem: "cert".to_string(),
                private_key_pem: "key".to_string(),
                expiration_time: chrono::Utc::now() + chrono::Duration::days(90),
                last_renewed: None,
                is_wildcard: false,
                verification_method: "tls-alpn-01".to_string(),
                status: CertificateStatus::Active,
            };

            // Test save
            let saved = repo.save_certificate(cert.clone()).await.unwrap();
            assert_eq!(saved.domain, "test.example.com");

            // Test find
            let found = repo.find_certificate("test.example.com").await.unwrap();
            assert!(found.is_some());
            assert_eq!(found.unwrap().domain, "test.example.com");

            // Test not found
            let not_found = repo.find_certificate("nonexistent.com").await.unwrap();
            assert!(not_found.is_none());
        }

        #[tokio::test]
        async fn test_mock_repository_update_status() {
            let repo = MockCertificateRepository::new();

            let cert = Certificate {
                id: 1,
                domain: "status.example.com".to_string(),
                certificate_pem: "cert".to_string(),
                private_key_pem: "key".to_string(),
                expiration_time: chrono::Utc::now() + chrono::Duration::days(90),
                last_renewed: None,
                is_wildcard: false,
                verification_method: "tls-alpn-01".to_string(),
                status: CertificateStatus::Pending,
            };

            repo.save_certificate(cert).await.unwrap();

            // Update status
            repo.update_certificate_status("status.example.com", CertificateStatus::Active)
                .await
                .unwrap();

            let updated = repo
                .find_certificate("status.example.com")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(updated.status, CertificateStatus::Active);
        }

        #[tokio::test]
        async fn test_mock_repository_dns_challenge() {
            let repo = MockCertificateRepository::new();

            let challenge = DnsChallengeData {
                domain: "dns.example.com".to_string(),
                txt_record_name: "_acme-challenge.dns.example.com".to_string(),
                txt_record_value: "challenge-value".to_string(),
                order_url: Some("https://acme.example.com/order".to_string()),
                created_at: chrono::Utc::now(),
            };

            // Save challenge
            repo.save_dns_challenge(challenge.clone()).await.unwrap();

            // Find challenge
            let found = repo.find_dns_challenge("dns.example.com").await.unwrap();
            assert!(found.is_some());
            assert_eq!(found.unwrap().txt_record_value, "challenge-value");

            // Delete challenge
            repo.delete_dns_challenge("dns.example.com").await.unwrap();
            let deleted = repo.find_dns_challenge("dns.example.com").await.unwrap();
            assert!(deleted.is_none());
        }

        #[tokio::test]
        async fn saving_an_active_certificate_clears_the_previous_failure() {
            use sea_orm::{ActiveModelTrait, Set};
            use temps_entities::domains;

            let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
                Ok(db) => db,
                Err(error)
                    if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
                {
                    println!("Docker not available, skipping test: {error}");
                    return;
                }
                Err(error) => panic!("test database setup failed: {error}"),
            };
            let db = test_db.db.clone();
            let now = chrono::Utc::now();
            domains::ActiveModel {
                domain: Set("renewed.example.com".to_string()),
                status: Set("on_demand_failed".to_string()),
                is_wildcard: Set(false),
                verification_method: Set("http-01".to_string()),
                last_error: Set(Some("connection refused".to_string())),
                last_error_type: Set(Some("challenge_mismatch".to_string())),
                failure_cause: Set(Some("unreachable".to_string())),
                on_demand_backoff_until: Set(Some(now + Duration::hours(4))),
                on_demand_failure_streak: Set(3),
                on_demand_last_failure_at: Set(Some(now)),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .unwrap();
            let encryption_service = Arc::new(
                temps_core::EncryptionService::new(
                    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                )
                .unwrap(),
            );
            let repo = DefaultCertificateRepository::new(db.clone(), encryption_service);

            repo.save_certificate(Certificate {
                id: 0,
                domain: "renewed.example.com".to_string(),
                certificate_pem: "cert".to_string(),
                private_key_pem: "key".to_string(),
                expiration_time: now + Duration::days(90),
                last_renewed: Some(now),
                is_wildcard: false,
                verification_method: "http-01".to_string(),
                status: CertificateStatus::Active,
            })
            .await
            .unwrap();

            let row = domains::Entity::find()
                .filter(domains::Column::Domain.eq("renewed.example.com"))
                .one(db.as_ref())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.status, "active");
            assert_eq!(row.last_error, None);
            assert_eq!(row.failure_cause, None);
            assert_eq!(row.on_demand_backoff_until, None);
            assert_eq!(row.on_demand_failure_streak, 0);
            assert_eq!(row.on_demand_last_failure_at, None);
        }

        /// Saving a DNS cleanup receipt updates the order in place, keeps the
        /// stored status, never overwrites a receipt saved since the writer
        /// read it, and never brings back an order cancelled meanwhile.
        #[tokio::test]
        async fn updating_order_authorizations_never_recreates_a_deleted_order() {
            use sea_orm::{ActiveModelTrait, Set};
            use temps_entities::domains;

            let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
                Ok(db) => db,
                Err(error)
                    if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
                {
                    println!("Docker not available, skipping test: {error}");
                    return;
                }
                Err(error) => panic!("test database setup failed: {error}"),
            };
            let db = test_db.db.clone();
            let domain = domains::ActiveModel {
                domain: Set("receipt.example.com".to_string()),
                status: Set("pending_dns".to_string()),
                is_wildcard: Set(false),
                verification_method: Set("dns-01".to_string()),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .unwrap();
            let encryption_service = Arc::new(
                temps_core::EncryptionService::new(
                    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                )
                .unwrap(),
            );
            let repo = DefaultCertificateRepository::new(db.clone(), encryption_service);
            let now = Utc::now();
            let order_url = "https://acme.example.com/order/receipt";
            repo.save_acme_order(AcmeOrder {
                id: 0,
                order_url: order_url.to_string(),
                domain_id: domain.id,
                email: "acme@example.com".to_string(),
                status: "pending".to_string(),
                identifiers: serde_json::json!([]),
                authorizations: Some(serde_json::json!({"challenge_type": "dns-01"})),
                finalize_url: None,
                certificate_url: None,
                error: None,
                error_type: None,
                token: Some("order-token".to_string()),
                key_authorization: None,
                created_at: now,
                updated_at: now,
                expires_at: None,
            })
            .await
            .unwrap();

            let started_from = serde_json::json!({"challenge_type": "dns-01"});
            let receipt = serde_json::json!({"challenge_type": "dns-01", "receipt": true});
            // Issued meanwhile: a receipt saved from an older copy of the
            // order must not bring back its stale status.
            repo.update_acme_order_status(order_url, "valid", None)
                .await
                .unwrap();
            assert_eq!(
                repo.update_acme_order_authorizations(
                    order_url,
                    Some(&started_from),
                    Some(receipt.clone())
                )
                .await
                .unwrap(),
                ConditionalOrderWrite::Applied
            );
            let stored = repo
                .find_acme_order_by_url(order_url)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(stored.authorizations, Some(receipt.clone()));
            assert_eq!(stored.status, "valid");
            assert_eq!(stored.token.as_deref(), Some("order-token"));

            // A writer still holding the receipt it started from loses to
            // the one saved since: nothing is overwritten or deleted.
            let stale = serde_json::json!({"challenge_type": "dns-01", "stale": true});
            assert_eq!(
                repo.update_acme_order_authorizations(order_url, Some(&started_from), Some(stale))
                    .await
                    .unwrap(),
                ConditionalOrderWrite::Changed
            );
            assert_eq!(
                repo.delete_acme_order_if_unchanged(order_url, &started_from)
                    .await
                    .unwrap(),
                ConditionalOrderWrite::Changed
            );
            let stored = repo
                .find_acme_order_by_url(order_url)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(stored.authorizations, Some(receipt.clone()));

            // Cancelled meanwhile: the update reports it and creates nothing.
            assert_eq!(
                repo.delete_acme_order_if_unchanged(order_url, &receipt)
                    .await
                    .unwrap(),
                ConditionalOrderWrite::Applied
            );
            assert_eq!(
                repo.update_acme_order_authorizations(order_url, None, Some(receipt))
                    .await
                    .unwrap(),
                ConditionalOrderWrite::Missing
            );
            assert!(repo
                .find_acme_order_by_url(order_url)
                .await
                .unwrap()
                .is_none());
        }

        /// #2407: the apex is served from the wildcard certificate that lists
        /// it, never from one that omits it, and an exact row still wins.
        #[tokio::test]
        async fn test_find_certificate_for_sni_serves_a_listed_base_name() {
            use temps_test_utils::TestDatabase;

            let test_db = match TestDatabase::with_migrations().await {
                Ok(test_db) => test_db,
                Err(error) => {
                    eprintln!("SKIPPED: no test database: {error}");
                    return;
                }
            };
            let encryption_service = Arc::new(
                temps_core::EncryptionService::new(
                    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                )
                .unwrap(),
            );
            let repo = DefaultCertificateRepository::new(test_db.db.clone(), encryption_service);
            let certificate = |domain: &str, names: &[&str]| {
                let issued = rcgen::generate_simple_self_signed(
                    names.iter().map(ToString::to_string).collect::<Vec<_>>(),
                )
                .unwrap();
                Certificate {
                    id: 0,
                    domain: domain.to_string(),
                    certificate_pem: issued.cert.pem(),
                    private_key_pem: issued.signing_key.serialize_pem(),
                    expiration_time: Utc::now() + Duration::days(60),
                    last_renewed: None,
                    is_wildcard: domain.starts_with("*."),
                    verification_method: "dns-01".to_string(),
                    status: CertificateStatus::Active,
                }
            };
            repo.save_certificate(certificate(
                "*.example.com",
                &["*.example.com", "example.com"],
            ))
            .await
            .unwrap();
            repo.save_certificate(certificate("*.example.net", &["*.example.net"]))
                .await
                .unwrap();

            let apex = repo.find_certificate_for_sni("example.com").await.unwrap();
            assert_eq!(
                apex.map(|cert| cert.domain).as_deref(),
                Some("*.example.com")
            );
            let under = repo
                .find_certificate_for_sni("web.example.com")
                .await
                .unwrap();
            assert_eq!(
                under.map(|cert| cert.domain).as_deref(),
                Some("*.example.com")
            );
            assert!(repo
                .find_certificate_for_sni("example.net")
                .await
                .unwrap()
                .is_none());
            assert!(repo
                .find_certificate_for_sni("example.org")
                .await
                .unwrap()
                .is_none());

            repo.save_certificate(certificate("example.com", &["example.com"]))
                .await
                .unwrap();
            let exact = repo.find_certificate_for_sni("example.com").await.unwrap();
            assert_eq!(
                exact.map(|cert| cert.domain).as_deref(),
                Some("example.com")
            );
        }

        #[tokio::test]
        async fn test_list_all_orders_with_database() {
            use chrono::Utc;
            use sea_orm::{ActiveModelTrait, Set};
            use temps_entities::{acme_orders, domains};
            use temps_test_utils::TestDatabase;

            // Setup test database
            let test_db = TestDatabase::with_migrations().await.unwrap();
            let db = test_db.db.clone();

            // Create encryption service for repository
            let encryption_key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
            let encryption_service =
                Arc::new(temps_core::EncryptionService::new(encryption_key).unwrap());

            let repo = DefaultCertificateRepository::new(db.clone(), encryption_service);

            // Create test domains first (required for foreign key)
            let now = Utc::now();
            let domain1 = domains::ActiveModel {
                domain: Set("test1.example.com".to_string()),
                status: Set("pending".to_string()),
                is_wildcard: Set(false),
                verification_method: Set("http-01".to_string()),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            };
            domain1.insert(db.as_ref()).await.unwrap();

            let domain2 = domains::ActiveModel {
                domain: Set("test2.example.com".to_string()),
                status: Set("valid".to_string()),
                is_wildcard: Set(false),
                verification_method: Set("http-01".to_string()),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            };
            domain2.insert(db.as_ref()).await.unwrap();

            // Insert test ACME orders
            let order1 = acme_orders::ActiveModel {
                order_url: Set("https://acme.example.com/order/1".to_string()),
                domain_id: Set(1),
                email: Set("test@example.com".to_string()),
                status: Set("pending".to_string()),
                identifiers: Set(serde_json::json!({"type": "dns", "value": "test1.example.com"})),
                authorizations: Set(None),
                finalize_url: Set(None),
                certificate_url: Set(None),
                error: Set(None),
                error_type: Set(None),
                token: Set(None),
                key_authorization: Set(None),
                expires_at: Set(None),
                ..Default::default()
            };

            let order2 = acme_orders::ActiveModel {
                order_url: Set("https://acme.example.com/order/2".to_string()),
                domain_id: Set(2),
                email: Set("test@example.com".to_string()),
                status: Set("valid".to_string()),
                identifiers: Set(serde_json::json!({"type": "dns", "value": "test2.example.com"})),
                authorizations: Set(None),
                finalize_url: Set(None),
                certificate_url: Set(None),
                error: Set(None),
                error_type: Set(None),
                token: Set(None),
                key_authorization: Set(None),
                expires_at: Set(None),
                ..Default::default()
            };

            order1.insert(db.as_ref()).await.unwrap();
            order2.insert(db.as_ref()).await.unwrap();

            // Test list_all_orders
            let orders = repo.list_all_orders().await.unwrap();

            assert_eq!(orders.len(), 2, "Should return 2 orders");
            assert_eq!(orders[0].order_url, "https://acme.example.com/order/2");
            assert_eq!(orders[0].status, "valid");
            assert_eq!(orders[1].order_url, "https://acme.example.com/order/1");
            assert_eq!(orders[1].status, "pending");
        }
    }
}

/// One live row per name: what the repository reads and writes once a name
/// may also have superseded duplicates.
#[cfg(test)]
mod live_row_tests {
    use super::*;
    use temps_entities::domains;

    const KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    async fn setup() -> Option<(
        temps_test_utils::TestDatabase,
        Arc<EncryptionService>,
        DefaultCertificateRepository,
    )> {
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping test: {error}");
                return None;
            }
            Err(error) => panic!("test database setup failed: {error}"),
        };
        let encryption = Arc::new(EncryptionService::new(KEY).unwrap());
        let repo = DefaultCertificateRepository::new(test_db.db.clone(), encryption.clone());
        Some((test_db, encryption, repo))
    }

    /// A row holding a certificate that expires in `days`, superseded when
    /// `superseded`.
    async fn row(
        db: &DatabaseConnection,
        encryption: &EncryptionService,
        name: &str,
        days: i64,
        superseded: bool,
    ) -> domains::Model {
        domains::ActiveModel {
            domain: Set(name.to_string()),
            status: Set("active".to_string()),
            is_wildcard: Set(false),
            verification_method: Set("http-01".to_string()),
            certificate: Set(Some(format!("pem-{name}-{superseded}"))),
            private_key: Set(Some(encryption.encrypt_string("key").unwrap())),
            expiration_time: Set(Some(Utc::now() + Duration::days(days))),
            superseded_at: Set(superseded.then(Utc::now)),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap()
    }

    fn certificate(name: &str) -> Certificate {
        Certificate {
            id: 0,
            domain: name.to_string(),
            certificate_pem: "imported-pem".to_string(),
            private_key_pem: "imported-key".to_string(),
            expiration_time: Utc::now() + Duration::days(90),
            last_renewed: Some(Utc::now()),
            is_wildcard: false,
            verification_method: "manual".to_string(),
            status: CertificateStatus::Active,
        }
    }

    /// The renewal scheduler renews the certificate the proxy and the
    /// ingress workers serve, the live row; a superseded duplicate that
    /// expires as soon is never renewed.
    #[tokio::test]
    async fn renewal_pages_only_the_live_row_of_a_name() {
        let Some((test_db, encryption, repo)) = setup().await else {
            return;
        };
        let db = test_db.db.as_ref();
        let duplicate = row(db, &encryption, "served.example.com", 5, true).await;
        let live = row(db, &encryption, "served.example.com", 5, false).await;

        let page = repo.expiring_certificate_page(30, 0).await.unwrap();
        let ids: Vec<i32> = page.iter().map(|cert| cert.id).collect();
        assert_eq!(
            ids,
            vec![live.id],
            "duplicate {} is not renewed",
            duplicate.id
        );
        let all = repo.find_expiring_certificates(30).await.unwrap();
        assert_eq!(all.iter().map(|c| c.id).collect::<Vec<_>>(), vec![live.id]);
    }

    /// An import stores its certificate on the live row of the name, in any
    /// spelling, and never on a superseded duplicate.
    #[tokio::test]
    async fn an_import_updates_the_live_row_and_leaves_duplicates_alone() {
        let Some((test_db, encryption, repo)) = setup().await else {
            return;
        };
        let db = test_db.db.as_ref();
        let duplicate = row(db, &encryption, "import.example.com", 40, true).await;
        let live = row(db, &encryption, "import.example.com", 40, false).await;

        let saved = repo
            .save_certificate(certificate("Import.Example.COM."))
            .await
            .unwrap();

        assert_eq!(saved.id, live.id);
        let stored = domains::Entity::find_by_id(live.id)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.certificate.as_deref(), Some("imported-pem"));
        let untouched = domains::Entity::find_by_id(duplicate.id)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(untouched, duplicate);
    }

    /// An import that races the deletion of the name's live row stores a new
    /// live row: it neither fails nor writes onto the superseded duplicate.
    #[tokio::test]
    async fn an_import_after_its_row_was_deleted_creates_one_live_row() {
        let Some((test_db, encryption, repo)) = setup().await else {
            return;
        };
        let db = test_db.db.as_ref();
        let duplicate = row(db, &encryption, "race.example.com", 40, true).await;
        let live = row(db, &encryption, "race.example.com", 40, false).await;
        domains::Entity::delete_by_id(live.id)
            .exec(db)
            .await
            .unwrap();

        let saved = repo
            .save_certificate(certificate("race.example.com"))
            .await
            .unwrap();
        let again = repo
            .save_certificate(certificate("RACE.example.com"))
            .await
            .unwrap();

        assert_ne!(saved.id, duplicate.id);
        assert_eq!(again.id, saved.id, "a second import updates the same row");
        let live_rows = domains::Entity::find()
            .filter(domains::live_named(["race.example.com"]))
            .count(db)
            .await
            .unwrap();
        assert_eq!(live_rows, 1);
        let untouched = domains::Entity::find_by_id(duplicate.id)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(untouched, duplicate);
    }

    /// Names beyond ASCII are refused: PostgreSQL's `lower()` and the
    /// runtime's lowercasing disagree on them.
    #[tokio::test]
    async fn an_import_of_a_non_ascii_name_is_refused() {
        let Some((test_db, _encryption, repo)) = setup().await else {
            return;
        };
        let error = repo
            .save_certificate(certificate("BÜCHER.example.com"))
            .await
            .expect_err("non-ASCII names are refused");
        assert!(error.to_string().contains("BÜCHER.example.com"), "{error}");
        let rows = domains::Entity::find()
            .count(test_db.db.as_ref())
            .await
            .unwrap();
        assert_eq!(rows, 0);
    }

    /// A lookup in any ASCII spelling finds the live row PostgreSQL's
    /// `lower()` indexes: the two lowercasings agree on ASCII.
    #[tokio::test]
    async fn lookups_in_any_ascii_spelling_find_the_live_row() {
        let Some((test_db, encryption, repo)) = setup().await else {
            return;
        };
        let db = test_db.db.as_ref();
        let live = row(db, &encryption, "case.example.com", 40, false).await;
        for spelling in [
            "CASE.EXAMPLE.COM",
            " Case.Example.Com. ",
            "case.example.com",
        ] {
            let found = domains::find_live(db, spelling).await.unwrap();
            assert_eq!(found.map(|r| r.id), Some(live.id), "{spelling:?}");
            let cert = repo.find_certificate(spelling).await.unwrap();
            assert_eq!(cert.map(|c| c.id), Some(live.id), "{spelling:?}");
        }
        assert!(domains::find_live(db, "cäse.example.com")
            .await
            .unwrap()
            .is_none());
    }
}
