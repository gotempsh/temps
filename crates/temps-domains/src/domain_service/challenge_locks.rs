// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One challenge request at a time per domain.
//!
//! A request replaces the domain's ACME order and then publishes the new
//! order's HTTP-01 token on the domain row, in separate writes. Two requests
//! for one domain (a double click, provisioning while a renewal runs) could
//! interleave so that the newest order is one request's and the published
//! token the other's: the proxy then answers the CA with a token that order
//! never issued. Requests for the same domain take turns; others do not wait.
//!
//! In-process: the control plane writes orders from one process. Entries
//! live only while a request holds or awaits them, so the map stays as small
//! as the number of domains with a request in flight.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};

#[derive(Default)]
pub(super) struct ChallengeLocks(Mutex<HashMap<i32, Weak<tokio::sync::Mutex<()>>>>);

impl ChallengeLocks {
    /// The lock of the domain with id `domain_id`, shared by every request
    /// for it that is in flight.
    pub(super) fn for_domain(&self, domain_id: i32) -> Arc<tokio::sync::Mutex<()>> {
        // Nothing here can leave the map half-written, so a poisoned lock
        // is still usable.
        let mut locks = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(&domain_id).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        locks.insert(domain_id, Arc::downgrade(&lock));
        lock
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use temps_core::UtcDateTime;
    use temps_entities::domains;

    use super::ChallengeLocks;
    use crate::tls::models::*;
    use crate::tls::repository::ConditionalOrderWrite;
    use crate::tls::{
        CertificateProvider, CertificateRepository, DefaultCertificateRepository, ProviderError,
        RepositoryError,
    };
    use crate::DomainService;

    #[test]
    fn requests_for_one_domain_share_a_lock_and_others_do_not() {
        let locks = ChallengeLocks::default();
        let first = locks.for_domain(1);
        assert!(Arc::ptr_eq(&first, &locks.for_domain(1)));
        assert!(!Arc::ptr_eq(&first, &locks.for_domain(2)));
        drop(first);
        // Unused locks are dropped from the map.
        let _ = locks.for_domain(3);
        assert!(locks.0.lock().unwrap().len() <= 1);
    }

    /// Every order gets a token of its own.
    struct NumberedOrders(AtomicUsize);

    #[async_trait]
    impl CertificateProvider for NumberedOrders {
        async fn provision(
            &self,
            domain: &str,
            _challenge: ChallengeType,
            _email: &str,
        ) -> Result<ProvisioningResult, ProviderError> {
            let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(ProvisioningResult::Challenge(ChallengeData {
                challenge_type: ChallengeType::Http01,
                domain: domain.to_string(),
                token: format!("token-{n}"),
                key_authorization: format!("token-{n}.thumbprint"),
                validation_url: Some(format!("https://acme.test/challenge/{n}")),
                dns_txt_records: vec![],
                order_url: Some(format!("https://acme.test/order/{n}")),
            }))
        }

        async fn complete_challenge(
            &self,
            _domain: &str,
            _challenge_data: &ChallengeData,
            _email: &str,
        ) -> Result<Certificate, ProviderError> {
            Err(ProviderError::Acme("not used".to_string()))
        }

        fn supported_challenges(&self) -> Vec<ChallengeType> {
            vec![ChallengeType::Http01]
        }

        async fn validate_prerequisites(
            &self,
            _domain: &str,
            _email: &str,
        ) -> Result<ValidationResult, ProviderError> {
            Ok(ValidationResult {
                is_valid: true,
                errors: vec![],
                warnings: vec![],
            })
        }

        async fn cancel_order(&self, _domain: &str) -> Result<(), ProviderError> {
            Ok(())
        }
    }

    /// The real repository, holding the first request between saving its
    /// order and publishing its token long enough for a second to run.
    struct SlowFirstOrder {
        inner: Arc<dyn CertificateRepository>,
        paused: AtomicBool,
    }

    #[async_trait]
    impl CertificateRepository for SlowFirstOrder {
        async fn save_acme_order(&self, order: AcmeOrder) -> Result<AcmeOrder, RepositoryError> {
            self.inner.save_acme_order(order).await
        }
        async fn save_acme_order_on(
            &self,
            conn: &sea_orm::DatabaseTransaction,
            order: AcmeOrder,
        ) -> Result<AcmeOrder, RepositoryError> {
            let saved = self.inner.save_acme_order_on(conn, order).await?;
            if !self.paused.swap(true, Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
            Ok(saved)
        }
        async fn save_certificate(
            &self,
            cert: Certificate,
        ) -> Result<Certificate, RepositoryError> {
            self.inner.save_certificate(cert).await
        }
        async fn save_certificate_owned(
            &self,
            conn: &sea_orm::DatabaseTransaction,
            cert: Certificate,
            owned: Option<i32>,
        ) -> Result<Certificate, RepositoryError> {
            self.inner.save_certificate_owned(conn, cert, owned).await
        }
        async fn find_certificate_by_id(
            &self,
            id: i32,
        ) -> Result<Option<Certificate>, RepositoryError> {
            self.inner.find_certificate_by_id(id).await
        }
        async fn find_certificate(
            &self,
            domain: &str,
        ) -> Result<Option<Certificate>, RepositoryError> {
            self.inner.find_certificate(domain).await
        }
        async fn find_certificate_for_sni(
            &self,
            sni: &str,
        ) -> Result<Option<Certificate>, RepositoryError> {
            self.inner.find_certificate_for_sni(sni).await
        }
        async fn list_certificates(
            &self,
            filter: CertificateFilter,
        ) -> Result<Vec<Certificate>, RepositoryError> {
            self.inner.list_certificates(filter).await
        }
        async fn update_certificate_status(
            &self,
            domain: &str,
            status: CertificateStatus,
        ) -> Result<(), RepositoryError> {
            self.inner.update_certificate_status(domain, status).await
        }
        async fn delete_certificate(&self, domain: &str) -> Result<(), RepositoryError> {
            self.inner.delete_certificate(domain).await
        }
        async fn find_expiring_certificates(
            &self,
            days: i32,
        ) -> Result<Vec<Certificate>, RepositoryError> {
            self.inner.find_expiring_certificates(days).await
        }
        async fn save_dns_challenge(&self, data: DnsChallengeData) -> Result<(), RepositoryError> {
            self.inner.save_dns_challenge(data).await
        }
        async fn find_dns_challenge(
            &self,
            domain: &str,
        ) -> Result<Option<DnsChallengeData>, RepositoryError> {
            self.inner.find_dns_challenge(domain).await
        }
        async fn delete_dns_challenge(&self, domain: &str) -> Result<(), RepositoryError> {
            self.inner.delete_dns_challenge(domain).await
        }
        async fn save_http_challenge(
            &self,
            data: HttpChallengeData,
        ) -> Result<(), RepositoryError> {
            self.inner.save_http_challenge(data).await
        }
        async fn find_http_challenge(
            &self,
            domain: &str,
        ) -> Result<Option<HttpChallengeData>, RepositoryError> {
            self.inner.find_http_challenge(domain).await
        }
        async fn delete_http_challenge(&self, domain: &str) -> Result<(), RepositoryError> {
            self.inner.delete_http_challenge(domain).await
        }
        async fn save_acme_account(&self, account: AcmeAccount) -> Result<(), RepositoryError> {
            self.inner.save_acme_account(account).await
        }
        async fn find_acme_account(
            &self,
            email: &str,
            environment: &str,
        ) -> Result<Option<AcmeAccount>, RepositoryError> {
            self.inner.find_acme_account(email, environment).await
        }
        async fn find_acme_order_by_domain(
            &self,
            domain_id: i32,
        ) -> Result<Option<AcmeOrder>, RepositoryError> {
            self.inner.find_acme_order_by_domain(domain_id).await
        }
        async fn find_acme_order_by_url(
            &self,
            order_url: &str,
        ) -> Result<Option<AcmeOrder>, RepositoryError> {
            self.inner.find_acme_order_by_url(order_url).await
        }
        async fn list_all_orders(&self) -> Result<Vec<AcmeOrder>, RepositoryError> {
            self.inner.list_all_orders().await
        }
        async fn list_all_orders_paginated(
            &self,
            page: u64,
            page_size: u64,
        ) -> Result<Vec<AcmeOrder>, RepositoryError> {
            self.inner.list_all_orders_paginated(page, page_size).await
        }
        async fn update_acme_order_status(
            &self,
            order_url: &str,
            status: &str,
            error: Option<String>,
        ) -> Result<(), RepositoryError> {
            self.inner
                .update_acme_order_status(order_url, status, error)
                .await
        }
        async fn update_acme_order_authorizations(
            &self,
            order_url: &str,
            expected: Option<&serde_json::Value>,
            authorizations: Option<serde_json::Value>,
        ) -> Result<ConditionalOrderWrite, RepositoryError> {
            self.inner
                .update_acme_order_authorizations(order_url, expected, authorizations)
                .await
        }
        async fn delete_acme_order(&self, order_url: &str) -> Result<(), RepositoryError> {
            self.inner.delete_acme_order(order_url).await
        }
        async fn delete_acme_order_if_unchanged(
            &self,
            order_url: &str,
            expected: &serde_json::Value,
        ) -> Result<ConditionalOrderWrite, RepositoryError> {
            self.inner
                .delete_acme_order_if_unchanged(order_url, expected)
                .await
        }
        async fn save_tls_acme_certificate(
            &self,
            domain: &str,
            cert_pem: &str,
            key_pem: &str,
            expires_at: UtcDateTime,
        ) -> Result<(), RepositoryError> {
            self.inner
                .save_tls_acme_certificate(domain, cert_pem, key_pem, expires_at)
                .await
        }
        async fn find_tls_acme_certificate(
            &self,
            domain: &str,
        ) -> Result<Option<(String, String)>, RepositoryError> {
            self.inner.find_tls_acme_certificate(domain).await
        }
        async fn delete_tls_acme_certificate(&self, domain: &str) -> Result<(), RepositoryError> {
            self.inner.delete_tls_acme_certificate(domain).await
        }
    }

    /// Two requests for one domain leave the token of the order that stays,
    /// so the proxy answers the CA with what that order expects.
    #[tokio::test]
    async fn concurrent_requests_publish_the_token_of_the_order_that_stays() {
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping challenge lock test: {e}");
                return;
            }
        };
        let encryption = Arc::new(temps_core::EncryptionService::new_from_password("test"));
        let repository: Arc<dyn CertificateRepository> = Arc::new(SlowFirstOrder {
            inner: Arc::new(DefaultCertificateRepository::new(
                test_db.db.clone(),
                encryption.clone(),
            )),
            paused: AtomicBool::new(false),
        });
        let service = DomainService::new(
            test_db.db.clone(),
            Arc::new(NumberedOrders(AtomicUsize::new(0))),
            repository.clone(),
            encryption,
        );
        let domain = service
            .create_domain("app.example.com", "http-01")
            .await
            .expect("create domain");

        let first = service.request_challenge("app.example.com", "ops@example.com");
        let second = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            service
                .request_challenge("app.example.com", "ops@example.com")
                .await
        };
        let (first, second) = tokio::join!(first, second);
        first.expect("first request");
        second.expect("second request");

        let order = repository
            .find_acme_order_by_domain(domain.id)
            .await
            .expect("read the order")
            .expect("an order");
        let row = domains::Entity::find()
            .filter(domains::Column::Id.eq(domain.id))
            .one(test_db.db.as_ref())
            .await
            .expect("read the domain")
            .expect("the domain");
        assert_eq!(row.http_challenge_token, order.token, "{}", order.order_url);
    }
}
