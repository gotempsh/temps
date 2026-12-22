// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Integration tests for the Traefik discovery admin API's service layer.
//!
//! These run against a **real** Postgres (schema-isolated, full migration set)
//! rather than a mock, because the two things most worth proving here are
//! properties of the database, not of the code path:
//!
//! * `PATCH .../enabled` really persists — a subsequent read sees the new
//!   value, and `updated_at` moves so the row-level trigger's `WHEN` filter
//!   sees a routing-relevant change;
//! * the `traefik_discovered_routes_route_changes_trigger` really covers a
//!   plain `enabled` UPDATE, which is what makes the existing
//!   `route_table_changes` NOTIFY path (rather than a bespoke reload call)
//!   the propagation mechanism for a suppressed route.
//!
//! Skips gracefully — project convention, never `#[ignore]` — when Postgres or
//! the container runtime is unavailable.

// Integration-test crate: clippy's `allow-*-in-tests` only covers `#[test]`
// fns and `cfg(test)` modules, not the fixture helpers here, where a panic is
// the intended failure.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration-test fixtures; a panic fails the test"
)]

use std::sync::Arc;

use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseTransaction,
    EntityTrait, PaginatorTrait, QueryFilter,
};
use temps_deployer::traefik_discovery::{TraefikDiscoveryConfig, TraefikDiscoveryHandle};
use temps_entities::{
    domains, traefik_discovered_routes as discovered, traefik_route_certificates as certs, users,
};
use temps_test_utils::TestDatabase;
use temps_traefik_discovery::services::traefik_discovery_service::{
    DiscoveredHostTlsProvisioner, EnsuredDomain, ImportTraefikAcmeJsonRequest, ImportedCert,
    RequestDiscoveredRouteCertRequest, TlsProvisionerError, TraefikDiscoveryAdminError,
};
use temps_traefik_discovery::services::TraefikDiscoveryAdminService;

/// A `DiscoveredHostTlsProvisioner` that always succeeds — integration tests
/// that exercise `set_route_enabled` and `list_routes` never touch TLS paths,
/// so this is the right stub for them.
struct NoopProvisioner;

#[async_trait::async_trait]
impl DiscoveredHostTlsProvisioner for NoopProvisioner {
    async fn ensure_acme_domain(
        &self,
        _txn: &DatabaseTransaction,
        _host: &str,
        _challenge_type: &str,
    ) -> Result<EnsuredDomain, TlsProvisionerError> {
        Ok(EnsuredDomain {
            id: 1,
            created: true,
        })
    }

    async fn request_acme_cert(
        &self,
        _host: &str,
        _domain_id: i32,
    ) -> Result<(), TlsProvisionerError> {
        Ok(())
    }

    async fn save_imported_cert(
        &self,
        _txn: &DatabaseTransaction,
        _imported: ImportedCert<'_>,
        _owned: Option<i32>,
    ) -> Result<i32, TlsProvisionerError> {
        Ok(1)
    }

    async fn dns_zone_is_auto_managed(&self, _host: &str) -> Result<bool, TlsProvisionerError> {
        Ok(true)
    }
}

fn noop_provisioner() -> Arc<dyn DiscoveredHostTlsProvisioner> {
    Arc::new(NoopProvisioner)
}

/// Boot a real Postgres with the full Temps schema, or `None` so the caller
/// can skip.
async fn boot_database() -> Option<TestDatabase> {
    match TestDatabase::with_migrations().await {
        Ok(db) => Some(db),
        Err(e) => {
            eprintln!("⏭️  Postgres/testcontainers unavailable, skipping: {e}");
            None
        }
    }
}

fn disabled_handle() -> Arc<TraefikDiscoveryHandle> {
    Arc::new(TraefikDiscoveryHandle::not_running(
        TraefikDiscoveryConfig::resolve(None, None, "temps"),
        "TEMPS_TRAEFIK_DISCOVERY_ENABLED is not set to 'true'",
    ))
}

/// Insert a discovered route exactly as the reconciler would.
async fn seed_route(
    db: &sea_orm::DatabaseConnection,
    host: &str,
    container: &str,
    enabled: bool,
) -> discovered::Model {
    let now = chrono::Utc::now();
    discovered::Entity::insert(discovered::ActiveModel {
        host: Set(host.to_string()),
        router_name: Set("app".to_string()),
        target_container_id: Set(format!("{container}-id")),
        target_container_name: Set(container.to_string()),
        target_port: Set(80),
        target_host_port: Set(None),
        network: Set("temps".to_string()),
        tls: Set(false),
        enabled: Set(enabled),
        last_seen_at: Set(now),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    })
    .exec_with_returning(db)
    .await
    .expect("seeding a discovered route must succeed")
}

#[tokio::test]
async fn set_route_enabled_persists_and_is_visible_to_a_later_read() {
    let Some(test_db) = boot_database().await else {
        return;
    };
    let db = test_db.connection_arc();
    let seeded = seed_route(db.as_ref(), "app.example.com", "whoami", true).await;

    let service =
        TraefikDiscoveryAdminService::new(db.clone(), disabled_handle(), noop_provisioner());

    // Suppress it.
    let updated = service
        .set_route_enabled("APP.Example.com", false)
        .await
        .expect("suppressing a discovered route must succeed");
    assert!(!updated.enabled, "the response must reflect the new value");
    assert!(!updated.active);

    // ...and the change must be in the database, not just in the response.
    let reread = discovered::Entity::find()
        .filter(discovered::Column::Host.eq("app.example.com"))
        .one(db.as_ref())
        .await
        .expect("re-reading the row must succeed")
        .expect("the row must still exist — suppression never deletes it");
    assert!(
        !reread.enabled,
        "the enabled flag must be persisted, not only returned"
    );
    assert!(
        reread.updated_at >= seeded.updated_at,
        "updated_at must advance so the row-level trigger sees a real change"
    );

    // Restoring it must work the same way in reverse.
    let restored = service
        .set_route_enabled("app.example.com", true)
        .await
        .expect("restoring a discovered route must succeed");
    assert!(restored.enabled);
    assert!(restored.active);
    assert!(restored.inactive_reason.is_none());

    let reread = discovered::Entity::find()
        .filter(discovered::Column::Host.eq("app.example.com"))
        .one(db.as_ref())
        .await
        .expect("re-reading the row must succeed")
        .expect("the row must still exist");
    assert!(reread.enabled);
}

#[tokio::test]
async fn list_and_status_reflect_the_rows_in_the_database() {
    let Some(test_db) = boot_database().await else {
        return;
    };
    let db = test_db.connection_arc();
    seed_route(db.as_ref(), "one.example.com", "one", true).await;
    seed_route(db.as_ref(), "two.example.com", "two", false).await;

    let service =
        TraefikDiscoveryAdminService::new(db.clone(), disabled_handle(), noop_provisioner());

    let list = service
        .list_routes(None, None)
        .await
        .expect("listing discovered routes must succeed");
    assert_eq!(list.total, 2);
    assert_eq!(list.routes.len(), 2);
    assert!(
        !list.discovery_running,
        "the watcher is not running in this test process"
    );
    let suppressed = list
        .routes
        .iter()
        .find(|r| r.host == "two.example.com")
        .expect("the suppressed row must still be listed so the operator can see it");
    assert!(!suppressed.active);
    assert!(suppressed.inactive_reason.is_some());

    let status = service.status().await.expect("status must succeed");
    assert!(
        !status.configured,
        "discovery is off in this process, so it must report configured=false"
    );
    assert!(
        status.reason.is_some(),
        "an unconfigured feature must say why"
    );
    assert_eq!(status.discovered_route_count, 2);
    assert_eq!(
        status.enabled_route_count, 1,
        "a suppressed row counts as discovered but not as enabled"
    );
}

/// The whole propagation design rests on the migration's row-level UPDATE
/// trigger firing for an `enabled` change: that is what carries a suppressed
/// route to the split-mode `temps proxy` process and to every other control
/// plane node. Assert the deployed trigger really has that clause, rather than
/// trusting a manual reload call that the API deliberately does not make.
#[tokio::test]
async fn the_deployed_update_trigger_fires_on_an_enabled_change() {
    let Some(test_db) = boot_database().await else {
        return;
    };

    let rows = test_db
        .query_sql(
            "SELECT pg_get_triggerdef(t.oid) AS def \
             FROM pg_trigger t \
             JOIN pg_class c ON c.oid = t.tgrelid \
             WHERE c.relname = 'traefik_discovered_routes' AND NOT t.tgisinternal",
        )
        .await
        .expect("reading trigger definitions must succeed");

    let definitions: Vec<String> = rows
        .iter()
        .map(|row| {
            row.try_get::<String>("", "def")
                .expect("pg_get_triggerdef must return text")
        })
        .collect();

    assert!(
        definitions
            .iter()
            .any(|d| d.contains("enabled IS DISTINCT FROM")),
        "the UPDATE trigger must fire on an enabled change, otherwise a \
         suppressed route never reaches the other nodes' route tables; got: {definitions:?}"
    );
    assert!(
        definitions
            .iter()
            .all(|d| !d.contains("last_seen_at IS DISTINCT FROM")),
        "a last_seen_at heartbeat must never force a route table reload; got: {definitions:?}"
    );
}

/// Adds the name to `domains` as the server does, and answers an order as
/// `order` says.
struct RowProvisioner {
    order: Result<(), &'static str>,
}

fn domain_row(host: &str, method: &str) -> domains::ActiveModel {
    let now = chrono::Utc::now();
    domains::ActiveModel {
        domain: Set(host.to_string()),
        status: Set("pending".to_string()),
        is_wildcard: Set(false),
        verification_method: Set(method.to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
}

#[async_trait::async_trait]
impl DiscoveredHostTlsProvisioner for RowProvisioner {
    async fn ensure_acme_domain(
        &self,
        txn: &DatabaseTransaction,
        host: &str,
        challenge_type: &str,
    ) -> Result<EnsuredDomain, TlsProvisionerError> {
        if let Some(row) = domains::find_live(txn, host).await.expect("lookup") {
            return Ok(EnsuredDomain {
                id: row.id,
                created: false,
            });
        }
        let row = domain_row(host, challenge_type)
            .insert(txn)
            .await
            .expect("row");
        Ok(EnsuredDomain {
            id: row.id,
            created: true,
        })
    }

    async fn request_acme_cert(
        &self,
        host: &str,
        _domain_id: i32,
    ) -> Result<(), TlsProvisionerError> {
        self.order.map_err(|reason| TlsProvisionerError::Failed {
            host: host.to_string(),
            reason: reason.to_string(),
        })
    }

    async fn save_imported_cert(
        &self,
        txn: &DatabaseTransaction,
        imported: ImportedCert<'_>,
        owned: Option<i32>,
    ) -> Result<i32, TlsProvisionerError> {
        assert_eq!(owned, None, "the route has no row yet");
        Ok(domain_row(imported.host, imported.renewal_method)
            .insert(txn)
            .await
            .expect("row")
            .id)
    }

    async fn dns_zone_is_auto_managed(&self, _host: &str) -> Result<bool, TlsProvisionerError> {
        Ok(true)
    }
}

/// An `acme.json` with one self-signed certificate for `host`.
fn acme_json(host: &str) -> String {
    use base64::Engine;
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("key");
    let cert = rcgen::CertificateParams::new(vec![host.to_string()])
        .expect("params")
        .self_signed(&key)
        .expect("certificate");
    let b64 = |pem: String| base64::engine::general_purpose::STANDARD.encode(pem);
    serde_json::json!({ "le": { "Certificates": [{
        "domain": { "main": host },
        "certificate": b64(cert.pem()),
        "key": b64(key.serialize_pem()),
    }]}})
    .to_string()
}

async fn seed_user(db: &sea_orm::DatabaseConnection) -> i32 {
    let now = chrono::Utc::now();
    users::ActiveModel {
        name: Set("Operator".to_string()),
        email: Set("operator@example.com".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("user")
    .id
}

/// The domain a route makes and the route's link to it are written together,
/// whether it is ordered or imported: when the link cannot be written there is
/// no domain either, so the route is never refused its own.
#[tokio::test]
async fn a_domain_is_never_left_without_the_route_that_made_it() {
    let Some(test_db) = boot_database().await else {
        return;
    };
    let db = test_db.connection_arc();
    temps_core::tls_provider::install_default();
    seed_route(db.as_ref(), "app.example.com", "whoami", true).await;
    let user = seed_user(db.as_ref()).await;
    let service = TraefikDiscoveryAdminService::new(
        db.clone(),
        disabled_handle(),
        Arc::new(RowProvisioner { order: Ok(()) }),
    );
    let order = RequestDiscoveredRouteCertRequest {
        challenge_type: "http-01".to_string(),
        acknowledge_manual_dns_renewal: false,
    };
    let import = ImportTraefikAcmeJsonRequest {
        acme_json: acme_json("app.example.com"),
        hosts: vec!["app.example.com".to_string()],
        dry_run: false,
        renewal_method: "http-01".to_string(),
        acknowledge_manual_dns_renewal: false,
    };

    db.execute_unprepared(
        "ALTER TABLE traefik_route_certificates ADD CONSTRAINT no_links \
         CHECK (certificate_id IS NULL)",
    )
    .await
    .expect("constraint");
    service
        .authorize_acme_cert("app.example.com", &order, user)
        .await
        .expect_err("the link cannot be written");
    service
        .import_acme_json(&import, user)
        .await
        .expect_err("the link cannot be written");
    assert_eq!(domains::Entity::find().count(db.as_ref()).await.unwrap(), 0);
    assert_eq!(certs::Entity::find().count(db.as_ref()).await.unwrap(), 0);

    db.execute_unprepared("ALTER TABLE traefik_route_certificates DROP CONSTRAINT no_links")
        .await
        .expect("constraint");
    let imported = service
        .import_acme_json(&import, user)
        .await
        .expect("nothing is in the way");
    assert!(imported.verdicts[0].success, "{:?}", imported.verdicts);
    let row = domains::find_live(db.as_ref(), "app.example.com")
        .await
        .unwrap()
        .expect("the domain");
    let claim = certs::Entity::find()
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("the claim");
    assert_eq!(claim.certificate_id, Some(row.id));
}

/// A failed order leaves the route linked to the domain it made, and trying
/// again carries on with it.
#[tokio::test]
async fn a_failed_order_can_be_tried_again() {
    let Some(test_db) = boot_database().await else {
        return;
    };
    let db = test_db.connection_arc();
    seed_route(db.as_ref(), "app.example.com", "whoami", true).await;
    let user = seed_user(db.as_ref()).await;
    let order = RequestDiscoveredRouteCertRequest {
        challenge_type: "http-01".to_string(),
        acknowledge_manual_dns_renewal: false,
    };
    let with = |order| {
        TraefikDiscoveryAdminService::new(
            db.clone(),
            disabled_handle(),
            Arc::new(RowProvisioner { order }),
        )
    };
    let failed = with(Err("rate limited"))
        .authorize_acme_cert("app.example.com", &order, user)
        .await
        .expect_err("the order fails");
    let TraefikDiscoveryAdminError::OrderFailed { claim, .. } = failed else {
        panic!("{failed:?}");
    };
    assert!(!claim.cert_authorized);
    let row = claim.certificate_id.expect("linked");

    // Ordered, but the authorization could not be saved: the route stays
    // linked, so this names the claim (and is audited) like a refused order.
    db.execute_unprepared(
        "ALTER TABLE traefik_route_certificates ADD CONSTRAINT not_yet \
         CHECK (NOT cert_authorized)",
    )
    .await
    .expect("constraint");
    let unsaved = with(Ok(()))
        .authorize_acme_cert("app.example.com", &order, user)
        .await
        .expect_err("the authorization cannot be saved");
    assert!(
        matches!(&unsaved, TraefikDiscoveryAdminError::OrderFailed { claim, .. }
            if claim.certificate_id == Some(row)),
        "{unsaved:?}"
    );
    db.execute_unprepared("ALTER TABLE traefik_route_certificates DROP CONSTRAINT not_yet")
        .await
        .expect("constraint");

    let authorized = with(Ok(()))
        .authorize_acme_cert("app.example.com", &order, user)
        .await
        .expect("the route owns the domain it made");
    assert!(authorized.cert_authorized);
    assert_eq!(authorized.certificate_id, Some(row));
    assert_eq!(domains::Entity::find().count(db.as_ref()).await.unwrap(), 1);
}

/// What someone else does to a route while its certificate is being ordered.
#[derive(Clone, Copy, Debug)]
enum Meanwhile {
    Deauthorize,
    Import,
    DeleteDomain,
    Nothing,
}

/// [`RowProvisioner`], with something else happening during the order.
struct ChangedDuringOrder {
    db: Arc<sea_orm::DatabaseConnection>,
    meanwhile: Meanwhile,
}

#[async_trait::async_trait]
impl DiscoveredHostTlsProvisioner for ChangedDuringOrder {
    async fn ensure_acme_domain(
        &self,
        txn: &DatabaseTransaction,
        host: &str,
        challenge_type: &str,
    ) -> Result<EnsuredDomain, TlsProvisionerError> {
        RowProvisioner { order: Ok(()) }
            .ensure_acme_domain(txn, host, challenge_type)
            .await
    }

    async fn request_acme_cert(
        &self,
        host: &str,
        domain_id: i32,
    ) -> Result<(), TlsProvisionerError> {
        match self.meanwhile {
            Meanwhile::Nothing => {}
            Meanwhile::Deauthorize => {
                TraefikDiscoveryAdminService::new(
                    self.db.clone(),
                    disabled_handle(),
                    noop_provisioner(),
                )
                .deauthorize_cert(host)
                .await
                .expect("deauthorized");
            }
            Meanwhile::Import => {
                let claim = certs::Entity::find()
                    .filter(certs::Column::Host.eq(host))
                    .one(self.db.as_ref())
                    .await
                    .expect("lookup")
                    .expect("the claim");
                let mut claim: certs::ActiveModel = claim.into();
                claim.cert_authorized = Set(true);
                claim.source = Set("imported".to_string());
                claim.renewal_method = Set("dns-01".to_string());
                claim.update(self.db.as_ref()).await.expect("imported");
            }
            Meanwhile::DeleteDomain => {
                domains::Entity::delete_by_id(domain_id)
                    .exec(self.db.as_ref())
                    .await
                    .expect("deleted");
            }
        }
        Ok(())
    }

    async fn save_imported_cert(
        &self,
        _txn: &DatabaseTransaction,
        _imported: ImportedCert<'_>,
        _owned: Option<i32>,
    ) -> Result<i32, TlsProvisionerError> {
        unreachable!("nothing is imported through this one")
    }

    async fn dns_zone_is_auto_managed(&self, _host: &str) -> Result<bool, TlsProvisionerError> {
        Ok(true)
    }
}

/// Whoever changes a route while its certificate is being ordered has the
/// last word: an authorization taken back stays so, for a first order and for
/// one of a route authorized already, and an import keeps its own.
#[tokio::test]
async fn an_order_never_undoes_what_was_changed_while_it_was_out() {
    let Some(test_db) = boot_database().await else {
        return;
    };
    let db = test_db.connection_arc();
    let user = seed_user(db.as_ref()).await;
    let order = RequestDiscoveredRouteCertRequest {
        challenge_type: "http-01".to_string(),
        acknowledge_manual_dns_renewal: false,
    };
    let with = |meanwhile| {
        TraefikDiscoveryAdminService::new(
            db.clone(),
            disabled_handle(),
            Arc::new(ChangedDuringOrder {
                db: db.clone(),
                meanwhile,
            }),
        )
    };
    for (n, (authorized_before, meanwhile)) in [
        (false, Meanwhile::Deauthorize),
        (true, Meanwhile::Deauthorize),
        (true, Meanwhile::Import),
        (true, Meanwhile::DeleteDomain),
    ]
    .into_iter()
    .enumerate()
    {
        let host = format!("route{n}.example.com");
        seed_route(db.as_ref(), &host, "whoami", true).await;
        if authorized_before {
            with(Meanwhile::Nothing)
                .authorize_acme_cert(&host, &order, user)
                .await
                .expect("authorized");
        }
        let error = with(meanwhile)
            .authorize_acme_cert(&host, &order, user)
            .await
            .expect_err("the route changed meanwhile");
        assert!(
            matches!(error, TraefikDiscoveryAdminError::OrderFailed { .. }),
            "{meanwhile:?}: {error:?}"
        );
        let claim = certs::Entity::find()
            .filter(certs::Column::Host.eq(host.as_str()))
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("the claim");
        match meanwhile {
            Meanwhile::Deauthorize => assert!(!claim.cert_authorized, "{claim:?}"),
            Meanwhile::Import => {
                assert_eq!(claim.source, "imported");
                assert_eq!(claim.renewal_method, "dns-01");
            }
            Meanwhile::DeleteDomain => assert_eq!(claim.certificate_id, None),
            Meanwhile::Nothing => unreachable!(),
        }
        // Asking again is a new decision, and goes through.
        let again = with(Meanwhile::Nothing)
            .authorize_acme_cert(&host, &order, user)
            .await
            .expect("authorized again");
        assert!(again.cert_authorized);
        assert_eq!(again.source, "acme");
    }
}

/// A project attaching the hostname while a certificate is imported or
/// ordered for its route gets it: the route waits for the project, sees the
/// name is taken, and writes nothing.
#[tokio::test]
async fn a_hostname_a_project_is_attaching_is_not_taken_over() {
    use sea_orm::TransactionTrait;
    let Some(test_db) = boot_database().await else {
        return;
    };
    let db = test_db.connection_arc();
    temps_core::tls_provider::install_default();
    let user = seed_user(db.as_ref()).await;
    let service = TraefikDiscoveryAdminService::new(
        db.clone(),
        disabled_handle(),
        Arc::new(RowProvisioner { order: Ok(()) }),
    );
    for import in [true, false] {
        let host = format!("attached-{import}.example.com");
        seed_route(db.as_ref(), &host, "whoami", true).await;
        let attaching = db.begin().await.expect("transaction");
        // Only the hostname matters here, so no project is seeded.
        attaching
            .execute_unprepared("SET LOCAL session_replication_role = replica")
            .await
            .expect("no foreign keys");
        temps_entities::status_page_domains::lock_hostname_claim(&attaching, &host)
            .await
            .expect("lock");
        let now = chrono::Utc::now();
        temps_entities::project_custom_domains::ActiveModel {
            project_id: Set(1),
            environment_id: Set(1),
            domain: Set(host.clone()),
            status: Set("active".to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&attaching)
        .await
        .expect("attached");

        let write = async {
            if import {
                let request = ImportTraefikAcmeJsonRequest {
                    acme_json: acme_json(&host),
                    hosts: vec![host.clone()],
                    dry_run: false,
                    renewal_method: "http-01".to_string(),
                    acknowledge_manual_dns_renewal: false,
                };
                let answer = service
                    .import_acme_json(&request, user)
                    .await
                    .expect("import");
                answer.verdicts[0].error.clone()
            } else {
                let request = RequestDiscoveredRouteCertRequest {
                    challenge_type: "http-01".to_string(),
                    acknowledge_manual_dns_renewal: false,
                };
                service
                    .authorize_acme_cert(&host, &request, user)
                    .await
                    .err()
                    .map(|e| e.to_string())
            }
        };
        let (refusal, ()) = tokio::join!(write, async {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            attaching.commit().await.expect("commit");
        });
        let refusal = refusal.expect("the name is the project's");
        assert!(refusal.contains("project"), "{refusal}");
        assert!(domains::find_live(db.as_ref(), &host)
            .await
            .unwrap()
            .is_none());
    }
    assert_eq!(certs::Entity::find().count(db.as_ref()).await.unwrap(), 0);
}

/// A hostname attached to a status page is the page's from then on, though a
/// draft has no certificate row of it before it is published: a route of the
/// same host never gets a certificate that would stop the page from getting
/// its own. A hostname removed from its page is free again.
#[tokio::test]
async fn a_hostname_attached_to_a_draft_status_page_is_not_taken_over() {
    let Some(test_db) = boot_database().await else {
        return;
    };
    let db = test_db.connection_arc();
    temps_core::tls_provider::install_default();
    let user = seed_user(db.as_ref()).await;
    let service = TraefikDiscoveryAdminService::new(
        db.clone(),
        disabled_handle(),
        Arc::new(RowProvisioner { order: Ok(()) }),
    );
    let host = "status.example.com";
    seed_route(db.as_ref(), host, "whoami", true).await;
    db.execute_unprepared(&format!(
        "INSERT INTO status_pages (slug, title, is_published) VALUES ('draft', 'Status', FALSE);
         INSERT INTO status_page_domains (status_page_id, hostname) \
         SELECT id, '{host}' FROM status_pages WHERE slug = 'draft';"
    ))
    .await
    .expect("attached");
    let import = ImportTraefikAcmeJsonRequest {
        acme_json: acme_json(host),
        hosts: vec![host.to_string()],
        dry_run: false,
        renewal_method: "http-01".to_string(),
        acknowledge_manual_dns_renewal: false,
    };
    let order = RequestDiscoveredRouteCertRequest {
        challenge_type: "http-01".to_string(),
        acknowledge_manual_dns_renewal: false,
    };

    let answer = service
        .import_acme_json(&import, user)
        .await
        .expect("import");
    let refusal = answer.verdicts[0].error.clone().expect("the page's");
    assert!(refusal.contains("a status page"), "{refusal}");
    let refusal = service
        .authorize_acme_cert(host, &order, user)
        .await
        .expect_err("the page's");
    assert!(
        matches!(&refusal, TraefikDiscoveryAdminError::HostOwned { owner, .. }
            if owner == "a status page"),
        "{refusal:?}"
    );
    assert!(domains::find_live(db.as_ref(), host)
        .await
        .unwrap()
        .is_none());
    assert_eq!(certs::Entity::find().count(db.as_ref()).await.unwrap(), 0);

    db.execute_unprepared(
        "UPDATE status_page_domains SET status_page_id = NULL, detached_at = now()",
    )
    .await
    .expect("detached");
    service
        .authorize_acme_cert(host, &order, user)
        .await
        .expect("free again");
}
