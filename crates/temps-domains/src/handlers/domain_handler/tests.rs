// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

#[test]
fn domain_status_reports_the_row_id_and_status() {
    let now = chrono::Utc::now();
    let row = temps_entities::domains::Model {
        id: 7,
        domain: "app.example.com".into(),
        certificate: None,
        private_key: None,
        expiration_time: None,
        last_renewed: None,
        status: "active".into(),
        dns_challenge_token: None,
        dns_challenge_value: None,
        http_challenge_token: None,
        http_challenge_key_authorization: None,
        last_error: None,
        last_error_type: None,
        is_wildcard: false,
        verification_method: "http-01".into(),
        on_demand_backoff_until: None,
        on_demand_failure_streak: 0,
        on_demand_last_failure_at: None,
        failure_cause: None,
        superseded_at: None,
        superseded_by_id: None,
        original_domain: None,
        created_at: now,
        updated_at: now,
    };
    let response = domain_status_response(7, Some(row)).expect("existing domain");
    assert_eq!(response.id, 7, "must carry the row's primary key, not 0");
    assert_eq!(response.status, "active");
}

#[test]
fn domain_status_for_missing_row_is_404_naming_the_id() {
    let Err(problem) = domain_status_response(99, None) else {
        panic!("a missing domain must be a 404");
    };
    assert_eq!(problem.status_code, StatusCode::NOT_FOUND);
}
#[test]
fn certificate_settings_document_typed_errors() {
    use utoipa::OpenApi;
    let spec = serde_json::to_value(super::DomainApiDoc::openapi()).unwrap();
    for method in ["get", "put"] {
        let responses =
            &spec["paths"]["/domains/{domain_id}/certificate-settings"][method]["responses"];
        for status in ["401", "403", "404", "500"] {
            assert!(
                responses[status]["content"].is_object(),
                "{method} {status}"
            );
        }
    }
}

#[test]
fn settled_orders_do_not_override_certificate_policy() {
    let mut order = test_acme_order(Some(serde_json::json!({"challenge_type": "dns-01"})));
    for status in ["pending", "ready", "processing"] {
        order.status = status.into();
        assert_eq!(unsettled_order_method(&order), Some("dns-01"));
    }
    for status in [
        "valid",
        "cancelled",
        "invalid",
        "expired",
        "revoked",
        "deactivated",
    ] {
        order.status = status.into();
        assert_eq!(unsettled_order_method(&order), None);
    }
    assert_eq!(unsettled_order_method(&test_acme_order(None)), None);
}
use super::*;
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use temps_dns::providers::{
    DnsProvider, DnsProviderCapabilities, DnsProviderType, DnsRecord, DnsRecordContent,
    DnsRecordRequest, DnsRecordType, DnsZone,
};
use temps_dns::DnsError;

fn test_auth(role: temps_auth::Role) -> temps_auth::AuthContext {
    let now = chrono::Utc::now();
    let user = temps_entities::users::Model {
        id: 42,
        name: "CLI Operator".to_string(),
        email: "operator@example.test".to_string(),
        password_hash: None,
        email_verified: true,
        email_verification_token: None,
        email_verification_expires: None,
        password_reset_token: None,
        password_reset_expires: None,
        must_change_password: false,
        deleted_at: None,
        mfa_secret: None,
        mfa_enabled: false,
        mfa_recovery_codes: None,
        oidc_subject: None,
        oidc_provider_id: None,
        created_at: now,
        updated_at: now,
    };
    temps_auth::AuthContext::new_session(user, role)
}

#[test]
fn domain_list_params_validate_sort_and_bound_page_size() {
    let defaults: ListDomainsParams = serde_json::from_value(serde_json::json!({})).unwrap();
    assert_eq!(defaults.normalize(), (1, 20));
    assert!(matches!(defaults.sort_by, DomainSort::CreatedAt));
    assert!(matches!(defaults.sort_order, DomainSortDirection::Desc));
    let params: ListDomainsParams = serde_json::from_value(serde_json::json!({
        "page": 0, "page_size": 1000, "sort_by": "expiration", "sort_order": "asc"
    }))
    .unwrap();
    assert_eq!(params.normalize(), (1, 100));
    assert!(matches!(params.sort_by, DomainSort::Expiration));
    assert!(
        serde_json::from_value::<ListDomainsParams>(serde_json::json!({"sort_by": "unknown"}))
            .is_err()
    );
    assert!(serde_json::from_value::<ListDomainsParams>(
        serde_json::json!({"sort_order": "unknown"})
    )
    .is_err());
}

#[test]
fn dns_cleanup_permission_denial_precedes_cleanup_execution() {
    let denied = ensure_dns_cleanup_permission(&test_auth(temps_auth::Role::Reader), true)
        .expect_err("reader must not mutate DNS during finalization");
    assert_eq!(denied.status_code, StatusCode::FORBIDDEN);

    assert!(ensure_dns_cleanup_permission(&test_auth(temps_auth::Role::Reader), false).is_ok());
    assert!(ensure_dns_cleanup_permission(&test_auth(temps_auth::Role::Admin), true).is_ok());
}

#[test]
fn active_domain_with_cleanup_receipt_retries_without_acme_reissuance() {
    assert!(should_retry_dns_cleanup_without_issuance(Some("valid")));
    for status in ["pending", "ready", "processing", "invalid", "cancelled"] {
        assert!(!should_retry_dns_cleanup_without_issuance(Some(status)));
    }
    assert!(!should_retry_dns_cleanup_without_issuance(None));
}

#[test]
fn invalidated_challenge_maps_to_conflict_that_names_the_new_order_endpoint() {
    let problem = Problem::from(DomainServiceError::ChallengeInvalidated {
        domain: "app.example.com".to_string(),
        domain_id: 17,
        order_url: "https://acme.example.test/order/9".to_string(),
        detail: "no TXT record found".to_string(),
    });

    assert_eq!(problem.status_code, StatusCode::CONFLICT);
    assert_eq!(
        problem.body.get("title").and_then(|value| value.as_str()),
        Some("ACME Challenge No Longer Valid")
    );
    let detail = problem
        .body
        .get("detail")
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    assert!(detail.contains("app.example.com"));
    assert!(detail.contains("ID 17"));
    assert!(detail.contains("https://acme.example.test/order/9"));
    assert!(detail.contains("no TXT record found"));
    assert!(detail.contains("POST /domains/17/order"));
}

#[test]
fn provider_level_invalidation_also_maps_to_conflict() {
    let problem = Problem::from(ProviderError::ChallengeInvalidated {
        domain: "app.example.com".to_string(),
        order_url: "https://acme.example.test/order/9".to_string(),
        detail: "authorization is Invalid".to_string(),
    });

    assert_eq!(problem.status_code, StatusCode::CONFLICT);
    assert_eq!(
        problem.body.get("title").and_then(|value| value.as_str()),
        Some("ACME Challenge No Longer Valid")
    );
}

#[test]
fn inactive_dns_provider_is_rejected_with_context() {
    let now = chrono::Utc::now();
    let provider = temps_entities::dns_providers::Model {
        id: 42,
        name: "disabled-cloudflare".to_string(),
        provider_type: "cloudflare".to_string(),
        credentials: "encrypted".to_string(),
        is_active: false,
        description: None,
        last_used_at: None,
        last_error: None,
        record_scope: None,
        created_at: now,
        updated_at: now,
    };

    let problem = ensure_dns_provider_active(&provider, "api.example.com", 17)
        .expect_err("inactive providers must be rejected before DNS setup");

    assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);
    assert_eq!(
        problem.body.get("title").and_then(|value| value.as_str()),
        Some("DNS Provider Is Inactive")
    );
    let detail = problem.body.get("detail").and_then(|value| value.as_str());
    assert!(detail.is_some_and(|detail| {
        detail.contains("42 (disabled-cloudflare)")
            && detail.contains("api.example.com")
            && detail.contains("ID 17")
    }));
}

/// In-memory DNS provider used to drive `setup_dns_txt_records` end-to-end without
/// a live Cloudflare/Route53/etc. account. Mirrors the real providers' semantics:
/// `list_records`/`remove_record` see every record in the zone, `create_record`
/// always appends (multiple records may share a name, as ACME wildcard orders need).
struct MockDnsProvider {
    records: Mutex<Vec<DnsRecord>>,
    next_id: AtomicU32,
    fail_create_after: Option<u32>,
    /// Creates after this many are answered as rate limited, with nothing
    /// written.
    throttle_create_after: Option<u32>,
    /// The wait a throttled create says the provider asks for, if any.
    throttle_retry_after: Option<std::time::Duration>,
    /// Creates after this many are applied, but answer with an error, as a
    /// provider whose response is lost or arrives after the deadline.
    lose_create_response_after: Option<u32>,
    /// Refuse every create as a duplicate before writing, as PowerDNS does
    /// when the exact value is already published.
    conflict_on_create: bool,
    /// Refuse a create whose exact value is already at its name, as
    /// Cloudflare and PowerDNS do.
    refuse_duplicate_values: bool,
    /// Refuse a create while anything of its type is at its name, as
    /// Azure, Google Cloud DNS and Route 53 do.
    one_record_set_per_name: bool,
    /// Answer creates without a record ID, as Namecheap does.
    omit_created_ids: bool,
    fail_delete_id: Option<String>,
    provider_type: DnsProviderType,
}

#[derive(Default)]
struct RecordingCleanupReceiptStore {
    saved: Mutex<Vec<crate::tls::models::AcmeOrder>>,
    deleted: Mutex<Vec<String>>,
    fail_save: bool,
    fail_delete: bool,
    /// The authorizations a concurrent writer saved since the caller read
    /// the order: a write expecting anything else is refused.
    stored_since: Option<serde_json::Value>,
    /// Saves after this many find the order gone (cancelled meanwhile).
    order_gone_after_saves: Option<usize>,
    /// The order cannot be read any more after this many saves.
    fail_read_after_saves: Option<usize>,
    /// The domain's order once this one is gone (a replacement).
    current_order: Option<crate::tls::models::AcmeOrder>,
}

impl RecordingCleanupReceiptStore {
    fn refuse_stale(
        &self,
        order: &crate::tls::models::AcmeOrder,
        expected: Option<&serde_json::Value>,
    ) -> Result<(), ReceiptWriteError> {
        match (expected, &self.stored_since) {
            (Some(expected), Some(stored)) if expected != stored => {
                Err(ReceiptWriteError::Changed {
                    order_url: order.order_url.clone(),
                    domain_id: order.domain_id,
                })
            }
            _ => Ok(()),
        }
    }
}

#[async_trait]
impl DnsCleanupReceiptStore for RecordingCleanupReceiptStore {
    async fn save_cleanup_order(
        &self,
        order: crate::tls::models::AcmeOrder,
        expected: Option<&serde_json::Value>,
    ) -> Result<(), ReceiptWriteError> {
        if self.fail_save {
            return Err(
                RepositoryError::Database("injected receipt save failure".to_string()).into(),
            );
        }
        let mut saved = self.saved.lock().unwrap();
        if self
            .order_gone_after_saves
            .is_some_and(|limit| saved.len() >= limit)
        {
            return Err(ReceiptWriteError::OrderGone {
                order_url: order.order_url.clone(),
                domain_id: order.domain_id,
            });
        }
        self.refuse_stale(&order, expected)?;
        saved.push(order);
        Ok(())
    }

    async fn delete_cleanup_order(
        &self,
        order: &crate::tls::models::AcmeOrder,
        expected: Option<&serde_json::Value>,
    ) -> Result<(), ReceiptWriteError> {
        if self.fail_delete {
            return Err(
                RepositoryError::Database("injected receipt delete failure".to_string()).into(),
            );
        }
        self.refuse_stale(order, expected)?;
        self.deleted.lock().unwrap().push(order.order_url.clone());
        Ok(())
    }

    async fn current_domain_order(
        &self,
        _domain_id: i32,
    ) -> Result<Option<crate::tls::models::AcmeOrder>, RepositoryError> {
        let saved = self.saved.lock().unwrap();
        if self
            .fail_read_after_saves
            .is_some_and(|limit| saved.len() >= limit)
        {
            return Err(RepositoryError::Database("connection lost".to_string()));
        }
        let gone = self
            .order_gone_after_saves
            .is_some_and(|limit| saved.len() >= limit);
        Ok(self
            .current_order
            .clone()
            .or_else(|| saved.last().filter(|_| !gone).cloned()))
    }
}

impl MockDnsProvider {
    fn new() -> Self {
        Self {
            records: Mutex::new(Vec::new()),
            next_id: AtomicU32::new(1),
            fail_create_after: None,
            throttle_create_after: None,
            throttle_retry_after: None,
            lose_create_response_after: None,
            conflict_on_create: false,
            refuse_duplicate_values: false,
            one_record_set_per_name: false,
            omit_created_ids: false,
            fail_delete_id: None,
            provider_type: DnsProviderType::Cloudflare,
        }
    }

    fn seed(records: Vec<DnsRecord>) -> Self {
        let provider = Self::new();
        *provider.records.lock().unwrap() = records;
        provider
    }

    fn failing_after(successful_creates: u32) -> Self {
        Self {
            records: Mutex::new(Vec::new()),
            next_id: AtomicU32::new(1),
            fail_create_after: Some(successful_creates),
            throttle_create_after: None,
            throttle_retry_after: None,
            lose_create_response_after: None,
            conflict_on_create: false,
            refuse_duplicate_values: false,
            one_record_set_per_name: false,
            omit_created_ids: false,
            fail_delete_id: None,
            provider_type: DnsProviderType::Cloudflare,
        }
    }

    fn losing_create_responses_after(acknowledged_creates: u32) -> Self {
        Self {
            lose_create_response_after: Some(acknowledged_creates),
            ..Self::new()
        }
    }

    fn throttling_creates_after(acknowledged_creates: u32) -> Self {
        Self {
            throttle_create_after: Some(acknowledged_creates),
            ..Self::new()
        }
    }

    fn asking_to_retry_after(mut self, delay: std::time::Duration) -> Self {
        self.throttle_retry_after = Some(delay);
        self
    }

    fn omitting_created_ids(mut self) -> Self {
        self.omit_created_ids = true;
        self
    }

    fn refusing_creates_as_conflicts(mut self) -> Self {
        self.conflict_on_create = true;
        self
    }

    fn refusing_duplicate_values(mut self) -> Self {
        self.refuse_duplicate_values = true;
        self
    }

    fn keeping_one_record_set_per_name(mut self) -> Self {
        self.one_record_set_per_name = true;
        self
    }

    fn with_provider_type(mut self, provider_type: DnsProviderType) -> Self {
        self.provider_type = provider_type;
        self
    }

    fn failing_delete(mut self, record_id: &str) -> Self {
        self.fail_delete_id = Some(record_id.to_string());
        self
    }

    fn record_names(&self) -> Vec<(String, String)> {
        self.records
            .lock()
            .unwrap()
            .iter()
            .map(|r| (r.name.clone(), r.content.to_value_string()))
            .collect()
    }
}

fn txt_record(id: &str, name: &str, content: &str) -> DnsRecord {
    DnsRecord {
        id: Some(id.to_string()),
        zone: "example.com".to_string(),
        name: name.to_string(),
        fqdn: format!("{}.example.com", name),
        content: DnsRecordContent::TXT {
            content: content.to_string(),
        },
        ttl: 120,
        proxied: false,
        metadata: HashMap::new(),
    }
}

#[async_trait]
impl DnsProvider for MockDnsProvider {
    fn provider_type(&self) -> DnsProviderType {
        self.provider_type
    }

    fn capabilities(&self) -> DnsProviderCapabilities {
        DnsProviderCapabilities::default()
    }

    async fn test_connection(&self) -> Result<bool, DnsError> {
        Ok(true)
    }

    async fn list_zones(&self) -> Result<Vec<DnsZone>, DnsError> {
        Ok(vec![])
    }

    async fn get_zone(&self, _domain: &str) -> Result<Option<DnsZone>, DnsError> {
        Ok(None)
    }

    async fn list_records(&self, _domain: &str) -> Result<Vec<DnsRecord>, DnsError> {
        Ok(self.records.lock().unwrap().clone())
    }

    async fn get_record(
        &self,
        _domain: &str,
        name: &str,
        record_type: DnsRecordType,
    ) -> Result<Option<DnsRecord>, DnsError> {
        Ok(self
            .records
            .lock()
            .unwrap()
            .iter()
            .find(|r| r.name == name && r.content.record_type() == record_type)
            .cloned())
    }

    async fn create_record(
        &self,
        domain: &str,
        request: DnsRecordRequest,
    ) -> Result<DnsRecord, DnsError> {
        let duplicate = self.refuse_duplicate_values
            && self
                .records
                .lock()
                .unwrap()
                .iter()
                .any(|record| record.name == request.name && record.content == request.content);
        let taken = self.one_record_set_per_name
            && self.records.lock().unwrap().iter().any(|record| {
                record.name == request.name
                    && record.content.record_type() == request.content.record_type()
            });
        if self.conflict_on_create || duplicate || taken {
            return Err(DnsError::RecordConflict {
                domain: domain.to_string(),
                name: request.name.clone(),
                record_type: "TXT".to_string(),
                reason: "injected: the exact value is already published".to_string(),
            });
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst).to_string();
        if self
            .fail_create_after
            .is_some_and(|limit| id.parse::<u32>().unwrap_or(u32::MAX) > limit)
        {
            return Err(DnsError::ApiError("injected create failure".to_string()));
        }
        if self
            .throttle_create_after
            .is_some_and(|limit| id.parse::<u32>().unwrap_or(u32::MAX) > limit)
        {
            return Err(match self.throttle_retry_after {
                Some(retry_after) => DnsError::RateLimitedFor {
                    retry_after,
                    message: format!("injected: retry after {} seconds", retry_after.as_secs()),
                },
                None => DnsError::RateLimited("injected: retry after 60 seconds".to_string()),
            });
        }
        let record = DnsRecord {
            id: Some(id),
            zone: domain.to_string(),
            fqdn: format!("{}.{}", request.name, domain),
            name: request.name,
            content: request.content,
            ttl: request.ttl.unwrap_or(300),
            proxied: request.proxied,
            metadata: HashMap::new(),
        };
        self.records.lock().unwrap().push(record.clone());
        if self.lose_create_response_after.is_some_and(|limit| {
            record.id.as_deref().and_then(|id| id.parse::<u32>().ok()) > Some(limit)
        }) {
            return Err(DnsError::ApiError(
                "injected lost response after the record was created".to_string(),
            ));
        }
        if self.omit_created_ids {
            return Ok(DnsRecord { id: None, ..record });
        }
        Ok(record)
    }

    async fn update_record(
        &self,
        _domain: &str,
        record_id: &str,
        request: DnsRecordRequest,
    ) -> Result<DnsRecord, DnsError> {
        let mut records = self.records.lock().unwrap();
        let record = records
            .iter_mut()
            .find(|r| r.id.as_deref() == Some(record_id))
            .ok_or_else(|| DnsError::RecordNotFound(record_id.to_string()))?;
        record.content = request.content;
        record.name = request.name;
        Ok(record.clone())
    }

    async fn delete_record(&self, _domain: &str, record_id: &str) -> Result<(), DnsError> {
        if self.fail_delete_id.as_deref() == Some(record_id) {
            // Quotes the ID, as provider errors do.
            return Err(DnsError::ApiError(format!(
                "injected delete failure for record {record_id}"
            )));
        }
        let mut records = self.records.lock().unwrap();
        let before = records.len();
        if self.provider_type == DnsProviderType::Pebble {
            // challtestsrv's clear-txt removes every value at the name.
            let name = records
                .iter()
                .find(|r| r.id.as_deref() == Some(record_id))
                .map(|r| r.name.clone());
            records.retain(|r| Some(&r.name) != name.as_ref());
        } else {
            records.retain(|r| r.id.as_deref() != Some(record_id));
        }
        if records.len() == before {
            return Err(DnsError::RecordNotFound(record_id.to_string()));
        }
        Ok(())
    }
}

fn test_acme_order(authorizations: Option<serde_json::Value>) -> crate::tls::models::AcmeOrder {
    let now = chrono::Utc::now();
    crate::tls::models::AcmeOrder {
        id: 11,
        order_url: "https://acme.example.test/order/11".to_string(),
        domain_id: 17,
        email: "operator@example.test".to_string(),
        status: "pending".to_string(),
        identifiers: serde_json::json!([]),
        authorizations,
        finalize_url: None,
        certificate_url: None,
        error: None,
        error_type: None,
        token: None,
        key_authorization: None,
        created_at: now,
        updated_at: now,
        expires_at: None,
    }
}

#[test]
fn dns_cleanup_plan_round_trips_through_order_metadata() {
    let records = vec![
        DnsCleanupRecord {
            name: "_acme-challenge".to_string(),
            value: "order-token".to_string(),
            record_id: "provider-record-7".to_string(),
        },
        DnsCleanupRecord {
            name: "_acme-challenge".to_string(),
            value: "wildcard-order-token".to_string(),
            record_id: "provider-record-7".to_string(),
        },
        DnsCleanupRecord {
            name: "_acme-challenge".to_string(),
            value: "order-token".to_string(),
            record_id: "provider-record-7".to_string(),
        },
    ];
    let plan = dns_cleanup_plan(42, "example.com.", records);
    let mut order = test_acme_order(Some(serde_json::json!({
        "dns_txt_records": [{"name": "_acme-challenge.example.com", "value": "order-token"}]
    })));

    store_dns_cleanup_plan(&mut order, &plan).expect("cleanup metadata should serialize");

    assert_eq!(load_dns_cleanup_plan(&order).unwrap(), Some(plan.clone()));
    assert_eq!(plan.zone, "example.com");
    assert_eq!(
        plan.records.len(),
        2,
        "exact duplicates must be removed without losing sibling RRset values"
    );
    assert_eq!(plan.records[0].record_id, "provider-record-7");
    assert_eq!(plan.records[1].value, "wildcard-order-token");
    assert!(dns_provision_requires_cleanup_aware_finalize(&order)
        .expect("cleanup-aware provision guard should decode metadata"));
    assert!(
        !dns_provision_requires_cleanup_aware_finalize(&test_acme_order(None))
            .expect("orders without cleanup metadata should use the legacy path")
    );
}

#[test]
fn acme_order_responses_use_iso_8601_timestamps() {
    let mut order = test_acme_order(None);
    order.expires_at = Some(order.created_at + chrono::Duration::hours(1));
    let expected_created_at = order.created_at;
    let expected_updated_at = order.updated_at;
    let expected_expires_at = order.expires_at;

    let response = AcmeOrderResponse::from(order);

    assert_eq!(response.created_at, expected_created_at);
    assert_eq!(response.updated_at, expected_updated_at);
    assert_eq!(response.expires_at, expected_expires_at);
    let json = serde_json::to_value(&response).expect("the response serializes");
    assert!(
        json["created_at"]
            .as_str()
            .is_some_and(|t| t.ends_with('Z')),
        "timestamps are ISO 8601 in UTC: {json}"
    );
}

#[tokio::test]
async fn cleanup_removes_only_the_exact_acme_order_value() {
    let provider = MockDnsProvider::seed(vec![
        txt_record("1", "_acme-challenge", "completed-order-token"),
        txt_record("2", "_acme-challenge", "concurrent-order-token"),
        txt_record("3", "www", "unrelated"),
    ]);
    let plan = dns_cleanup_plan(
        42,
        "example.com",
        vec![DnsCleanupRecord {
            name: "_acme-challenge".to_string(),
            value: "completed-order-token".to_string(),
            record_id: "1".to_string(),
        }],
    );

    let outcome = cleanup_dns_txt_records(&provider, &plan)
        .await
        .expect("record cleanup should succeed");

    assert_eq!(outcome.deleted, 1);
    assert!(outcome.errors.is_empty());
    assert!(outcome.remaining_records.is_empty());
    let remaining = provider.record_names();
    assert!(!remaining
        .iter()
        .any(|(_, value)| value == "completed-order-token"));
    assert!(remaining
        .iter()
        .any(|(_, value)| value == "concurrent-order-token"));
    assert!(remaining.iter().any(|(name, _)| name == "www"));
}

#[tokio::test]
async fn cleanup_skips_providers_with_shared_txt_record_set_ids() {
    let provider = MockDnsProvider::seed(vec![
        txt_record(
            "_acme-challenge::TXT",
            "_acme-challenge",
            "completed-order-token",
        ),
        txt_record(
            "_acme-challenge::TXT",
            "_acme-challenge",
            "concurrent-order-token",
        ),
    ])
    .with_provider_type(DnsProviderType::Azure);
    let plan = dns_cleanup_plan(
        42,
        "example.com",
        vec![DnsCleanupRecord {
            name: "_acme-challenge".to_string(),
            value: "completed-order-token".to_string(),
            record_id: "_acme-challenge::TXT".to_string(),
        }],
    );

    let error = cleanup_dns_txt_records(&provider, &plan)
        .await
        .expect_err("shared-record-set providers must not delete by synthetic ID");

    assert!(matches!(
        error,
        DnsCleanupError::SharedRecordSet {
            provider: DnsProviderType::Azure
        }
    ));
    assert_eq!(provider.record_names().len(), 2);
}

#[tokio::test]
async fn cleanup_allows_local_test_only_pebble_provider() {
    let provider = MockDnsProvider::seed(vec![txt_record(
        "_acme-challenge.example.com.",
        "_acme-challenge",
        "completed-order-token",
    )])
    .with_provider_type(DnsProviderType::Pebble);
    let plan = dns_cleanup_plan(
        42,
        "example.com",
        vec![DnsCleanupRecord {
            name: "_acme-challenge".to_string(),
            value: "completed-order-token".to_string(),
            record_id: "_acme-challenge.example.com.".to_string(),
        }],
    );

    let outcome = cleanup_dns_txt_records(&provider, &plan)
        .await
        .expect("the gated local Pebble provider should clear its test RRset");

    assert_eq!(outcome.deleted, 1);
    assert!(outcome.errors.is_empty());
    assert!(outcome.remaining_records.is_empty());
    assert!(provider.record_names().is_empty());
}

#[tokio::test]
async fn cleanup_deletes_only_this_orders_value_on_powerdns() {
    // PowerDNS record IDs name one value of the RRset, so the concurrent
    // order's value under the same name must survive.
    let provider = MockDnsProvider::seed(vec![
        txt_record(
            "_acme-challenge.example.com::TXT::\"completed-order-token\"",
            "_acme-challenge",
            "completed-order-token",
        ),
        txt_record(
            "_acme-challenge.example.com::TXT::\"concurrent-order-token\"",
            "_acme-challenge",
            "concurrent-order-token",
        ),
    ])
    .with_provider_type(DnsProviderType::PowerDns);
    let plan = dns_cleanup_plan(
        42,
        "example.com",
        vec![DnsCleanupRecord {
            name: "_acme-challenge".to_string(),
            value: "completed-order-token".to_string(),
            record_id: "_acme-challenge.example.com::TXT::\"completed-order-token\"".to_string(),
        }],
    );

    let outcome = cleanup_dns_txt_records(&provider, &plan)
        .await
        .expect("PowerDNS exposes per-value record IDs, so cleanup is automatic");

    assert_eq!(outcome.deleted, 1);
    assert!(outcome.errors.is_empty());
    assert_eq!(provider.record_names().len(), 1);
}

#[tokio::test]
async fn cleanup_reports_only_failed_records_for_a_safe_retry() {
    let provider = MockDnsProvider::seed(vec![
        txt_record("1", "_acme-challenge", "first-token"),
        txt_record("2", "_acme-challenge", "second-token"),
    ])
    .failing_delete("2");
    let plan = dns_cleanup_plan(
        42,
        "example.com",
        vec![
            DnsCleanupRecord {
                name: "_acme-challenge".to_string(),
                value: "first-token".to_string(),
                record_id: "1".to_string(),
            },
            DnsCleanupRecord {
                name: "_acme-challenge".to_string(),
                value: "second-token".to_string(),
                record_id: "2".to_string(),
            },
        ],
    );

    let outcome = cleanup_dns_txt_records(&provider, &plan)
        .await
        .expect("safe providers return a cleanup outcome");

    assert_eq!(outcome.deleted, 1);
    assert_eq!(outcome.errors.len(), 1);
    assert_eq!(outcome.remaining_records.len(), 1);
    assert_eq!(outcome.remaining_records[0].record_id, "2");
    assert_eq!(
        provider.record_names(),
        vec![("_acme-challenge".to_string(), "second-token".to_string())]
    );
}

#[tokio::test]
async fn cleanup_treats_an_already_absent_provider_record_as_complete() {
    let provider = MockDnsProvider::new();
    let plan = dns_cleanup_plan(
        42,
        "example.com",
        vec![DnsCleanupRecord {
            name: "_acme-challenge".to_string(),
            value: "already-removed-token".to_string(),
            record_id: "gone".to_string(),
        }],
    );

    let outcome = cleanup_dns_txt_records(&provider, &plan)
        .await
        .expect("safe providers make missing-record cleanup idempotent");

    assert_eq!(outcome.deleted, 1);
    assert!(outcome.errors.is_empty());
    assert!(outcome.remaining_records.is_empty());
}

#[tokio::test]
async fn cleanup_never_deletes_a_record_without_a_provider_id() {
    // An intent saved before the create, or a create with an unknown
    // outcome: a value at that name proves nothing about who published it.
    let provider = MockDnsProvider::seed(vec![txt_record(
        "manual",
        "_acme-challenge",
        "durable-intent-token",
    )]);
    let plan = dns_cleanup_plan(
        42,
        "example.com",
        vec![DnsCleanupRecord {
            name: "_acme-challenge".to_string(),
            value: "durable-intent-token".to_string(),
            record_id: String::new(),
        }],
    );

    let outcome = cleanup_dns_txt_records(&provider, &plan)
        .await
        .expect("cleanup runs");

    assert_eq!(outcome.deleted, 0);
    assert!(outcome.errors.is_empty());
    assert_eq!(outcome.unconfirmed, plan.records);
    assert_eq!(provider.record_names().len(), 1, "nothing was deleted");
}

#[tokio::test]
async fn a_create_whose_response_is_lost_is_kept_for_manual_removal() {
    let provider = MockDnsProvider::losing_create_responses_after(1);
    let store = RecordingCleanupReceiptStore::default();
    let records = vec![
        (
            "_acme-challenge.example.com".to_string(),
            "acknowledged-token".to_string(),
        ),
        (
            "_acme-challenge.example.com".to_string(),
            "lost-response-token".to_string(),
        ),
    ];

    let outcome = execute_dns_setup(
        &provider,
        &store,
        test_acme_order(None),
        42,
        "example.com",
        &records,
    )
    .await
    .expect("the receipt is saved whatever the provider answered");
    assert_eq!(outcome.records_created, 1);

    let mut order = store
        .saved
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("a receipt is saved");
    let receipt = load_dns_cleanup_plan(&order)
        .expect("the receipt decodes")
        .expect("the receipt exists");
    assert_eq!(
        receipt
            .records
            .iter()
            .map(|record| (record.value.as_str(), record.record_id.as_str()))
            .collect::<Vec<_>>(),
        vec![("acknowledged-token", "1"), ("lost-response-token", "")]
    );

    // Finalize marks the order issued before it cleans up.
    order.status = "valid".to_string();
    let cleanup_store = RecordingCleanupReceiptStore::default();
    let resolution = execute_dns_cleanup(&provider, &cleanup_store, order, receipt)
        .await
        .expect("cleanup runs");

    assert!(matches!(
        resolution,
        DnsCleanupResolution::Manual {
            reason: DnsCleanupError::MissingRecordId { ref name, .. }
        } if name == "_acme-challenge"
    ));
    assert_eq!(
        provider.record_names(),
        vec![(
            "_acme-challenge".to_string(),
            "lost-response-token".to_string()
        )],
        "the acknowledged record is deleted; the unknown one is left for the operator"
    );
    assert!(
        cleanup_store.deleted.lock().unwrap().is_empty(),
        "an issued order with an unconfirmed record keeps its receipt"
    );
    let saved = cleanup_store.saved.lock().unwrap();
    let kept = load_dns_cleanup_plan(saved.last().expect("the receipt is saved"))
        .expect("decode")
        .expect("the receipt is kept");
    assert_eq!(
        kept.records
            .iter()
            .map(|record| record.value.as_str())
            .collect::<Vec<_>>(),
        vec!["lost-response-token"]
    );
}

#[tokio::test]
async fn a_create_answered_without_an_id_is_kept_in_the_receipt() {
    let provider = MockDnsProvider::new().omitting_created_ids();
    let store = RecordingCleanupReceiptStore::default();
    let records = vec![(
        "_acme-challenge.example.com".to_string(),
        "no-id-token".to_string(),
    )];

    execute_dns_setup(
        &provider,
        &store,
        test_acme_order(None),
        42,
        "example.com",
        &records,
    )
    .await
    .expect("setup saves its receipt");

    let saved = store.saved.lock().unwrap();
    let receipt = load_dns_cleanup_plan(saved.last().expect("a receipt is saved"))
        .expect("decode")
        .expect("the receipt exists");
    assert_eq!(
        receipt
            .records
            .iter()
            .map(|record| (record.value.as_str(), record.record_id.as_str()))
            .collect::<Vec<_>>(),
        vec![("no-id-token", "")]
    );
}

#[tokio::test]
async fn cleanup_of_an_id_less_snapshot_does_not_write_it_back() {
    // Finalize may hold the intent saved before setup published; setup
    // has since saved exact IDs, which writing this snapshot would lose.
    let provider = MockDnsProvider::new();
    let store = RecordingCleanupReceiptStore::default();
    let plan = dns_cleanup_plan(
        42,
        "example.com",
        vec![DnsCleanupRecord {
            name: "_acme-challenge".to_string(),
            value: "intent-token".to_string(),
            record_id: String::new(),
        }],
    );
    let mut order = test_acme_order(None);
    order.status = "valid".to_string();
    store_dns_cleanup_plan(&mut order, &plan).expect("store the receipt");

    let resolution = execute_dns_cleanup(&provider, &store, order, plan)
        .await
        .expect("cleanup runs");

    assert!(matches!(
        resolution,
        DnsCleanupResolution::Manual {
            reason: DnsCleanupError::MissingRecordId { .. }
        }
    ));
    assert!(store.saved.lock().unwrap().is_empty());
    assert!(store.deleted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn pebble_cleanup_keeps_an_unconfirmed_sibling_cleared_with_its_name() {
    // Pebble's delete of the acknowledged value clears the whole name,
    // but a create that timed out can still land afterwards: the
    // unconfirmed value stays in the receipt for the operator.
    let provider = MockDnsProvider::seed(vec![
        txt_record("1", "_acme-challenge", "acknowledged-token"),
        txt_record("2", "_acme-challenge", "lost-response-token"),
    ])
    .with_provider_type(DnsProviderType::Pebble);
    let plan = dns_cleanup_plan(
        42,
        "example.com",
        vec![
            DnsCleanupRecord {
                name: "_acme-challenge".to_string(),
                value: "acknowledged-token".to_string(),
                record_id: "1".to_string(),
            },
            DnsCleanupRecord {
                name: "_acme-challenge".to_string(),
                value: "lost-response-token".to_string(),
                record_id: String::new(),
            },
        ],
    );

    let outcome = cleanup_dns_txt_records(&provider, &plan)
        .await
        .expect("cleanup runs");

    assert_eq!(outcome.deleted, 1);
    assert_eq!(
        outcome
            .unconfirmed
            .iter()
            .map(|record| record.value.as_str())
            .collect::<Vec<_>>(),
        vec!["lost-response-token"]
    );
}

/// A setup retry saved new record IDs after this cleanup read the order:
/// its remaining receipt must not be written over them.
#[tokio::test]
async fn cleanup_never_overwrites_a_receipt_saved_since_it_started() {
    let provider = MockDnsProvider::seed(vec![
        txt_record("1", "_acme-challenge", "removable-token"),
        txt_record("2", "_acme-challenge", "stuck-token"),
    ])
    .failing_delete("2");
    let plan = dns_cleanup_plan(
        42,
        "example.com",
        vec![
            DnsCleanupRecord {
                name: "_acme-challenge".to_string(),
                value: "removable-token".to_string(),
                record_id: "1".to_string(),
            },
            DnsCleanupRecord {
                name: "_acme-challenge".to_string(),
                value: "stuck-token".to_string(),
                record_id: "2".to_string(),
            },
        ],
    );
    let mut order = test_acme_order(None);
    store_dns_cleanup_plan(&mut order, &plan).expect("store the receipt");
    let mut newer = order.clone();
    store_dns_cleanup_plan(
        &mut newer,
        &dns_cleanup_plan(
            42,
            "example.com",
            vec![DnsCleanupRecord {
                name: "_acme-challenge".to_string(),
                value: "retried-token".to_string(),
                record_id: "9".to_string(),
            }],
        ),
    )
    .expect("store the newer receipt");
    let store = RecordingCleanupReceiptStore {
        stored_since: newer.authorizations.clone(),
        ..Default::default()
    };

    let resolution = execute_dns_cleanup(&provider, &store, order.clone(), plan.clone())
        .await
        .expect("a refused write is a pending cleanup, not a failure");

    let DnsCleanupResolution::Pending { errors } = resolution else {
        panic!("cleanup is retried later: {resolution:?}");
    };
    assert!(errors
        .iter()
        .any(|error| matches!(error, DnsCleanupError::ReceiptChanged { .. })));
    assert!(
        store.saved.lock().unwrap().is_empty(),
        "nothing overwritten"
    );

    // An issued order whose records are all gone is not deleted either.
    let provider = MockDnsProvider::seed(vec![
        txt_record("1", "_acme-challenge", "removable-token"),
        txt_record("2", "_acme-challenge", "stuck-token"),
    ]);
    order.status = "valid".to_string();
    let resolution = execute_dns_cleanup(&provider, &store, order, plan)
        .await
        .expect("a refused delete is a pending cleanup, not a failure");
    assert!(matches!(resolution, DnsCleanupResolution::Pending { .. }));
    assert!(store.deleted.lock().unwrap().is_empty(), "nothing deleted");
}

#[test]
fn only_refusals_before_any_write_are_left_out_of_the_receipt() {
    use temps_dns::errors::DnsError;
    assert!(create_refused_before_writing(&DnsError::ZoneNotFound(
        "example.com".to_string()
    )));
    assert!(create_refused_before_writing(&DnsError::RecordConflict {
        domain: "example.com".to_string(),
        name: "_acme-challenge".to_string(),
        record_type: "TXT".to_string(),
        reason: "already published".to_string(),
    }));
    assert!(create_refused_before_writing(&DnsError::PermissionDenied(
        "zone lookup answered 403".to_string()
    )));
    assert!(!create_refused_before_writing(&DnsError::ApiError(
        "gateway timeout".to_string()
    )));
    assert!(!create_refused_before_writing(&DnsError::ConnectionFailed(
        "reset by peer".to_string()
    )));
    // Not across providers: only the deSEC client vouches for it.
    assert!(!create_refused_before_writing(&DnsError::RateLimited(
        "retry after 60 seconds".to_string()
    )));
}

#[tokio::test]
async fn a_throttled_desec_create_leaves_no_manual_cleanup_entry() {
    for (provider_type, expected) in [
        (DnsProviderType::DeSec, vec![("acknowledged-token", "1")]),
        (
            DnsProviderType::Cloudflare,
            vec![("acknowledged-token", "1"), ("throttled-token", "")],
        ),
    ] {
        let provider =
            MockDnsProvider::throttling_creates_after(1).with_provider_type(provider_type);
        let store = RecordingCleanupReceiptStore::default();
        let records = vec![
            (
                "_acme-challenge.example.com".to_string(),
                "acknowledged-token".to_string(),
            ),
            (
                "_acme-challenge.example.com".to_string(),
                "throttled-token".to_string(),
            ),
        ];

        let outcome = execute_dns_setup(
            &provider,
            &store,
            test_acme_order(None),
            42,
            "example.com",
            &records,
        )
        .await
        .expect("the receipt is saved whatever the provider answered");
        assert_eq!(outcome.records_created, 1);

        let order = store
            .saved
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("a receipt is saved");
        let receipt = load_dns_cleanup_plan(&order)
            .expect("the receipt decodes")
            .expect("the receipt exists");
        assert_eq!(
            receipt
                .records
                .iter()
                .map(|record| (record.value.as_str(), record.record_id.as_str()))
                .collect::<Vec<_>>(),
            expected,
            "{provider_type:?}"
        );
    }
}

/// The automated DNS-01 client waits out a rate limit deSEC puts a time on,
/// but not one of an hour: the create then fails at once, says how long
/// deSEC asks, and wrote nothing, so the receipt gets no entry for it.
#[tokio::test(start_paused = true)]
async fn a_desec_rate_limit_too_long_to_wait_for_fails_at_once_and_leaves_no_cleanup_entry() {
    let hour = std::time::Duration::from_secs(3600);
    let provider = crate::domain_service::BoundedDnsProvider::new(
        Box::new(
            MockDnsProvider::throttling_creates_after(0)
                .asking_to_retry_after(hour)
                .with_provider_type(DnsProviderType::DeSec),
        ),
        "example-dns",
    );
    let started = tokio::time::Instant::now();

    let (result, cleanup_record) = create_acme_txt_record(
        &provider,
        "example.com",
        "_acme-challenge.example.com",
        "this-order-token",
        &[],
    )
    .await;

    assert!(!result.success);
    assert!(
        result.message.contains("3600 seconds"),
        "{}",
        result.message
    );
    assert!(cleanup_record.is_none());
    assert_eq!(started.elapsed(), std::time::Duration::ZERO);
}

#[tokio::test]
async fn a_create_refused_as_a_conflict_is_not_claimed_for_cleanup() {
    // An operator published this value by hand; the provider refuses the
    // duplicate before writing, so the value stays theirs.
    let provider = MockDnsProvider::seed(vec![txt_record(
        "manual",
        "_acme-challenge",
        "this-order-token",
    )])
    .with_provider_type(DnsProviderType::PowerDns)
    .refusing_creates_as_conflicts();

    let (result, cleanup_record) = create_acme_txt_record(
        &provider,
        "example.com",
        "_acme-challenge.example.com",
        "this-order-token",
        &[],
    )
    .await;

    assert!(!result.success);
    assert!(cleanup_record.is_none());
}

#[test]
fn txt_values_are_redacted_whole_or_cut_off() {
    let value = "Zm9vYmFyLWFjbWUtY2hhbGxlbmdlLXN5bnRoZXRpYw";
    let cut = &value[..20];
    let text = format!(
        "record _acme-challenge.example.com::TXT::\"{value}\" failed; body: \
             {{\"txtRecords\":[{{\"value\":[\"{cut}... [truncated, 900 bytes total]"
    );

    let redacted = redact_txt_values(&text, [value]);

    assert!(!redacted.contains(cut), "{redacted}");
    assert_eq!(redacted.matches("[REDACTED]").count(), 2, "{redacted}");
    // Names and other words survive.
    assert!(
        redacted.contains("_acme-challenge.example.com"),
        "{redacted}"
    );
    assert!(redacted.contains("txtRecords") && redacted.contains("truncated"));
    // Short pieces that merely occur in a value are not taken for it.
    assert_eq!(redact_txt_values("TXT failed", [value]), "TXT failed");
    assert_eq!(redact_txt_values("text", std::iter::empty()), "text");
}

/// A failed delete names the record and the cause, never the provider
/// record ID that PowerDNS builds from the TXT value.
#[tokio::test]
async fn a_failed_cleanup_never_reports_the_challenge_value() {
    let value = "c3ludGhldGljLWFjbWUtcHJvb2YtdmFsdWUtZm9yLXRlc3Q";
    let record_id = format!("_acme-challenge.example.com.::TXT::\"{value}\"");
    let provider = MockDnsProvider::seed(vec![txt_record(&record_id, "_acme-challenge", value)])
        .failing_delete(&record_id);
    let plan = dns_cleanup_plan(
        42,
        "example.com",
        vec![DnsCleanupRecord {
            name: "_acme-challenge".to_string(),
            value: value.to_string(),
            record_id: record_id.clone(),
        }],
    );

    let outcome = cleanup_dns_txt_records(&provider, &plan)
        .await
        .expect("per-value provider");

    assert_eq!(outcome.errors.len(), 1);
    let message = outcome.errors[0].to_string();
    assert!(!message.contains(value), "{message}");
    assert!(!message.contains(&value[..12]), "{message}");
    assert!(message.contains("_acme-challenge"), "{message}");
    assert!(message.contains("example.com"), "{message}");
}

#[tokio::test]
async fn cleanup_workflow_deletes_exact_records_then_clears_the_receipt() {
    let provider = MockDnsProvider::seed(vec![txt_record("1", "_acme-challenge", "issued-token")]);
    let store = RecordingCleanupReceiptStore::default();
    let mut order = test_acme_order(None);
    order.status = "valid".to_string();
    let order_url = order.order_url.clone();
    let plan = dns_cleanup_plan(
        42,
        "example.com",
        vec![DnsCleanupRecord {
            name: "_acme-challenge".to_string(),
            value: "issued-token".to_string(),
            record_id: "1".to_string(),
        }],
    );

    let resolution = execute_dns_cleanup(&provider, &store, order, plan)
        .await
        .expect("cleanup workflow should persist its terminal transition");

    assert!(matches!(
        resolution,
        DnsCleanupResolution::Complete { deleted: 1 }
    ));
    assert!(provider.record_names().is_empty());
    assert!(store.saved.lock().unwrap().is_empty());
    assert_eq!(store.deleted.lock().unwrap().as_slice(), &[order_url]);
}

/// Removing the records of an order that was not issued (a failed or
/// abandoned automated run) keeps the order for the operator and drops
/// only its receipt.
#[tokio::test]
async fn cleanup_of_an_unissued_order_keeps_the_order_without_its_receipt() {
    let provider = MockDnsProvider::seed(vec![txt_record("1", "_acme-challenge", "pending-token")]);
    let store = RecordingCleanupReceiptStore::default();
    let plan = dns_cleanup_plan(
        42,
        "example.com",
        vec![DnsCleanupRecord {
            name: "_acme-challenge".to_string(),
            value: "pending-token".to_string(),
            record_id: "1".to_string(),
        }],
    );
    let mut order = test_acme_order(None);
    store_dns_cleanup_plan(&mut order, &plan).expect("store the receipt");
    assert_eq!(order.status, "pending");

    let resolution = execute_dns_cleanup(&provider, &store, order.clone(), plan)
        .await
        .expect("cleanup of a pending order succeeds");

    assert!(matches!(
        resolution,
        DnsCleanupResolution::Complete { deleted: 1 }
    ));
    assert!(provider.record_names().is_empty());
    assert!(store.deleted.lock().unwrap().is_empty());
    let saved = store.saved.lock().unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].order_url, order.order_url);
    assert_eq!(saved[0].status, "pending");
    assert_eq!(load_dns_cleanup_plan(&saved[0]).expect("decode"), None);
}

#[tokio::test]
async fn desec_acme_setup_and_cleanup_clears_exact_value_and_receipt() {
    let provider = MockDnsProvider::new().with_provider_type(DnsProviderType::DeSec);
    let store = RecordingCleanupReceiptStore::default();
    let setup_order = test_acme_order(None);
    let dns_txt_records = vec![(
        "_acme-challenge.api.example.com".to_string(),
        "subdomain-challenge-token".to_string(),
    )];

    let setup = execute_dns_setup(
        &provider,
        &store,
        setup_order,
        42,
        "example.com",
        &dns_txt_records,
    )
    .await
    .expect("deSEC DNS-01 setup should persist exact record IDs");
    assert_eq!(setup.records_created, 1);
    assert!(setup.results.iter().all(|record| record.success));
    assert_eq!(provider.record_names().len(), 1);

    let mut receipt = store
        .saved
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("setup should save a cleanup receipt");
    let plan = load_dns_cleanup_plan(&receipt)
        .expect("cleanup receipt should decode")
        .expect("cleanup plan should exist");
    // The certificate was issued, so the finished order goes with its receipt.
    receipt.status = "valid".to_string();
    let order_url = receipt.order_url.clone();

    let resolution = execute_dns_cleanup(&provider, &store, receipt, plan)
        .await
        .expect("deSEC cleanup should complete and remove the receipt");

    assert!(matches!(
        resolution,
        DnsCleanupResolution::Complete { deleted: 1 }
    ));
    assert!(provider.record_names().is_empty());
    assert_eq!(store.deleted.lock().unwrap().as_slice(), &[order_url]);
}

#[tokio::test]
async fn cleanup_workflow_persists_only_failures_then_retries_to_completion() {
    let first_provider = MockDnsProvider::seed(vec![
        txt_record("1", "_acme-challenge", "first-token"),
        txt_record("2", "_acme-challenge", "second-token"),
    ])
    .failing_delete("2");
    let store = RecordingCleanupReceiptStore::default();
    // Finalize marks the order issued before it cleans up.
    let mut order = test_acme_order(None);
    order.status = "valid".to_string();
    let plan = dns_cleanup_plan(
        42,
        "example.com",
        vec![
            DnsCleanupRecord {
                name: "_acme-challenge".to_string(),
                value: "first-token".to_string(),
                record_id: "1".to_string(),
            },
            DnsCleanupRecord {
                name: "_acme-challenge".to_string(),
                value: "second-token".to_string(),
                record_id: "2".to_string(),
            },
        ],
    );

    let first_resolution = execute_dns_cleanup(&first_provider, &store, order, plan)
        .await
        .expect("partial cleanup should save retry progress");
    assert!(matches!(
        first_resolution,
        DnsCleanupResolution::Pending { ref errors } if errors.len() == 1
    ));

    let retry_order = store
        .saved
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("partial cleanup should retain the order");
    let retry_plan = load_dns_cleanup_plan(&retry_order)
        .expect("retry receipt should decode")
        .expect("retry receipt should exist");
    assert_eq!(retry_plan.records.len(), 1);
    assert_eq!(retry_plan.records[0].record_id, "2");

    let retry_provider =
        MockDnsProvider::seed(vec![txt_record("2", "_acme-challenge", "second-token")]);
    let retry_resolution = execute_dns_cleanup(&retry_provider, &store, retry_order, retry_plan)
        .await
        .expect("retry should clear the retained receipt");

    assert!(matches!(
        retry_resolution,
        DnsCleanupResolution::Complete { deleted: 1 }
    ));
    assert!(retry_provider.record_names().is_empty());
    assert_eq!(store.deleted.lock().unwrap().len(), 1);
}

// ==================== acme_txt_record_name ====================

#[test]
fn test_acme_txt_record_name_subdomain() {
    assert_eq!(
        acme_txt_record_name("example.com", "_acme-challenge.example.com"),
        "_acme-challenge"
    );
}

#[test]
fn test_acme_txt_record_name_apex() {
    assert_eq!(acme_txt_record_name("example.com", "example.com"), "@");
}

// ==================== setup_dns_txt_records ====================

#[tokio::test]
async fn test_wildcard_batch_keeps_both_sibling_records() {
    // A wildcard order (*.example.com + example.com) publishes two TXT records
    // under the same `_acme-challenge` name, one per authorization. Cleanup must
    // not delete the first once the second is created in the same batch.
    let provider = MockDnsProvider::new();
    let dns_txt_records = vec![
        (
            "_acme-challenge.example.com".to_string(),
            "token-wildcard".to_string(),
        ),
        (
            "_acme-challenge.example.com".to_string(),
            "token-base".to_string(),
        ),
    ];

    let (results, records_created) =
        setup_dns_txt_records(&provider, "example.com", &dns_txt_records).await;

    assert_eq!(records_created, 2);
    assert!(results.iter().all(|r| r.success));

    let remaining = provider.record_names();
    assert_eq!(remaining.len(), 2);
    assert!(remaining.iter().any(|(_, v)| v == "token-wildcard"));
    assert!(remaining.iter().any(|(_, v)| v == "token-base"));
}

#[tokio::test]
async fn setup_captures_exact_provider_record_ids_for_cleanup() {
    let provider = MockDnsProvider::new();
    let dns_txt_records = vec![
        (
            "_acme-challenge.example.com".to_string(),
            "token-wildcard".to_string(),
        ),
        (
            "_acme-challenge.example.com".to_string(),
            "token-base".to_string(),
        ),
    ];

    let outcome =
        setup_dns_txt_records_with_cleanup(&provider, "example.com", &dns_txt_records, &[]).await;

    assert_eq!(outcome.records_created, 2);
    assert_eq!(outcome.cleanup_records.len(), 2);
    assert_eq!(outcome.cleanup_records[0].record_id, "1");
    assert_eq!(outcome.cleanup_records[0].value, "token-wildcard");
    assert_eq!(outcome.cleanup_records[1].record_id, "2");
    assert_eq!(outcome.cleanup_records[1].value, "token-base");
}

#[tokio::test]
async fn setup_workflow_persists_intent_before_replacing_it_with_exact_ids() {
    let provider = MockDnsProvider::new();
    let store = RecordingCleanupReceiptStore::default();
    let records = vec![
        (
            "_acme-challenge.example.com".to_string(),
            "token-wildcard".to_string(),
        ),
        (
            "_acme-challenge.example.com".to_string(),
            "token-base".to_string(),
        ),
    ];

    let outcome = execute_dns_setup(
        &provider,
        &store,
        test_acme_order(None),
        42,
        "example.com",
        &records,
    )
    .await
    .expect("setup should persist both lifecycle transitions");

    assert_eq!(outcome.records_created, 2);
    let saved = store.saved.lock().unwrap();
    assert_eq!(saved.len(), 2);
    let intent = load_dns_cleanup_plan(&saved[0])
        .expect("intent should decode")
        .expect("intent should exist");
    assert_eq!(intent.records.len(), 2);
    assert!(intent
        .records
        .iter()
        .all(|record| record.record_id.is_empty()));
    let exact = load_dns_cleanup_plan(&saved[1])
        .expect("exact receipt should decode")
        .expect("exact receipt should exist");
    assert_eq!(
        exact
            .records
            .iter()
            .map(|record| record.record_id.as_str())
            .collect::<Vec<_>>(),
        vec!["1", "2"]
    );
}

#[tokio::test]
async fn setup_workflow_does_not_mutate_dns_when_intent_save_fails() {
    let provider = MockDnsProvider::new();
    let store = RecordingCleanupReceiptStore {
        fail_save: true,
        ..Default::default()
    };
    let records = vec![(
        "_acme-challenge.example.com".to_string(),
        "must-not-be-created".to_string(),
    )];

    let error = execute_dns_setup(
        &provider,
        &store,
        test_acme_order(None),
        42,
        "example.com",
        &records,
    )
    .await
    .expect_err("intent persistence failure must stop before DNS mutation");

    assert!(matches!(error, DnsSetupProgressError::IntentSave { .. }));
    assert!(!error.records_may_have_changed());
    assert!(provider.record_names().is_empty());
}

/// Azure, Google Cloud DNS and Route 53 keep every TXT value at a name as
/// one record set. A value there can be the wildcard's order's, or another
/// ACME client's: setup neither removes it nor claims to have published
/// next to it, whether or not the receipt names an earlier value.
#[tokio::test]
async fn setup_never_removes_a_value_from_a_shared_record_set() {
    for provider_type in [
        DnsProviderType::Azure,
        DnsProviderType::Gcp,
        DnsProviderType::Route53,
    ] {
        for listed in [false, true] {
            let provider = MockDnsProvider::seed(vec![
                txt_record("_acme-challenge::TXT", "_acme-challenge", "sibling-token"),
                txt_record("3", "www", "unrelated"),
            ])
            .with_provider_type(provider_type)
            .keeping_one_record_set_per_name();
            let previous = DnsCleanupRecord {
                name: "_acme-challenge".to_string(),
                value: "this-order-token".to_string(),
                record_id: String::new(),
            };
            let previous = if listed { vec![previous] } else { vec![] };

            let outcome = setup_dns_txt_records_with_cleanup(
                &provider,
                "example.com",
                &[(
                    "_acme-challenge.example.com".to_string(),
                    "this-order-token".to_string(),
                )],
                &previous,
            )
            .await;

            assert_eq!(outcome.records_created, 0, "{provider_type}");
            assert!(!outcome.results[0].success);
            let why = &outcome.results[0].message;
            assert!(why.contains("already has another TXT value"), "{why}");
            assert!(!why.contains("this-order-token"), "{why}");
            assert!(outcome.created.is_empty());
            assert_eq!(outcome.cleanup_records, previous);
            assert_eq!(
                provider.record_names(),
                [
                    ("_acme-challenge".to_string(), "sibling-token".to_string()),
                    ("www".to_string(), "unrelated".to_string()),
                ]
            );
        }
    }
}

/// Setting the same order up twice there succeeds without a second write,
/// also at a provider that would store the value twice.
#[tokio::test]
async fn setup_run_again_on_a_shared_record_set_changes_nothing() {
    for provider_type in [DnsProviderType::Azure, DnsProviderType::Namecheap] {
        let provider = MockDnsProvider::new().with_provider_type(provider_type);
        let store = RecordingCleanupReceiptStore::default();
        let records = [(
            "_acme-challenge.example.com".to_string(),
            "this-order-token".to_string(),
        )];
        let mut order = test_acme_order(None);
        for _ in 0..2 {
            let outcome = execute_dns_setup(&provider, &store, order, 42, "example.com", &records)
                .await
                .expect("setup");
            assert_eq!(outcome.records_created, 1, "{:?}", outcome.results);
            order = store.saved.lock().unwrap().last().expect("saved").clone();
            let receipt = load_dns_cleanup_plan(&order).expect("decode");
            assert_eq!(receipt.expect("a receipt").records.len(), 1);
        }
        assert_eq!(provider.record_names().len(), 1, "{provider_type}");
    }
}

/// The operator adds the value next to another one by hand, as a refused
/// setup says, and sets up again. Temps has nothing of its own there, so
/// no receipt is left asking for a cleanup nobody can finish.
#[tokio::test]
async fn a_value_the_operator_added_leaves_nothing_to_clean_up() {
    let provider = MockDnsProvider::seed(vec![
        txt_record("_acme-challenge::TXT", "_acme-challenge", "sibling-token"),
        txt_record(
            "_acme-challenge::TXT",
            "_acme-challenge",
            "this-order-token",
        ),
    ])
    .with_provider_type(DnsProviderType::Route53)
    .keeping_one_record_set_per_name();
    let store = RecordingCleanupReceiptStore::default();

    let outcome = execute_dns_setup(
        &provider,
        &store,
        test_acme_order(None),
        42,
        "example.com",
        &[(
            "_acme-challenge.example.com".to_string(),
            "this-order-token".to_string(),
        )],
    )
    .await
    .expect("setup");

    assert_eq!(outcome.records_created, 1, "{:?}", outcome.results);
    let order = store.saved.lock().unwrap().last().expect("saved").clone();
    assert_eq!(load_dns_cleanup_plan(&order).expect("decode"), None);
    assert_eq!(provider.record_names().len(), 2);
}

/// Receipts that list nothing were stored before; retrying the cleanup of
/// one finishes instead of asking for manual work.
#[tokio::test]
async fn an_empty_receipt_needs_no_manual_cleanup() {
    let provider = MockDnsProvider::new().with_provider_type(DnsProviderType::Route53);
    let store = RecordingCleanupReceiptStore::default();
    let mut order = test_acme_order(None);
    order.status = "valid".to_string();
    let order_url = order.order_url.clone();

    let resolution = execute_dns_cleanup(
        &provider,
        &store,
        order,
        dns_cleanup_plan(42, "example.com", vec![]),
    )
    .await
    .expect("cleanup");

    assert!(
        matches!(resolution, DnsCleanupResolution::Complete { deleted: 0 }),
        "{resolution:?}"
    );
    assert_eq!(store.deleted.lock().unwrap().as_slice(), &[order_url]);
}

/// The order cannot be read again after the provider refused everything:
/// the error says how many records there are, not that they were created.
#[tokio::test]
async fn an_unconfirmed_setup_says_how_many_records_there_are() {
    let store = RecordingCleanupReceiptStore {
        fail_read_after_saves: Some(2),
        ..Default::default()
    };

    let error = execute_dns_setup(
        &MockDnsProvider::new().refusing_creates_as_conflicts(),
        &store,
        test_acme_order(None),
        42,
        "example.com",
        &[(
            "_acme-challenge.example.com".to_string(),
            "this-order-token".to_string(),
        )],
    )
    .await
    .expect_err("whether the order is still open is unknown");

    assert!(
        matches!(
            error,
            DnsSetupProgressError::OrderUnread {
                created: 0,
                asked: 1,
                ..
            }
        ),
        "{error:?}"
    );
    assert!(error.to_string().contains("0 of 1"), "{error}");
}

/// `example.com` and `*.example.com` are separate domains whose orders
/// share `_acme-challenge.example.com`, and an operator may publish
/// their own value there. Setting up one order never removes them.
#[tokio::test]
async fn setup_keeps_txt_values_the_order_does_not_own() {
    let provider = MockDnsProvider::seed(vec![
        txt_record("1", "_acme-challenge", "sibling-order-token"),
        txt_record("2", "_acme-challenge", "operator-token"),
    ]);
    let store = RecordingCleanupReceiptStore::default();
    let records = vec![(
        "_acme-challenge.example.com".to_string(),
        "this-order-token".to_string(),
    )];

    let outcome = execute_dns_setup(
        &provider,
        &store,
        test_acme_order(None),
        42,
        "example.com",
        &records,
    )
    .await
    .expect("setup saves its receipt");

    assert_eq!(outcome.records_created, 1);
    let mut values: Vec<String> = provider
        .record_names()
        .into_iter()
        .map(|(_, value)| value)
        .collect();
    values.sort();
    assert_eq!(
        values,
        vec!["operator-token", "sibling-order-token", "this-order-token"]
    );
    let saved = store.saved.lock().unwrap();
    let receipt = load_dns_cleanup_plan(saved.last().expect("a receipt is saved"))
        .expect("decode")
        .expect("the receipt exists");
    assert_eq!(
        receipt
            .records
            .iter()
            .map(|record| (record.value.as_str(), record.record_id.as_str()))
            .collect::<Vec<_>>(),
        vec![("this-order-token", "1")],
        "only what this order created is claimed"
    );
}

/// Retrying setup for the same order publishes the same values. The
/// provider refuses the duplicate; the record the receipt already names
/// is the one published, and it stays claimed for cleanup.
#[tokio::test]
async fn a_retried_setup_keeps_the_records_its_receipt_already_names() {
    let provider = MockDnsProvider::new().refusing_duplicate_values();
    let store = RecordingCleanupReceiptStore::default();
    let records = vec![
        (
            "_acme-challenge.example.com".to_string(),
            "token-wildcard".to_string(),
        ),
        (
            "_acme-challenge.example.com".to_string(),
            "token-base".to_string(),
        ),
    ];
    execute_dns_setup(
        &provider,
        &store,
        test_acme_order(None),
        42,
        "example.com",
        &records,
    )
    .await
    .expect("the first setup saves its receipt");
    let first = store
        .saved
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("a receipt is saved");

    let retry = execute_dns_setup(&provider, &store, first, 42, "example.com", &records)
        .await
        .expect("the retry saves its receipt");

    assert_eq!(retry.records_created, 2);
    assert!(retry.results.iter().all(|result| result.success));
    assert_eq!(provider.record_names().len(), 2, "no value is duplicated");
    let saved = store.saved.lock().unwrap();
    let receipt = load_dns_cleanup_plan(saved.last().expect("a receipt is saved"))
        .expect("decode")
        .expect("the receipt exists");
    assert_eq!(
        receipt
            .records
            .iter()
            .map(|record| (record.value.as_str(), record.record_id.as_str()))
            .collect::<Vec<_>>(),
        vec![("token-wildcard", "1"), ("token-base", "2")]
    );
}

/// Keeps the order it was last given, as the database does.
struct StoredOrder(Mutex<crate::tls::models::AcmeOrder>);

#[async_trait::async_trait]
impl DnsCleanupReceiptStore for StoredOrder {
    async fn save_cleanup_order(
        &self,
        order: crate::tls::models::AcmeOrder,
        _expected: Option<&serde_json::Value>,
    ) -> Result<(), ReceiptWriteError> {
        *self.0.lock().unwrap() = order;
        // Let a concurrent setup run between this save and the next step.
        tokio::task::yield_now().await;
        Ok(())
    }

    async fn delete_cleanup_order(
        &self,
        _order: &crate::tls::models::AcmeOrder,
        _expected: Option<&serde_json::Value>,
    ) -> Result<(), ReceiptWriteError> {
        Ok(())
    }

    async fn current_domain_order(
        &self,
        _domain_id: i32,
    ) -> Result<Option<crate::tls::models::AcmeOrder>, RepositoryError> {
        Ok(Some(self.0.lock().unwrap().clone()))
    }
}

/// The database's order when a certificate is imported once
/// `ends_after` receipts were saved: receipts are still stored, and the
/// order reads as invalid from then on.
struct OrderEndedByImport {
    order: Mutex<crate::tls::models::AcmeOrder>,
    saves: AtomicU32,
    ends_after: u32,
}

#[async_trait::async_trait]
impl DnsCleanupReceiptStore for OrderEndedByImport {
    async fn save_cleanup_order(
        &self,
        order: crate::tls::models::AcmeOrder,
        _expected: Option<&serde_json::Value>,
    ) -> Result<(), ReceiptWriteError> {
        self.order.lock().unwrap().authorizations = order.authorizations;
        self.saves.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn delete_cleanup_order(
        &self,
        _order: &crate::tls::models::AcmeOrder,
        _expected: Option<&serde_json::Value>,
    ) -> Result<(), ReceiptWriteError> {
        Ok(())
    }

    async fn current_domain_order(
        &self,
        _domain_id: i32,
    ) -> Result<Option<crate::tls::models::AcmeOrder>, RepositoryError> {
        let mut order = self.order.lock().unwrap().clone();
        if self.saves.load(Ordering::SeqCst) >= self.ends_after {
            order.status = "invalid".to_string();
            order.error = Some("a certificate was imported".to_string());
        }
        Ok(Some(order))
    }
}

/// An order an import ended can never be finalized, so its records are
/// not created; when it ends while they are being created they go again,
/// and another record at the same name stays. Either way the operator is
/// told to start a new order, never that this one is ready.
#[tokio::test]
async fn setup_leaves_no_records_for_an_order_an_import_ended() {
    let name = "_acme-challenge.example.com";
    let records = vec![(name.to_string(), "token-obsolete".to_string())];
    for (ends_after, expected) in [
        (0, EndedOrderRecords::NotCreated),
        (1, EndedOrderRecords::Removed),
    ] {
        let provider = MockDnsProvider::new();
        let neighbour = vec![(name.to_string(), "token-of-another".to_string())];
        setup_dns_txt_records_with_cleanup(&provider, "example.com", &neighbour, &[]).await;
        let created_before = provider.next_id.load(Ordering::SeqCst);
        let store = OrderEndedByImport {
            order: Mutex::new(test_acme_order(None)),
            saves: AtomicU32::new(0),
            ends_after,
        };
        let error = execute_dns_setup(
            &provider,
            &store,
            test_acme_order(None),
            42,
            "example.com",
            &records,
        )
        .await
        .expect_err("the order cannot be finalized");
        assert!(
            matches!(&error, DnsSetupProgressError::OrderEnded { records, .. }
                    if *records == expected),
            "{error:?}"
        );
        assert!(!error.records_may_have_changed());
        assert_eq!(error.changed_dns(), ends_after == 1);
        assert_eq!(provider.record_names().len(), 1, "the neighbour's only");
        assert_eq!(
            provider.next_id.load(Ordering::SeqCst) > created_before,
            ends_after == 1
        );
        assert!(load_dns_cleanup_plan(&store.order.lock().unwrap())
            .expect("decode")
            .is_none());
        let problem = Problem::from(error.into_domain_error("example.com"));
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
    }
}

/// The database when something happens to the order right after the
/// records it was set up with were saved with their IDs.
struct AfterSetup {
    order: Mutex<crate::tls::models::AcmeOrder>,
    saves: AtomicU32,
    then: Then,
}

enum Then {
    Cancelled,
    /// A newer order took its place, and its receipt.
    Replaced,
    /// The same, but before the IDs were saved.
    ReplacedBeforeIds,
    Unreadable,
}

impl AfterSetup {
    /// Whether the order is over once `saves` receipts were saved.
    fn over(&self, saves: u32) -> bool {
        let after = match self.then {
            Then::ReplacedBeforeIds => 1,
            _ => 2,
        };
        saves >= after
    }
}

const REPLACEMENT: &str = "https://acme.example.test/order/replacement";

#[async_trait]
impl DnsCleanupReceiptStore for AfterSetup {
    async fn save_cleanup_order(
        &self,
        order: crate::tls::models::AcmeOrder,
        expected: Option<&serde_json::Value>,
    ) -> Result<(), ReceiptWriteError> {
        let saves = self.saves.load(Ordering::SeqCst);
        let mut stored = self.order.lock().unwrap();
        if order.order_url != REPLACEMENT && self.over(saves) {
            return Err(ReceiptWriteError::OrderGone {
                order_url: order.order_url,
                domain_id: order.domain_id,
            });
        }
        if expected.is_some() {
            assert_eq!(expected, stored.authorizations.as_ref());
        }
        stored.authorizations = order.authorizations;
        self.saves.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn delete_cleanup_order(
        &self,
        _order: &crate::tls::models::AcmeOrder,
        _expected: Option<&serde_json::Value>,
    ) -> Result<(), ReceiptWriteError> {
        Ok(())
    }

    async fn current_domain_order(
        &self,
        _domain_id: i32,
    ) -> Result<Option<crate::tls::models::AcmeOrder>, RepositoryError> {
        let mut order = self.order.lock().unwrap().clone();
        if !self.over(self.saves.load(Ordering::SeqCst)) {
            return Ok(Some(order));
        }
        match self.then {
            Then::Cancelled => Ok(None),
            Then::Replaced | Then::ReplacedBeforeIds => {
                order.order_url = REPLACEMENT.to_string();
                Ok(Some(order))
            }
            Then::Unreadable => Err(RepositoryError::Database("connection reset".to_string())),
        }
    }
}

/// Setup only says an order is ready to finalize when it read it again as
/// open. One cancelled leaves no records, the records of one replaced are
/// the replacement's to remove, with their IDs, and when it cannot be
/// read the records and their receipt stay. A neighbour's record at the
/// same name always does.
#[tokio::test]
async fn setup_reports_an_order_ready_only_when_it_is_still_open() {
    let name = "_acme-challenge.example.com";
    let records = vec![(name.to_string(), "token-mine".to_string())];
    for (then, status, kept) in [
        (Then::Cancelled, StatusCode::CONFLICT, false),
        (Then::Replaced, StatusCode::CONFLICT, true),
        (Then::ReplacedBeforeIds, StatusCode::CONFLICT, true),
        (Then::Unreadable, StatusCode::INTERNAL_SERVER_ERROR, true),
    ] {
        let provider = MockDnsProvider::new();
        let neighbour = vec![(name.to_string(), "token-of-another".to_string())];
        setup_dns_txt_records_with_cleanup(&provider, "example.com", &neighbour, &[]).await;
        let store = AfterSetup {
            order: Mutex::new(test_acme_order(None)),
            saves: AtomicU32::new(0),
            then,
        };

        let error = execute_dns_setup(
            &provider,
            &store,
            test_acme_order(None),
            42,
            "example.com",
            &records,
        )
        .await
        .expect_err("the order is not known to be open");

        let left: Vec<_> = provider
            .record_names()
            .into_iter()
            .map(|(_, value)| value)
            .collect();
        let mut expected = vec!["token-of-another".to_string()];
        if kept {
            expected.push("token-mine".to_string());
            let plan = load_dns_cleanup_plan(&store.order.lock().unwrap())
                .expect("decode")
                .expect("the records are listed");
            assert_eq!(plan.records.len(), 1, "{plan:?}");
            assert_eq!(plan.records[0].value, "token-mine");
            assert!(!plan.records[0].record_id.is_empty(), "{plan:?}");
        }
        assert_eq!(left, expected, "{error:?}");
        assert_eq!(
            error.order_is_over(),
            status == StatusCode::CONFLICT,
            "{error:?}"
        );
        assert_eq!(error.changed_dns(), error.order_is_over());
        let problem = Problem::from(error.into_domain_error("example.com"));
        assert_eq!(problem.status_code, status);
    }
}

/// A receipt takes over the IDs of the records it lists without any, and
/// never those of a record it does not list, or of another zone.
#[test]
fn a_receipt_only_takes_the_ids_of_records_it_lists() {
    let plan = |records: &[(&str, &str)]| {
        dns_cleanup_plan(
            42,
            "example.com",
            records
                .iter()
                .map(|(value, record_id)| DnsCleanupRecord {
                    name: "_acme-challenge".to_string(),
                    value: value.to_string(),
                    record_id: record_id.to_string(),
                })
                .collect(),
        )
    };
    let listed = plan(&[("old", "1"), ("a", ""), ("b", "3")]);
    assert_eq!(
        receipt_with_ids(&listed, &plan(&[("a", "2"), ("b", "3")])),
        Some(plan(&[("old", "1"), ("a", "2"), ("b", "3")]))
    );
    // One created again under another ID: both may exist.
    assert_eq!(
        receipt_with_ids(&listed, &plan(&[("b", "4")])),
        Some(plan(&[("old", "1"), ("a", ""), ("b", "3"), ("b", "4")]))
    );
    assert_eq!(
        receipt_with_ids(&listed, &plan(&[("a", "")])),
        Some(listed.clone())
    );
    assert_eq!(receipt_with_ids(&listed, &plan(&[("c", "5")])), None);
    let elsewhere = DnsCleanupPlan {
        zone: "example.org".to_string(),
        ..plan(&[("a", "2")])
    };
    assert_eq!(receipt_with_ids(&listed, &elsewhere), None);
}

/// Setting up DNS again for an order that already gave its certificate,
/// kept because its records could not be removed: the way on is to
/// finalize it again, which removes them, not to order another one.
#[tokio::test]
async fn setup_of_an_issued_order_points_at_finishing_its_cleanup() {
    let provider = MockDnsProvider::new();
    let mut order = test_acme_order(None);
    order.status = "valid".to_string();
    let store = StoredOrder(Mutex::new(order.clone()));
    let records = vec![(
        "_acme-challenge.example.com".to_string(),
        "token".to_string(),
    )];

    let error = execute_dns_setup(&provider, &store, order, 42, "example.com", &records)
        .await
        .expect_err("there is nothing to validate");

    assert!(error.order_is_over());
    assert!(!error.changed_dns());
    assert!(provider.record_names().is_empty());
    let problem = Problem::from(error.into_domain_error("example.com"));
    assert_eq!(problem.status_code, StatusCode::CONFLICT);
    let detail = problem.body.get("detail").and_then(|d| d.as_str());
    let detail = detail.expect("a detail");
    assert!(detail.contains("/order/finalize"), "{detail}");
    assert!(detail.contains("no other certificate"), "{detail}");
    assert!(!detail.contains("Start a new order"), "{detail}");
}

/// The background completion and a `setup-dns` request can publish the
/// same order at once, the second having read it before the first saved
/// anything. Every record keeps its provider ID, so cleanup removes them
/// all instead of asking for manual work after the certificate is issued.
#[tokio::test]
async fn concurrent_setups_of_one_order_keep_every_record_id() {
    let records = vec![
        (
            "_acme-challenge.example.com".to_string(),
            "token-wildcard".to_string(),
        ),
        (
            "_acme-challenge.example.com".to_string(),
            "token-base".to_string(),
        ),
    ];
    for provider in [
        MockDnsProvider::new(),
        MockDnsProvider::new().refusing_duplicate_values(),
    ] {
        let order = test_acme_order(None);
        let store = StoredOrder(Mutex::new(order.clone()));
        let setup = || {
            execute_dns_setup(
                &provider,
                &store,
                order.clone(),
                42,
                "example.com",
                &records,
            )
        };
        let (first, second) = tokio::join!(setup(), setup());
        assert_eq!(first.expect("first setup").records_created, 2);
        assert_eq!(second.expect("second setup").records_created, 2);

        let saved = store.0.lock().unwrap().clone();
        let plan = load_dns_cleanup_plan(&saved)
            .expect("decode")
            .expect("the receipt exists");
        assert!(
            plan.records
                .iter()
                .all(|record| !record.record_id.is_empty()),
            "{:?}",
            plan.records
        );
        assert!(matches!(
            execute_dns_cleanup(&provider, &store, saved, plan).await,
            Ok(DnsCleanupResolution::Complete { .. })
        ));
        assert!(provider.record_names().is_empty(), "nothing is left behind");
    }
}

/// An order cancelled while its records were being created can keep no
/// receipt, so the records it created are removed again.
#[tokio::test]
async fn a_setup_whose_order_was_cancelled_removes_what_it_created() {
    let provider = MockDnsProvider::seed(vec![txt_record(
        "100",
        "_acme-challenge",
        "sibling-order-token",
    )]);
    let store = RecordingCleanupReceiptStore {
        order_gone_after_saves: Some(1),
        ..Default::default()
    };
    let records = vec![(
        "_acme-challenge.example.com".to_string(),
        "cancelled-order-token".to_string(),
    )];

    let error = execute_dns_setup(
        &provider,
        &store,
        test_acme_order(None),
        42,
        "example.com",
        &records,
    )
    .await
    .expect_err("a cancelled order keeps no receipt");

    assert!(
        matches!(
            error,
            DnsSetupProgressError::OrderCancelled {
                removed: 1,
                left: 0,
                ..
            }
        ),
        "{error:?}"
    );
    assert!(!error.records_may_have_changed());
    assert_eq!(
        provider.record_names(),
        vec![(
            "_acme-challenge".to_string(),
            "sibling-order-token".to_string()
        )]
    );
}

/// An order that replaced this one with a receipt naming this run's
/// record (copied after the intent was saved) took it over, so the
/// record stays for that order's cleanup.
fn replacement_naming(records: &[(&str, &str)]) -> crate::tls::models::AcmeOrder {
    let mut replacement = test_acme_order(None);
    replacement.order_url = "https://acme.example.test/order/12".to_string();
    store_dns_cleanup_plan(
        &mut replacement,
        &dns_cleanup_plan(
            42,
            "example.com",
            records
                .iter()
                .map(|(name, value)| DnsCleanupRecord {
                    name: name.to_string(),
                    value: value.to_string(),
                    record_id: String::new(),
                })
                .collect(),
        ),
    )
    .expect("store the replacement's receipt");
    replacement
}

#[tokio::test]
async fn a_setup_whose_order_was_replaced_leaves_its_records_to_the_replacement() {
    let provider = MockDnsProvider::new();
    let store = RecordingCleanupReceiptStore {
        order_gone_after_saves: Some(1),
        current_order: Some(replacement_naming(&[(
            "_acme-challenge",
            "replaced-order-token",
        )])),
        ..Default::default()
    };
    let records = vec![(
        "_acme-challenge.example.com".to_string(),
        "replaced-order-token".to_string(),
    )];

    let error = execute_dns_setup(
        &provider,
        &store,
        test_acme_order(None),
        42,
        "example.com",
        &records,
    )
    .await
    .expect_err("the replaced order keeps no receipt");

    assert!(
        matches!(
            error,
            DnsSetupProgressError::ReceiptSave {
                source: ReceiptWriteError::OrderGone { .. }
            }
        ),
        "{error:?}"
    );
    assert!(error.records_may_have_changed());
    assert_eq!(provider.record_names().len(), 1);
}

/// A replacement that read the receipt before this run saved its intent
/// does not name the record: no order would ever remove it, so it goes.
#[tokio::test]
async fn a_setup_replaced_before_its_intent_was_copied_removes_what_it_created() {
    let provider = MockDnsProvider::new();
    let store = RecordingCleanupReceiptStore {
        order_gone_after_saves: Some(1),
        current_order: Some(replacement_naming(&[])),
        ..Default::default()
    };
    let records = vec![(
        "_acme-challenge.example.com".to_string(),
        "replaced-order-token".to_string(),
    )];

    let error = execute_dns_setup(
        &provider,
        &store,
        test_acme_order(None),
        42,
        "example.com",
        &records,
    )
    .await
    .expect_err("the replaced order keeps no receipt");

    assert!(
        matches!(
            error,
            DnsSetupProgressError::OrderCancelled {
                removed: 1,
                left: 0,
                ..
            }
        ),
        "{error:?}"
    );
    assert!(provider.record_names().is_empty());
}

/// PowerDNS derives a record's ID from its value, so a record created
/// again can carry an ID the earlier receipt already named. It is still
/// this run's to remove when the order is cancelled.
#[tokio::test]
async fn a_cancelled_setup_removes_a_record_recreated_under_a_named_id() {
    let provider = MockDnsProvider::new();
    let mut order = test_acme_order(None);
    store_dns_cleanup_plan(
        &mut order,
        &dns_cleanup_plan(
            42,
            "example.com",
            vec![DnsCleanupRecord {
                name: "_acme-challenge".to_string(),
                value: "recreated-token".to_string(),
                record_id: "1".to_string(),
            }],
        ),
    )
    .expect("store the earlier receipt");
    let store = RecordingCleanupReceiptStore {
        order_gone_after_saves: Some(1),
        ..Default::default()
    };
    let records = vec![(
        "_acme-challenge.example.com".to_string(),
        "recreated-token".to_string(),
    )];

    let error = execute_dns_setup(&provider, &store, order, 42, "example.com", &records)
        .await
        .expect_err("a cancelled order keeps no receipt");

    assert!(
        matches!(
            error,
            DnsSetupProgressError::OrderCancelled { removed: 1, .. }
        ),
        "{error:?}"
    );
    assert!(provider.record_names().is_empty());
}

/// Pebble's delete clears every value at the name, a sibling order's
/// too, so a cancelled setup leaves its record for manual removal.
#[tokio::test]
async fn a_cancelled_setup_on_pebble_keeps_a_sibling_orders_value() {
    let provider = MockDnsProvider::seed(vec![txt_record(
        "100",
        "_acme-challenge",
        "sibling-order-token",
    )])
    .with_provider_type(DnsProviderType::Pebble);
    let store = RecordingCleanupReceiptStore {
        order_gone_after_saves: Some(1),
        ..Default::default()
    };
    let records = vec![(
        "_acme-challenge.example.com".to_string(),
        "cancelled-order-token".to_string(),
    )];

    let error = execute_dns_setup(
        &provider,
        &store,
        test_acme_order(None),
        42,
        "example.com",
        &records,
    )
    .await
    .expect_err("a cancelled order keeps no receipt");

    assert!(
        matches!(
            error,
            DnsSetupProgressError::OrderCancelled {
                removed: 0,
                left: 1,
                ..
            }
        ),
        "{error:?}"
    );
    assert!(provider
        .record_names()
        .iter()
        .any(|(_, value)| value == "sibling-order-token"));
}

#[tokio::test]
async fn a_failed_create_never_reports_the_challenge_value() {
    struct EchoingProvider(MockDnsProvider);

    #[async_trait]
    impl DnsProvider for EchoingProvider {
        fn provider_type(&self) -> DnsProviderType {
            self.0.provider_type()
        }
        fn capabilities(&self) -> DnsProviderCapabilities {
            self.0.capabilities()
        }
        async fn test_connection(&self) -> Result<bool, DnsError> {
            Ok(true)
        }
        async fn list_zones(&self) -> Result<Vec<DnsZone>, DnsError> {
            Ok(vec![])
        }
        async fn get_zone(&self, _domain: &str) -> Result<Option<DnsZone>, DnsError> {
            Ok(None)
        }
        async fn list_records(&self, domain: &str) -> Result<Vec<DnsRecord>, DnsError> {
            self.0.list_records(domain).await
        }
        async fn get_record(
            &self,
            domain: &str,
            name: &str,
            record_type: DnsRecordType,
        ) -> Result<Option<DnsRecord>, DnsError> {
            self.0.get_record(domain, name, record_type).await
        }
        async fn create_record(
            &self,
            _domain: &str,
            request: DnsRecordRequest,
        ) -> Result<DnsRecord, DnsError> {
            // Quotes the submitted value, as some provider errors do.
            Err(DnsError::ApiError(format!(
                "invalid content {}",
                request.content.to_value_string()
            )))
        }
        async fn update_record(
            &self,
            domain: &str,
            record_id: &str,
            request: DnsRecordRequest,
        ) -> Result<DnsRecord, DnsError> {
            self.0.update_record(domain, record_id, request).await
        }
        async fn delete_record(&self, domain: &str, record_id: &str) -> Result<(), DnsError> {
            self.0.delete_record(domain, record_id).await
        }
    }

    let value = "c3ludGhldGljLWFjbWUtcHJvb2YtdmFsdWUtZm9yLXRlc3Q";
    let (results, created) = setup_dns_txt_records(
        &EchoingProvider(MockDnsProvider::new()),
        "example.com",
        &[("_acme-challenge.example.com".to_string(), value.to_string())],
    )
    .await;

    assert_eq!(created, 0);
    assert!(!results[0].success);
    assert!(
        !results[0].message.contains(value),
        "{}",
        results[0].message
    );
    assert!(results[0].message.contains("[REDACTED]"));
}

struct TestAutomationGate {
    decision: Result<temps_core::DnsAutomationDecision, String>,
}

struct PanicAutomationGate;

#[async_trait]
impl temps_core::DnsAutomationGate for PanicAutomationGate {
    async fn authorize(
        &self,
        _request: &temps_core::DnsAutomationRequest,
    ) -> Result<temps_core::DnsAutomationDecision, temps_core::DnsAutomationError> {
        panic!("invalid requests must be rejected before the authorization gate")
    }
}

#[async_trait]
impl temps_core::DnsAutomationGate for TestAutomationGate {
    async fn authorize(
        &self,
        request: &temps_core::DnsAutomationRequest,
    ) -> Result<temps_core::DnsAutomationDecision, temps_core::DnsAutomationError> {
        self.decision.clone().map_err(|reason| {
            temps_core::DnsAutomationError::policy_evaluation_failed(request, reason)
        })
    }
}

fn automation_request(records: &[(String, String)]) -> temps_core::DnsAutomationRequest {
    temps_core::DnsAutomationRequest {
        purpose: temps_core::DnsAutomationPurpose::AcmeDns01,
        domain: "*.example.com".to_string(),
        zone: "example.com".to_string(),
        provider_id: 7,
        provider_name: "test".to_string(),
        mutations: records
            .iter()
            .map(|(name, value)| temps_core::DnsAutomationMutation {
                record_type: "TXT".to_string(),
                name: name.clone(),
                value: value.clone(),
            })
            .collect(),
    }
}

#[tokio::test]
async fn denied_automation_does_not_touch_provider() {
    let provider = MockDnsProvider::seed(vec![txt_record("1", "_acme-challenge", "stale")]);
    let records = vec![(
        "_acme-challenge.example.com".to_string(),
        "fresh".to_string(),
    )];
    let result = authorize_dns_automation_request(
        &TestAutomationGate {
            decision: Ok(temps_core::DnsAutomationDecision::Deny {
                reason: "fresh".to_string(),
            }),
        },
        &automation_request(&records),
        7,
    )
    .await;

    assert!(matches!(
        result,
        DnsAutomationAuthorization::Denied(reason)
            if reason == "automation policy denied the request" && !reason.contains("fresh")
    ));
    assert_eq!(
        provider.record_names(),
        vec![("_acme-challenge".to_string(), "stale".to_string())]
    );
}

#[tokio::test]
async fn authorization_error_does_not_touch_provider() {
    let provider = MockDnsProvider::seed(vec![txt_record("1", "_acme-challenge", "stale")]);
    let records = vec![(
        "_acme-challenge.example.com".to_string(),
        "fresh".to_string(),
    )];
    let result = authorize_dns_automation_request(
        &TestAutomationGate {
            decision: Err("fresh".to_string()),
        },
        &automation_request(&records),
        7,
    )
    .await;

    assert!(matches!(
        result,
        DnsAutomationAuthorization::AuthorizationError(reason)
            if reason == "automation policy evaluation failed" && !reason.contains("fresh")
    ));
    assert_eq!(provider.record_names().len(), 1);
}

#[tokio::test]
async fn invalid_automation_requests_do_not_touch_gate_or_provider() {
    let invalid_cases = [
        automation_request(&[]),
        automation_request(&[("_acme-challenge.example.com".to_string(), " ".to_string())]),
        automation_request(&[(
            "_acme-challenge.attacker.example".to_string(),
            "token".to_string(),
        )]),
    ];

    for request in invalid_cases {
        let provider = MockDnsProvider::seed(vec![txt_record("1", "_acme-challenge", "stale")]);
        let result = authorize_dns_automation_request(&PanicAutomationGate, &request, 7).await;

        assert!(matches!(result, DnsAutomationAuthorization::Denied(_)));
        assert_eq!(
            provider.record_names(),
            vec![("_acme-challenge".to_string(), "stale".to_string())]
        );
    }
}

#[tokio::test]
async fn provider_identity_mismatch_does_not_touch_gate_or_provider() {
    let provider = MockDnsProvider::new();
    let request = automation_request(&[(
        "_acme-challenge.example.com".to_string(),
        "token".to_string(),
    )]);

    let result = authorize_dns_automation_request(&PanicAutomationGate, &request, 99).await;

    assert!(matches!(result, DnsAutomationAuthorization::Denied(_)));
    assert!(provider.record_names().is_empty());
}

#[tokio::test]
async fn allowed_automation_replaces_only_acme_txt_records() {
    let provider = MockDnsProvider::seed(vec![
        txt_record("1", "_acme-challenge", "stale"),
        txt_record("2", "www", "unrelated"),
    ]);
    let records = vec![(
        "_acme-challenge.example.com".to_string(),
        "fresh".to_string(),
    )];
    let authorization = authorize_dns_automation_request(
        &TestAutomationGate {
            decision: Ok(temps_core::DnsAutomationDecision::Allow),
        },
        &automation_request(&records),
        7,
    )
    .await;
    assert!(matches!(authorization, DnsAutomationAuthorization::Allowed));
    let (results, records_created) =
        setup_dns_txt_records(&provider, "example.com", &records).await;
    assert_eq!(records_created, 1);
    assert!(results.iter().all(|result| result.success));
    let remaining = provider.record_names();
    assert!(remaining
        .iter()
        .any(|(name, value)| { name == "_acme-challenge" && value == "fresh" }));
    assert!(remaining.iter().any(|(name, _)| name == "www"));
}

#[tokio::test]
async fn authorized_setup_uses_the_request_authoritative_zone() {
    let provider = MockDnsProvider::new();
    let mut request = automation_request(&[(
        "_acme-challenge.api.dev.example.com".to_string(),
        "fresh".to_string(),
    )]);
    request.domain = "api.dev.example.com".to_string();
    request.zone = "dev.example.com".to_string();

    let authorization = authorize_dns_automation_request(
        &TestAutomationGate {
            decision: Ok(temps_core::DnsAutomationDecision::Allow),
        },
        &request,
        7,
    )
    .await;

    assert!(matches!(authorization, DnsAutomationAuthorization::Allowed));
    let records = request
        .mutations
        .iter()
        .map(|mutation| (mutation.name.clone(), mutation.value.clone()))
        .collect::<Vec<_>>();
    setup_dns_txt_records(&provider, &request.zone, &records).await;
    assert_eq!(
        provider.record_names(),
        vec![("_acme-challenge.api".to_string(), "fresh".to_string())]
    );
}

#[tokio::test]
async fn partial_publish_failure_is_reported() {
    let provider = MockDnsProvider::failing_after(1);
    let records = vec![
        (
            "_acme-challenge.example.com".to_string(),
            "first".to_string(),
        ),
        (
            "_acme-challenge.example.com".to_string(),
            "second".to_string(),
        ),
    ];
    let request = automation_request(&records);
    let authorization = authorize_dns_automation_request(
        &TestAutomationGate {
            decision: Ok(temps_core::DnsAutomationDecision::Allow),
        },
        &request,
        7,
    )
    .await;
    assert!(matches!(authorization, DnsAutomationAuthorization::Allowed));
    let (results, records_created) =
        setup_dns_txt_records(&provider, &request.zone, &records).await;
    assert_eq!(records_created, 1);
    assert_eq!(results.len(), 2);
    assert!(!results[1].success);
}
