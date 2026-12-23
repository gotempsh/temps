// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Product telemetry of [`DnsProviderService`]: each event fires once with
//! its closed labels, never when telemetry is off, and never carries a name,
//! zone or credential.

use std::sync::{Arc, Mutex};

use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, DatabaseBackend, EntityTrait, MockDatabase, MockExecResult,
};
use temps_core::telemetry::{TelemetryEvent, TelemetryReporter};
use temps_core::EncryptionService;
use temps_entities::{dns_managed_domains, dns_providers};

use super::provider_service::{AddManagedDomainRequest, CreateProviderRequest, DnsProviderService};
use crate::providers::{BunnyCredentials, DnsProviderType, ProviderCredentials};

#[derive(Default)]
struct RecordingReporter {
    events: Mutex<Vec<TelemetryEvent>>,
    disabled: bool,
}

impl TelemetryReporter for RecordingReporter {
    fn report(&self, event: TelemetryEvent) {
        if !self.disabled {
            self.events.lock().unwrap().push(event);
        }
    }
    fn is_enabled(&self) -> bool {
        !self.disabled
    }
}

fn provider_row(provider_type: &str, record_scope: Option<Vec<String>>) -> dns_providers::Model {
    let now = chrono::Utc::now();
    dns_providers::Model {
        id: 5,
        name: "Team zone (private)".to_string(),
        provider_type: provider_type.to_string(),
        credentials: "encrypted".to_string(),
        is_active: true,
        description: None,
        last_used_at: None,
        last_error: None,
        record_scope,
        created_at: now,
        updated_at: now,
    }
}

fn zone_row(domain: &str) -> dns_managed_domains::Model {
    let now = chrono::Utc::now();
    dns_managed_domains::Model {
        id: 9,
        provider_id: 5,
        domain: domain.to_string(),
        zone_id: None,
        auto_manage: true,
        proxied_by_default: false,
        verified: false,
        verified_at: None,
        verification_error: None,
        generated_hostname_mode: "flat".to_string(),
        sync_generated_records: true,
        zone_access_ok: None,
        zone_access_error: None,
        created_at: now,
        updated_at: now,
    }
}

fn service(db: MockDatabase, reporter: Arc<RecordingReporter>) -> DnsProviderService {
    DnsProviderService::new(
        Arc::new(db.into_connection()),
        Arc::new(EncryptionService::new_from_password("test")),
    )
    .with_telemetry(reporter)
}

fn credentials() -> ProviderCredentials {
    ProviderCredentials::Bunny(BunnyCredentials {
        api_key: "secret-api-key-value".to_string(),
    })
}

fn assert_identifies_nothing(event: &TelemetryEvent) {
    let serialized = serde_json::to_string(event).unwrap();
    for leak in ["Team zone", "example.test", "secret-api-key", "apps."] {
        assert!(!serialized.contains(leak), "{leak} leaked: {serialized}");
    }
}

#[tokio::test]
async fn creating_a_provider_reports_its_type_and_scope_once() {
    for disabled in [false, true] {
        let reporter = Arc::new(RecordingReporter {
            disabled,
            ..RecordingReporter::default()
        });
        let db = MockDatabase::new(DatabaseBackend::Postgres).append_query_results([vec![
            provider_row("manual", Some(vec!["apps.example.test".to_string()])),
        ]]);
        let service = service(db, reporter.clone());
        service
            .create(CreateProviderRequest {
                name: "Team zone (private)".to_string(),
                provider_type: DnsProviderType::Manual,
                credentials: credentials(),
                description: None,
                record_scope: vec!["apps.example.test".to_string()],
            })
            .await
            .expect("provider created");
        let events = reporter.events.lock().unwrap();
        if disabled {
            assert!(events.is_empty());
            continue;
        }
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, "dns_provider_added");
        assert_eq!(events[0].properties["provider"], "manual");
        assert_eq!(events[0].properties["record_scope"], "scoped");
        assert_eq!(events[0].properties.len(), 2);
        assert_identifies_nothing(&events[0]);
    }
}

#[tokio::test]
async fn rejected_credentials_report_the_provider_type_and_a_failure_class() {
    let reporter = Arc::new(RecordingReporter::default());
    let service = service(
        MockDatabase::new(DatabaseBackend::Postgres),
        reporter.clone(),
    );
    service
        .test_credentials(&DnsProviderType::Cloudflare, &credentials())
        .await
        .expect_err("Bunny credentials are not Cloudflare credentials");
    let events = reporter.events.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event_type, "dns_provider_validation_failed");
    assert_eq!(events[0].properties["provider"], "cloudflare");
    // The wrong kind of credentials is a setup mistake, not a rejected key.
    assert_eq!(
        events[0].properties["failure_code"],
        "invalid_configuration"
    );
    assert_identifies_nothing(&events[0]);
}

#[test]
fn only_a_rejected_credential_counts_as_an_authentication_failure() {
    use super::provider_service::dns_failure_code;
    use crate::errors::DnsError;
    let code = |message: &str| dns_failure_code(&DnsError::InvalidCredentials(message.into()));
    assert_eq!(
        code("Cloudflare API returned HTTP 401: Unauthorized").as_str(),
        "authentication"
    );
    assert_eq!(
        code("PowerDNS API at https://dns.example.test has no server 'main' (HTTP 404)").as_str(),
        "not_found"
    );
    assert_eq!(
        code("PowerDNS API at https://dns.example.test is a 'recursor' server, not an Authoritative server").as_str(),
        "invalid_configuration"
    );
    assert_eq!(
        dns_failure_code(&DnsError::Validation("zone is outside the scope".into())).as_str(),
        "invalid_configuration"
    );
}

#[tokio::test]
async fn passing_credentials_report_nothing() {
    let reporter = Arc::new(RecordingReporter::default());
    let service = service(
        MockDatabase::new(DatabaseBackend::Postgres),
        reporter.clone(),
    );
    service
        .test_credentials(&DnsProviderType::Manual, &credentials())
        .await
        .expect("manual providers need no connection test");
    assert!(reporter.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn adding_a_managed_zone_reports_its_settings_once() {
    let reporter = Arc::new(RecordingReporter::default());
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![provider_row("route53", None)]])
        .append_query_results([Vec::<dns_managed_domains::Model>::new()])
        .append_query_results([vec![zone_row("shop.example.test")]]);
    let service = service(db, reporter.clone());
    service
        .add_managed_domain(
            5,
            AddManagedDomainRequest {
                domain: "shop.example.test".to_string(),
                auto_manage: true,
                proxied_by_default: false,
                generated_hostname_mode: Some("flat".to_string()),
                sync_generated_records: true,
            },
        )
        .await
        .expect("zone added");
    let events = reporter.events.lock().unwrap();
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event.event_type, "dns_managed_domain_added");
    assert_eq!(event.properties["provider"], "route53");
    assert_eq!(event.properties["auto_manage"], true);
    assert_eq!(event.properties["proxied_by_default"], false);
    assert_eq!(event.properties["sync_generated_records"], true);
    assert_eq!(event.properties["hostname_mode"], "flat");
    assert_identifies_nothing(event);
}

#[tokio::test]
async fn a_refused_zone_reports_nothing() {
    let reporter = Arc::new(RecordingReporter::default());
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![provider_row("route53", None)]]);
    let service = service(db, reporter.clone());
    service
        .add_managed_domain(
            5,
            AddManagedDomainRequest {
                domain: "  ".to_string(),
                auto_manage: true,
                proxied_by_default: false,
                generated_hostname_mode: None,
                sync_generated_records: false,
            },
        )
        .await
        .expect_err("an empty zone is refused");
    assert!(reporter.events.lock().unwrap().is_empty());
}

/// A saved provider whose token is rejected keeps the failure on its row:
/// the typed error is returned and `last_error` is written, so the provider
/// does not look healthy afterwards.
#[tokio::test]
async fn a_rejected_token_on_a_saved_provider_is_recorded_as_its_last_error() {
    let db = MockDatabase::new(DatabaseBackend::Postgres).append_exec_results([MockExecResult {
        last_insert_id: 0,
        rows_affected: 1,
    }]);
    let connection = Arc::new(db.into_connection());
    let service = DnsProviderService::new(
        connection.clone(),
        Arc::new(EncryptionService::new_from_password("test")),
    );

    let error = service
        .record_connection_test(
            provider_row("cloudflare", None),
            Err(crate::errors::DnsError::InvalidCredentials(
                "Cloudflare API permission denied (HTTP 401)".to_string(),
            )),
        )
        .await
        .expect_err("the rejected token is returned");
    assert!(matches!(
        error,
        crate::errors::DnsError::InvalidCredentials(ref message) if message.contains("HTTP 401")
    ));

    drop(service);
    let log = Arc::try_unwrap(connection)
        .expect("the service released the connection")
        .into_transaction_log();
    let statements = format!("{log:?}");
    assert!(statements.contains("UPDATE"), "{statements}");
    assert!(
        statements.contains("Connection test failed: ") && statements.contains("HTTP 401"),
        "{statements}"
    );
    // A failure never touches last_used_at.
    assert!(!statements.contains("last_used_at"), "{statements}");
    // Written only while the row holds the credentials that were tested.
    assert!(
        statements.contains("\\\"credentials\\\" = $"),
        "{statements}"
    );
}

/// A test of credentials that were replaced while it ran finishes late:
/// its failure must not overwrite the result of the newer credentials.
#[tokio::test]
async fn a_test_of_replaced_credentials_does_not_overwrite_the_newer_result() {
    let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker/DB not available, skipping test: {error}");
            return;
        }
        Err(error) => panic!("test database setup failed: {error}"),
    };
    let db = test_db.connection_arc();
    let encryption = Arc::new(EncryptionService::new_from_password("test"));
    let service = DnsProviderService::new(db.clone(), encryption.clone());
    let credentials = |token: &str| {
        encryption
            .encrypt_string(&format!("{{\"api_token\":\"{token}\"}}"))
            .expect("encrypt")
    };
    let now = chrono::Utc::now();
    let stale = dns_providers::ActiveModel {
        name: Set("Team zone".to_string()),
        provider_type: Set("cloudflare".to_string()),
        credentials: Set(credentials("old")),
        is_active: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert provider");

    // The credentials are replaced and the new ones pass their test.
    let mut replaced: dns_providers::ActiveModel = stale.clone().into();
    replaced.credentials = Set(credentials("new"));
    let replaced = replaced
        .update(db.as_ref())
        .await
        .expect("replace credentials");
    assert!(service
        .record_connection_test(replaced.clone(), Ok(true))
        .await
        .expect("newer test recorded"));

    // The old test then fails: its error is returned, but not stored.
    let error = service
        .record_connection_test(
            stale,
            Err(crate::errors::DnsError::InvalidCredentials(
                "Cloudflare API permission denied (HTTP 401)".to_string(),
            )),
        )
        .await
        .expect_err("the stale test's error is still returned");
    assert!(matches!(
        error,
        crate::errors::DnsError::InvalidCredentials(_)
    ));

    let row = dns_providers::Entity::find_by_id(replaced.id)
        .one(db.as_ref())
        .await
        .expect("load provider")
        .expect("provider exists");
    assert_eq!(row.last_error, None, "the newer success stands");
    let succeeded_at = row.last_used_at.expect("the success is timestamped");

    // A test of the same credentials loaded before that success fails late:
    // its error is stored, but the success's timestamp is not rolled back.
    let _ = service
        .record_connection_test(replaced.clone(), Ok(false))
        .await
        .expect("same-credential failure recorded");
    let row = dns_providers::Entity::find_by_id(replaced.id)
        .one(db.as_ref())
        .await
        .expect("load provider")
        .expect("provider exists");
    assert_eq!(row.last_error.as_deref(), Some("Connection test failed"));
    assert_eq!(
        row.last_used_at,
        Some(succeeded_at),
        "a failure keeps last_used_at"
    );
}
