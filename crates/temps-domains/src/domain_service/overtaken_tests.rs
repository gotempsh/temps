// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Someone else acts on a domain (cancels or replaces its order, imports a
//! certificate, deletes and recreates it, records DNS records) while the
//! certificate authority, a DNS provider or a lookup is being waited for.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use futures_util::future::BoxFuture;
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DatabaseConnection, EntityTrait, Set, TransactionTrait,
};
use temps_dns::errors::DnsError;
use temps_entities::{dns_providers, domains};

use super::versions::ChallengeRequest;
use super::*;
use crate::tls::models::{AcmeOrder, DNS_CLEANUP_PLAN_KEY};
use crate::tls::repository::DefaultCertificateRepository;
use crate::tls::{Certificate, CertificateStatus, ProviderError};

const OPS: &str = "ops@example.com";

/// What someone else does, once, while a step is being waited for.
#[derive(Default)]
struct Meanwhile(Mutex<Option<BoxFuture<'static, ()>>>);

impl Meanwhile {
    fn set(&self, event: impl std::future::Future<Output = ()> + Send + 'static) {
        *self.0.lock().unwrap() = Some(Box::pin(event));
    }

    async fn happens(&self) {
        let event = self.0.lock().unwrap().take();
        if let Some(event) = event {
            event.await;
        }
    }
}

/// A certificate authority that numbers its orders.
#[derive(Default)]
struct Ca {
    orders: AtomicUsize,
    finalized: AtomicUsize,
    issues_outright: AtomicBool,
    fails: AtomicBool,
    while_ordering: Meanwhile,
    while_finalizing: Meanwhile,
}

fn issued(domain: &str, pem: &str, days: i64, method: &str) -> Certificate {
    Certificate {
        id: 0,
        domain: domain.to_string(),
        certificate_pem: pem.to_string(),
        private_key_pem: format!("{pem} key"),
        expiration_time: Utc::now() + chrono::Duration::days(days),
        last_renewed: Some(Utc::now()),
        is_wildcard: false,
        verification_method: method.to_string(),
        status: CertificateStatus::Active,
    }
}

#[async_trait]
impl CertificateProvider for Ca {
    async fn provision(
        &self,
        domain: &str,
        challenge: ChallengeType,
        _email: &str,
    ) -> Result<ProvisioningResult, ProviderError> {
        let n = self.orders.fetch_add(1, Ordering::SeqCst) + 1;
        self.while_ordering.happens().await;
        if self.issues_outright.load(Ordering::SeqCst) {
            let certificate = issued(domain, "outright certificate", 90, "dns-01");
            return Ok(ProvisioningResult::Certificate(certificate));
        }
        Ok(ProvisioningResult::Challenge(
            crate::tls::models::ChallengeData {
                challenge_type: challenge,
                domain: domain.to_string(),
                token: format!("token-{n}"),
                key_authorization: format!("token-{n}.thumbprint"),
                validation_url: Some(format!("https://acme.example.test/chall/{n}")),
                dns_txt_records: vec![crate::tls::models::DnsTxtRecord {
                    name: format!("_acme-challenge.{domain}"),
                    value: format!("value-{n}"),
                    validation_url: format!("https://acme.example.test/chall/{n}"),
                }],
                order_url: Some(format!("https://acme.example.test/order/{n}")),
            },
        ))
    }

    async fn complete_challenge(
        &self,
        domain: &str,
        _challenge: &crate::tls::models::ChallengeData,
        _email: &str,
    ) -> Result<Certificate, ProviderError> {
        self.finalized.fetch_add(1, Ordering::SeqCst);
        self.while_finalizing.happens().await;
        if self.fails.load(Ordering::SeqCst) {
            return Err(ProviderError::Network("connection reset".to_string()));
        }
        Ok(issued(domain, "issued certificate", 90, "http-01"))
    }

    fn supported_challenges(&self) -> Vec<ChallengeType> {
        vec![ChallengeType::Http01, ChallengeType::Dns01]
    }

    async fn validate_prerequisites(
        &self,
        _domain: &str,
        _email: &str,
    ) -> Result<crate::tls::models::ValidationResult, ProviderError> {
        Ok(crate::tls::models::ValidationResult {
            is_valid: true,
            errors: vec![],
            warnings: vec![],
        })
    }

    async fn cancel_order(&self, _domain: &str) -> Result<(), ProviderError> {
        Ok(())
    }
}

struct Fixture {
    service: Arc<DomainService>,
    repository: Arc<DefaultCertificateRepository>,
    ca: Arc<Ca>,
    db: Arc<DatabaseConnection>,
    _test_db: temps_test_utils::TestDatabase,
}

impl Fixture {
    async fn new() -> Option<Self> {
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Database not available, skipping: {e}");
                return None;
            }
        };
        let db = test_db.db.clone();
        let encryption = Arc::new(temps_core::EncryptionService::new_from_password("test"));
        let repository = Arc::new(DefaultCertificateRepository::new(
            db.clone(),
            encryption.clone(),
        ));
        let ca = Arc::new(Ca::default());
        let service = DomainService::new(db.clone(), ca.clone(), repository.clone(), encryption);
        Some(Self {
            service: Arc::new(service),
            repository,
            ca,
            db,
            _test_db: test_db,
        })
    }

    async fn order(&self, domain_id: i32) -> Option<AcmeOrder> {
        self.repository
            .find_acme_order_by_domain(domain_id)
            .await
            .expect("read the order")
    }

    async fn row(&self, domain_id: i32) -> Option<domains::Model> {
        domains::Entity::find_by_id(domain_id)
            .one(self.db.as_ref())
            .await
            .expect("read the domain")
    }

    /// Records the DNS records published for the domain's order, as its DNS
    /// setup does.
    fn setup_records(&self, domain_id: i32) -> impl std::future::Future<Output = ()> + 'static {
        let repository = self.repository.clone();
        async move {
            let order = repository
                .find_acme_order_by_domain(domain_id)
                .await
                .expect("read the order")
                .expect("an order");
            let mut authorizations = order.authorizations.expect("authorizations");
            authorizations[DNS_CLEANUP_PLAN_KEY] = receipt();
            repository
                .update_acme_order_authorizations(&order.order_url, None, Some(authorizations))
                .await
                .expect("save the receipt");
        }
    }

    /// Another certificate is imported for `name`.
    fn import(&self, name: &str) -> impl std::future::Future<Output = ()> + 'static {
        let repository = self.repository.clone();
        let certificate = issued(name, "imported certificate", 300, "manual");
        async move {
            repository
                .save_certificate(certificate)
                .await
                .expect("import");
        }
    }

    /// Row `domain_id` is deleted, and `name` added again.
    fn recreate(
        &self,
        domain_id: i32,
        name: &str,
    ) -> impl std::future::Future<Output = ()> + 'static {
        let service = self.service.clone();
        let name = name.to_string();
        async move {
            service
                .delete_domain_by_id(domain_id)
                .await
                .expect("delete the domain");
            service
                .create_domain(&name, "http-01")
                .await
                .expect("add it again");
        }
    }

    async fn live(&self, name: &str) -> domains::Model {
        domains::find_live(self.db.as_ref(), name)
            .await
            .expect("read the domain")
            .expect("a live domain")
    }
}

fn receipt() -> serde_json::Value {
    serde_json::json!({
        "provider_id": 3,
        "zone": "example.com",
        "records": [{
            "name": "_acme-challenge.app",
            "value": "value-1",
            "record_id": "rec-1",
        }],
    })
}

/// Its DNS setup records what it published for an order while the CA is asked
/// for the one that replaces it. The replacement lists those records too, so
/// its cleanup removes them; when the CA issues outright instead, the order
/// they were published for stays to be cleaned up.
#[tokio::test]
async fn records_published_while_the_replacement_is_ordered_are_not_forgotten() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    for outright in [false, true] {
        let name = format!("receipt-{outright}.example.com");
        let id = fixture
            .service
            .create_domain(&name, "dns-01")
            .await
            .expect("domain")
            .id;
        let request = || fixture.service.request_challenge_for_id(id, OPS);
        request().await.expect("the first order");
        let first = fixture.order(id).await.expect("the first order");

        fixture.ca.issues_outright.store(outright, Ordering::SeqCst);
        fixture.ca.while_ordering.set(fixture.setup_records(id));
        request().await.expect("the request that replaces it");

        let now = fixture.order(id).await.expect("an order lists the records");
        assert_eq!(cleanup_receipt_of(&now), Some(receipt()), "{outright}");
        assert_eq!(now.order_url == first.order_url, outright);
        assert_eq!(now.status, if outright { "valid" } else { "pending" });
        let earlier = fixture.repository.find_acme_order_by_url(&first.order_url);
        assert_eq!(earlier.await.expect("look it up").is_some(), outright);
    }
}

/// The records of an order published while the CA was finalizing it are
/// listed until they are removed, too.
#[tokio::test]
async fn records_published_while_an_order_is_finalized_are_not_forgotten() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let id = fixture
        .service
        .create_domain("late.example.com", "dns-01")
        .await
        .expect("domain")
        .id;
    let service = &fixture.service;
    service
        .request_challenge_for_id(id, OPS)
        .await
        .expect("order");
    fixture.ca.while_finalizing.set(fixture.setup_records(id));

    let stored = service
        .complete_challenge_for_id(id, OPS)
        .await
        .expect("issued");

    assert_eq!(stored.certificate.as_deref(), Some("issued certificate"));
    let kept = fixture.order(id).await.expect("the order is kept");
    assert_eq!(kept.status, "valid");
    assert_eq!(cleanup_receipt_of(&kept), Some(receipt()));
}

/// The renewed certificate and the end of its order are stored together. When
/// the order cannot be removed nothing is stored, and the renewal counts as
/// failed: its own certificate is never taken for another request's, which
/// would leave the order pending with nobody told.
#[tokio::test]
async fn a_renewal_never_stores_its_certificate_without_ending_its_order() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let name = "renewed.example.com";
    let service = &fixture.service;
    let id = service
        .create_domain(name, "http-01")
        .await
        .expect("domain")
        .id;
    fixture
        .repository
        .save_certificate(issued(name, "old certificate", 10, "http-01"))
        .await
        .expect("the old certificate");
    let read = fixture
        .repository
        .find_certificate(name)
        .await
        .expect("read")
        .expect("the old certificate");
    let order = service
        .request_renewal(&read, OPS, ChallengeType::Http01)
        .await
        .expect("order");
    fixture
        .db
        .execute_unprepared(
            "CREATE FUNCTION refuse_order_delete() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN RAISE EXCEPTION 'statement timeout'; END $$; \
             CREATE TRIGGER refuse_order_delete BEFORE DELETE ON acme_orders \
             FOR EACH ROW EXECUTE FUNCTION refuse_order_delete();",
        )
        .await
        .expect("make deleting orders fail");

    let failed = service.complete_renewal(&read, &order, OPS).await;

    assert!(
        matches!(failed, Err(DomainServiceError::Database(_))),
        "{failed:?}"
    );
    let now = fixture.row(id).await.expect("the domain");
    assert_eq!(now.certificate.as_deref(), Some("old certificate"));
    assert!(!service.replaced_since(&read).await, "it is reported");

    fixture
        .db
        .execute_unprepared("DROP TRIGGER refuse_order_delete ON acme_orders")
        .await
        .expect("make deleting orders work again");
    service
        .complete_renewal(&read, &order, OPS)
        .await
        .expect("trying again");
    assert!(fixture.order(id).await.is_none());
}

/// Cancelling the order a renewal or a visitor's connection waits for ends
/// that request as overtaken, whether it is cancelled before the CA is asked
/// or while it answers. Someone who finalizes with no order is told so.
#[tokio::test]
async fn finalizing_a_cancelled_order_says_it_is_gone() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let service = &fixture.service;
    for while_answering in [false, true] {
        let name = format!("cancelled-{while_answering}.example.com");
        let id = service
            .create_domain(&name, "http-01")
            .await
            .expect("domain")
            .id;
        let order = service
            .request_challenge_for_id(id, OPS)
            .await
            .expect("order");
        let cancel = {
            let service = service.clone();
            async move {
                service.cancel_order_for_id(id).await.expect("cancel");
            }
        };
        if while_answering {
            fixture.ca.while_finalizing.set(cancel);
        } else {
            cancel.await;
        }

        let gone = service.complete_requested(&order, OPS).await;

        assert!(
            matches!(&gone, Err(DomainServiceError::OrderReplaced { order_url, .. })
                if Some(order_url) == order.order_url.as_ref()),
            "{gone:?}"
        );
        assert!(gone.is_err_and(|e| e.leaves_nothing_to_retry()));
        let now = fixture.row(id).await.expect("the domain");
        assert_eq!(now.status, "pending");
        assert_eq!(now.certificate, None);
        let nothing = service.complete_challenge_for_id(id, OPS).await;
        assert!(
            matches!(nothing, Err(DomainServiceError::Challenge(_))),
            "{nothing:?}"
        );
    }
}

/// A renewal over HTTP finalizes its own order. A DNS order placed meanwhile
/// is not submitted for it: its records may not exist yet.
#[tokio::test]
async fn a_requested_order_is_never_finalized_as_another() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let service = &fixture.service;
    let id = service
        .create_domain("switched.example.com", "http-01")
        .await
        .expect("domain")
        .id;
    let mine = service
        .request_challenge_for_id(id, OPS)
        .await
        .expect("order");
    service
        .request_challenge_with(
            DomainLookup::Id(id),
            OPS,
            ChallengeRequest {
                challenge: Some(ChallengeType::Dns01),
                ..ChallengeRequest::default()
            },
        )
        .await
        .expect("the order that replaces it");

    let refused = service.complete_requested(&mine, OPS).await;

    assert!(
        matches!(refused, Err(DomainServiceError::OrderReplaced { .. })),
        "{refused:?}"
    );
    assert_eq!(fixture.ca.finalized.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.order(id).await.expect("theirs").status, "pending");
}

/// An order placed while another request holds the domain is the one a
/// waiting cancellation cancels: an order never stays without the token the
/// CA asks for.
#[tokio::test]
async fn cancelling_never_clears_the_challenge_of_an_order_it_keeps() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let service = &fixture.service;
    let id = service
        .create_domain("cancelled.example.com", "http-01")
        .await
        .expect("domain")
        .id;
    let neighbour = service
        .create_domain("neighbour.example.com", "http-01")
        .await
        .expect("domain")
        .id;
    for id in [id, neighbour] {
        service
            .request_challenge_for_id(id, OPS)
            .await
            .expect("order");
    }
    let mut replacement = fixture.order(id).await.expect("the first order");

    // What a new order does, stopped before it commits.
    let txn = fixture.db.begin().await.expect("transaction");
    let locked = DomainService::locked_domain(&txn, id).await.expect("lock");
    DomainService::delete_order_on(&txn, id, &replacement.order_url)
        .await
        .expect("delete");
    replacement.order_url = "https://acme.example.test/order/replacement".to_string();
    fixture
        .repository
        .save_acme_order_on(&txn, replacement)
        .await
        .expect("save");
    let mut locked: domains::ActiveModel = locked.into();
    locked.http_challenge_token = Set(Some("replacement-token".to_string()));
    locked.update(&txn).await.expect("token");
    let cancelling = tokio::spawn({
        let service = service.clone();
        async move { service.cancel_order_for_id(id).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!cancelling.is_finished(), "it waits for the domain");
    txn.commit().await.expect("commit");

    let now = cancelling.await.expect("join").expect("cancel");
    assert_eq!(now.http_challenge_token, None);
    assert!(fixture.order(id).await.is_none());
    assert!(fixture.order(neighbour).await.is_some());
}

/// A visitor's connection asks for a certificate and another one is imported
/// while it waits: the host is served, so the proxy is not told to hold it
/// back, whether the CA then issues or fails.
#[tokio::test]
async fn a_host_an_import_serves_is_never_held_back() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    for fails in [false, true] {
        let name = format!("imported-{fails}.example.com");
        fixture.ca.fails.store(fails, Ordering::SeqCst);
        fixture.ca.while_ordering.set(fixture.import(&name));

        fixture
            .service
            .provision_on_demand(&name, OPS, &Unlimited)
            .await
            .expect("the import serves it");

        let now = fixture.live(&name).await;
        assert_eq!(now.certificate.as_deref(), Some("imported certificate"));
        assert_eq!(now.status, domains::STATUS_ACTIVE);
        assert_eq!(now.on_demand_backoff_until, None);
    }
}

struct Unlimited;

impl AcmeOrderBudget for Unlimited {
    fn try_take(&self) -> bool {
        true
    }
    fn give_back(&self) {}
    fn spend(&self) {}
}

/// The domain a visitor's connection asked for is deleted and added again
/// before the attempt ends: the new row has not failed, and is not held back.
#[tokio::test]
async fn a_failed_attempt_is_not_the_recreated_domains() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let name = "recreated.example.com";
    let begun = fixture
        .service
        .begin_on_demand_issuing(name)
        .await
        .expect("begin");
    fixture
        .ca
        .while_ordering
        .set(fixture.recreate(begun.id, name));

    let failed = fixture
        .service
        .provision_on_demand(name, OPS, &Unlimited)
        .await;

    assert!(failed.is_err(), "{failed:?}");
    let now = fixture.live(name).await;
    assert_ne!(now.id, begun.id);
    assert_eq!(now.status, "pending");
    assert_eq!(now.on_demand_failure_streak, 0);
    assert_eq!(now.on_demand_backoff_until, None);
    assert_eq!(now.last_error, None);
}

/// Finds the zone's DNS provider, while someone else acts.
struct Zone(Meanwhile);

#[async_trait]
impl Dns01ProviderSource for Zone {
    async fn covering_provider(
        &self,
        _domain: &str,
    ) -> Result<Option<(dns_providers::Model, String)>, DnsError> {
        self.0.happens().await;
        let now = Utc::now();
        let provider = dns_providers::Model {
            id: 3,
            name: "example-dns".into(),
            provider_type: "cloudflare".into(),
            credentials: "not-used".into(),
            is_active: true,
            description: None,
            last_used_at: None,
            last_error: None,
            record_scope: None,
            created_at: now,
            updated_at: now,
        };
        Ok(Some((provider, "example.com".to_string())))
    }

    fn client(
        &self,
        _provider: &dns_providers::Model,
    ) -> Result<Box<dyn temps_dns::providers::DnsProvider>, DnsError> {
        Err(DnsError::NotSupported("not used".to_string()))
    }
}

/// The scheduler renews a certificate over DNS. While it looks up the zone's
/// provider the domain is deleted, added again and given a certificate: that
/// is another domain, for which nothing is ordered. A domain that is gone is
/// no failed renewal either.
#[tokio::test]
async fn a_dns_renewal_orders_nothing_for_a_recreated_domain() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let name = "zone.example.com";
    let service = &fixture.service;
    let id = service
        .create_domain(name, "dns-01")
        .await
        .expect("domain")
        .id;
    fixture
        .repository
        .save_certificate(issued(name, "old certificate", 10, "dns-01"))
        .await
        .expect("the old certificate");
    let read = fixture
        .repository
        .find_certificate(name)
        .await
        .expect("read")
        .expect("the old certificate");
    assert_eq!(read.id, id);
    let zone = Zone(Meanwhile::default());
    let (recreate, import) = (fixture.recreate(id, name), fixture.import(name));
    zone.0.set(async move {
        recreate.await;
        import.await;
    });

    let refused = service
        .renew_dns01_through_provider(
            &read,
            OPS,
            &Dns01Automation {
                providers: &zone,
                policy: Dns01Policy::Unattended(None),
                audit: None,
                report_telemetry: false,
            },
        )
        .await;

    assert!(
        matches!(refused, Err(DomainServiceError::NotFound(_))),
        "{refused:?}"
    );
    assert_eq!(fixture.ca.orders.load(Ordering::SeqCst), 0);
    let now = fixture.live(name).await;
    assert_ne!(now.id, id);
    assert_eq!(now.certificate.as_deref(), Some("imported certificate"));
    assert_eq!(now.verification_method, "manual");
    assert!(fixture.order(now.id).await.is_none());
    assert!(service.replaced_since(&read).await, "nobody is alerted");
}
