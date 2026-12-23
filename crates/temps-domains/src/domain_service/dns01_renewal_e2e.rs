// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! End-to-end: the renewal scheduler renews a wildcard DNS-01 certificate
//! through the DNS provider that manages its zone, with nobody touching the
//! console.
//!
//! Real pieces: a Pebble ACME CA validating for real
//! (`PEBBLE_VA_ALWAYS_VALID=0`), pebble-challtestsrv as the zone's
//! authoritative DNS, Temps' Pebble DNS provider writing to it through its
//! management API, a migrated Postgres, and the production
//! `DnsAutomationGateSlot` holding the default policy startup installs when
//! no policy plugin claims it. The only
//! stand-in is the propagation check, which asks challtestsrv instead of the
//! public resolvers (they cannot see a test zone).
//!
//! The certificate starts as a 90-day wildcard with 14 days left, as in a
//! renewal that is due. The test fails if any of these regress: the gate
//! default, the zone lookup walking up from `*.renew.example.com` to
//! `example.com`, publishing both wildcard and apex values, waiting until
//! DNS serves them, finalizing, or removing the records afterwards.
//!
//! Skips (returns) when Docker is unavailable.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hickory_resolver::config::{ConnectionConfig, NameServerConfig, ResolverConfig, ResolverOpts};
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_resolver::proto::rr::RData;
use hickory_resolver::Resolver;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter};
use temps_entities::{dns_managed_domains, domains};

use super::tests::{
    docker_available, fetch_pebble_ca_from_docker, pebble_config_json, verify_cert_chains_to_ca,
    verify_cert_has_san,
};
use super::{Dns01PropagationCheck, DomainService};
use crate::tls::repository::DefaultCertificateRepository;
use crate::tls::service::TlsService;
use crate::tls::{Certificate, CertificateRepository, CertificateStatus};

const WILDCARD: &str = "*.renew.example.com";
const CHALLENGE_NAME: &str = "_acme-challenge.renew.example.com";

/// Reads TXT records from challtestsrv's DNS server, the zone's
/// authoritative server in this test.
struct ChalltestsrvDns {
    port: u16,
    /// Every name the renewal waited on, with the values it expected.
    awaited: Mutex<Vec<(String, usize)>>,
}

impl ChalltestsrvDns {
    /// The TXT values served at `name`: empty when the name has none, an
    /// error when the server could not be asked.
    async fn txt_values(&self, name: &str) -> Result<Vec<String>, String> {
        let mut connection = ConnectionConfig::tcp();
        connection.port = self.port;
        let mut config = ResolverConfig::default();
        config.add_name_server(NameServerConfig::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            true,
            vec![connection],
        ));
        let mut options = ResolverOpts::default();
        options.cache_size = 0;
        options.timeout = Duration::from_secs(5);
        options.attempts = 2;
        let resolver = Resolver::builder_with_config(config, TokioRuntimeProvider::default())
            .with_options(options)
            .build()
            .map_err(|error| format!("build a resolver for challtestsrv: {error}"))?;
        match resolver.txt_lookup(name).await {
            Ok(lookup) => Ok(lookup
                .answers()
                .iter()
                .filter_map(|record| match &record.data {
                    RData::TXT(txt) => Some(
                        txt.txt_data
                            .iter()
                            .map(|data| String::from_utf8_lossy(data).to_string())
                            .collect::<String>(),
                    ),
                    _ => None,
                })
                .collect()),
            // NODATA or NXDOMAIN: the name holds no TXT record.
            Err(error) if error.is_no_records_found() => Ok(Vec::new()),
            Err(error) => Err(format!("TXT lookup of {name} at challtestsrv: {error}")),
        }
    }
}

#[async_trait]
impl Dns01PropagationCheck for ChalltestsrvDns {
    async fn wait_visible(&self, name: &str, values: &[String]) -> bool {
        self.awaited
            .lock()
            .unwrap()
            .push((name.to_string(), values.len()));
        for _ in 0..20 {
            // A lookup that failed is not visibility; ask again.
            if let Ok(served) = self.txt_values(name).await {
                if values.iter().all(|value| served.contains(value)) {
                    return true;
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        false
    }
}

fn server_config(data_dir: std::path::PathBuf) -> temps_config::ServerConfig {
    temps_config::ServerConfig {
        address: "127.0.0.1:0".to_string(),
        database_url: "postgres://unused".to_string(),
        tls_address: None,
        console_address: "127.0.0.1:0".to_string(),
        console_admin_address: None,
        console_ingress_address: None,
        admin_allowed_ips: vec![],
        admin_allowed_hosts: vec![],
        admin_trust_forwarded_for: false,
        data_dir,
        auth_secret: "test-secret".to_string(),
        encryption_key: "test-key".to_string(),
        api_base_url: "/api".to_string(),
        postgres_max_connections: None,
        postgres_min_connections: None,
        postgres_connect_timeout_secs: None,
        postgres_acquire_timeout_secs: None,
        postgres_idle_timeout_secs: None,
        postgres_max_lifetime_secs: None,
        clickhouse_url: None,
        clickhouse_database: None,
        clickhouse_user: None,
        clickhouse_password: None,
        docker_extra_networks: vec![],
    }
}

/// A 90-day wildcard certificate issued 76 days ago: 14 days left, so the
/// scheduler's renewal window (a third of the lifetime) has opened.
fn expiring_wildcard_certificate(domain_id: i32) -> Certificate {
    let issued = time::OffsetDateTime::now_utc() - time::Duration::days(76);
    let mut params =
        rcgen::CertificateParams::new(vec![WILDCARD.to_string(), "renew.example.com".to_string()])
            .expect("certificate parameters");
    params.not_before = issued;
    params.not_after = issued + time::Duration::days(90);
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("key pair");
    let certificate = params.self_signed(&key).expect("self-signed certificate");
    Certificate {
        id: domain_id,
        domain: WILDCARD.to_string(),
        certificate_pem: certificate.pem(),
        private_key_pem: key.serialize_pem(),
        expiration_time: chrono::DateTime::from_timestamp(params.not_after.unix_timestamp(), 0)
            .expect("expiry timestamp"),
        last_renewed: chrono::DateTime::from_timestamp(issued.unix_timestamp(), 0),
        is_wildcard: true,
        verification_method: "dns-01".to_string(),
        status: CertificateStatus::Active,
    }
}

#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(dns_renewal_db)]
async fn scheduled_wildcard_dns01_renewal_through_the_zone_provider_end_to_end() {
    use temps_test_containers::TestContainerExt;
    use testcontainers::core::{IntoContainerPort, WaitFor};
    use testcontainers::{runners::AsyncRunner, GenericImage, ImageExt};

    temps_core::tls_provider::install_default();
    let Some(docker) = docker_available().await else {
        println!("Docker not available, skipping the DNS-01 auto-renewal E2E test");
        return;
    };

    // ── challtestsrv (the zone's DNS) and Pebble (the CA) on one network ──
    let network = format!("temps-dns01-renewal-{}", uuid::Uuid::new_v4().simple());
    let challtestsrv_alias = format!("challtestsrv-renewal-{}", uuid::Uuid::new_v4().simple());
    let challtestsrv = GenericImage::new("ghcr.io/letsencrypt/pebble-challtestsrv", "latest")
        .with_wait_for(WaitFor::message_on_stdout("Starting management server"))
        .with_exposed_port(8055.tcp())
        .with_exposed_port(8053.tcp())
        .with_cmd(["-https01=", "-tlsalpn01=", "-doh="])
        .with_network(network.clone())
        .with_container_name(challtestsrv_alias.clone())
        .with_test_labels()
        .start()
        .await
        .expect("challtestsrv failed to start");
    let management_url = format!(
        "http://127.0.0.1:{}",
        challtestsrv
            .get_host_port_ipv4(8055.tcp())
            .await
            .expect("challtestsrv management port")
    );
    let dns = Arc::new(ChalltestsrvDns {
        port: challtestsrv
            .get_host_port_ipv4(8053.tcp())
            .await
            .expect("challtestsrv DNS port"),
        awaited: Mutex::new(Vec::new()),
    });

    let challtestsrv_dns = format!("{challtestsrv_alias}:8053");
    let pebble = GenericImage::new("ghcr.io/letsencrypt/pebble", "latest")
        .with_wait_for(WaitFor::message_on_stdout("ACME directory available at"))
        .with_env_var("PEBBLE_VA_ALWAYS_VALID", "0")
        .with_env_var("PEBBLE_VA_NOSLEEP", "1")
        .with_copy_to("/test/config/pebble-config.json", pebble_config_json(80))
        .with_network(network.clone())
        .with_cmd([
            "-config",
            "/test/config/pebble-config.json",
            "-dnsserver",
            &challtestsrv_dns,
        ])
        .with_test_labels()
        .start()
        .await
        .expect("Pebble failed to start");
    tokio::time::sleep(Duration::from_secs(2)).await;
    let pebble_ca = fetch_pebble_ca_from_docker(&docker, pebble.id()).await;
    let directory_url = format!(
        "https://localhost:{}/dir",
        pebble
            .get_host_port_ipv4(14000.tcp())
            .await
            .expect("Pebble ACME port")
    );

    // ── Temps: database, ACME client, DNS provider, services ───────────────
    let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        // Skip only when there is no container runtime; any other setup
        // failure is a broken test environment and must fail loudly.
        Err(e) if temps_test_utils::is_container_runtime_unavailable(&e.to_string()) => {
            println!("Test database not available, skipping the DNS-01 auto-renewal E2E test: {e}");
            return;
        }
        Err(e) => panic!("set up the test database for the DNS-01 auto-renewal E2E test: {e}"),
    };
    let db = test_db.db.clone();
    let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
        "dns01-renewal-e2e",
    ));
    let repository = Arc::new(DefaultCertificateRepository::new(
        db.clone(),
        encryption.clone(),
    ));
    let acme = Arc::new(
        crate::tls::providers::LetsEncryptProvider::new(repository.clone())
            .with_environment("staging")
            .with_directory_url(directory_url)
            .with_custom_ca_pem(pebble_ca.clone()),
    );

    let mut settings = temps_config::AppSettings::default();
    settings.letsencrypt.email = Some("renewal-e2e@example.com".to_string());
    temps_entities::settings::ActiveModel {
        id: Set(1),
        data: Set(serde_json::to_value(settings).expect("settings JSON")),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert ACME settings");
    let config_dir =
        std::env::temp_dir().join(format!("temps-dns01-renewal-e2e-{}", uuid::Uuid::new_v4()));
    let config_service = Arc::new(temps_config::ConfigService::new(
        Arc::new(server_config(config_dir.clone())),
        db.clone(),
    ));

    // The zone two labels above the wildcard, with automatic DNS on.
    let dns_providers = Arc::new(temps_dns::services::DnsProviderService::new(
        db.clone(),
        encryption.clone(),
    ));
    let provider = dns_providers
        .create(temps_dns::services::CreateProviderRequest {
            name: "example-dns".to_string(),
            provider_type: temps_dns::providers::DnsProviderType::Pebble,
            credentials: temps_dns::providers::ProviderCredentials::Pebble(
                temps_dns::providers::PebbleCredentials { management_url },
            ),
            description: None,
            record_scope: Vec::new(),
        })
        .await
        .expect("create the DNS provider");
    let zone = dns_providers
        .add_managed_domain(
            provider.id,
            temps_dns::services::AddManagedDomainRequest {
                domain: "example.com".to_string(),
                auto_manage: true,
                proxied_by_default: false,
                generated_hostname_mode: None,
                sync_generated_records: false,
            },
        )
        .await
        .expect("add the managed zone");
    let mut zone: dns_managed_domains::ActiveModel = zone.into();
    zone.verified = Set(true);
    zone.update(db.as_ref()).await.expect("verify the zone");

    let domain_service = Arc::new(
        DomainService::new(db.clone(), acme.clone(), repository.clone(), encryption)
            .with_dns01_propagation(dns.clone()),
    );
    let domain = domain_service
        .create_domain(WILDCARD, "dns-01")
        .await
        .expect("create the wildcard domain");
    let old = expiring_wildcard_certificate(domain.id);
    let old_pem = old.certificate_pem.clone();
    let old_expiry = old.expiration_time;
    repository
        .save_certificate(old)
        .await
        .expect("store the expiring certificate");

    let scheduler = TlsService::new(repository.clone(), acme)
        .expect("TLS service")
        .with_config_service(config_service)
        .with_domain_service(domain_service.clone())
        .with_dns_provider_service(dns_providers)
        // As startup leaves it when no policy plugin claims the slot.
        .with_dns_automation_gate({
            let slot = Arc::new(temps_core::DnsAutomationGateSlot::new());
            assert!(slot.install_default());
            slot
        })
        .with_audit_logger(Arc::new(temps_core::NoopAuditLogger));

    // ── The scheduled run, nobody in the console ───────────────────────────
    std::env::set_var("TEMPS_ALLOW_PEBBLE_PROVIDER", "1");
    let report = scheduler.check_and_renew_certificates(30).await;
    std::env::remove_var("TEMPS_ALLOW_PEBBLE_PROVIDER");
    let report = report.expect("run the renewal scheduler");

    assert_eq!(report.auto_renewed, vec![WILDCARD], "{report:?}");
    assert!(report.renewal_failed.is_empty(), "{report:?}");
    assert!(report.manual_action_needed.is_empty(), "{report:?}");

    // Validation waited until DNS served both values under one name.
    assert_eq!(
        *dns.awaited.lock().unwrap(),
        [(CHALLENGE_NAME.to_string(), 2)]
    );

    // A new certificate from the CA replaced the expiring one.
    let stored = domains::Entity::find()
        .filter(domains::Column::Domain.eq(WILDCARD))
        .one(db.as_ref())
        .await
        .expect("read the domain")
        .expect("the domain exists");
    assert_eq!(stored.status, "active");
    let renewed_pem = stored.certificate.expect("a certificate is stored");
    assert_ne!(renewed_pem, old_pem, "the certificate was not replaced");
    verify_cert_chains_to_ca(&renewed_pem, &pebble_ca);
    verify_cert_has_san(&renewed_pem, WILDCARD);
    assert!(stored
        .expiration_time
        .is_some_and(|expiry| expiry > old_expiry));

    // The challenge records are gone from the zone, and the order holds no
    // receipt of records left behind.
    assert_eq!(
        dns.txt_values(CHALLENGE_NAME).await,
        Ok(Vec::new()),
        "challenge TXT records were left in the zone"
    );
    let order = repository
        .find_acme_order_by_domain(domain.id)
        .await
        .expect("read the order");
    assert!(
        order.is_none_or(|order| order
            .authorizations
            .as_ref()
            .and_then(|a| a.get(crate::tls::models::DNS_CLEANUP_PLAN_KEY))
            .is_none()),
        "the order still records DNS records to remove"
    );

    // Nothing was left for the operator.
    let (attempts, _) = domain_service
        .list_renewal_attempts(domain.id, 1, 20)
        .await
        .expect("list renewal attempts");
    assert!(
        attempts.iter().all(|attempt| attempt.outcome == "success"),
        "{attempts:?}"
    );
    assert!(attempts
        .iter()
        .any(|attempt| attempt.stage == "complete_challenge"));

    let _ = std::fs::remove_dir_all(config_dir);
}
