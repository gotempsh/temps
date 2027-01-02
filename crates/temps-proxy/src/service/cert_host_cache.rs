// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use arc_swap::ArcSwap;
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, EntityTrait, FromQueryResult, QueryFilter, QuerySelect, Select};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use temps_database::DbConnection;
use temps_entities::domains;
use thiserror::Error;
use tracing::{debug, warn};

use crate::tls_cert_loader::wildcard_for;

/// How often the in-memory cert-host snapshot is reloaded from the database.
///
/// The HTTP→HTTPS redirect check (`host_has_active_cert`) previously issued 2
/// Postgres SELECTs per plain-HTTP request. This snapshot eliminates those queries;
/// the background refresh keeps it current within this window.
///
/// **Staleness note:** a freshly-provisioned certificate may take up to 30 s to
/// start triggering HTTP→HTTPS redirects. This is harmless: TLS itself becomes
/// available immediately via WS2's cert cache (which has a 30 s negative TTL), so
/// the HTTPS endpoint is already reachable — the redirect is just a nicety.
const CERT_HOST_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Error, Debug)]
pub enum CertHostCacheError {
    #[error("Database error querying cert-host snapshot: {0}")]
    Database(#[from] sea_orm::DbErr),
}

/// Snapshot of all domains that currently have both a certificate and a private
/// key stored in the `domains` table.
///
/// Domains whose `domain` field starts with `*.` are placed in `wildcard`; all
/// others go in `exact`. Lookup checks exact first, then derives the wildcard
/// parent (e.g. `"api.example.com"` → `"*.example.com"`) and checks `wildcard`.
#[derive(Debug, Default)]
pub struct CertHostSnapshot {
    /// Domains that have an exact certificate, e.g. `"api.example.com"`.
    pub exact: HashSet<String>,
    /// Wildcard parent domains that have a certificate, e.g. `"*.example.com"`.
    pub wildcard: HashSet<String>,
}

/// What one refresh reads of a `domains` row.
#[derive(Debug, FromQueryResult)]
struct CertHostRow {
    domain: String,
    /// The certificate chain of a wildcard row (`*.example.com`), read to see
    /// whether it lists the base name. `None` for every other row: the
    /// database does not send it.
    wildcard_certificate: Option<String>,
}

/// The query behind a refresh: the name of every live row that holds both a
/// certificate and a private key, plus the certificate of the wildcard rows.
///
/// It runs every [`CERT_HOST_REFRESH_INTERVAL`] over the whole table, so it
/// reads no more than the snapshot is built from. The private key is only
/// tested for presence, never selected: it has no use here and must not be
/// read (or held) by this cache. A certificate chain is several kilobytes
/// stored out of line, and only a wildcard row's is looked at, so the `CASE`
/// keeps the database from fetching and sending the chain of every other row.
fn cert_host_rows() -> Select<domains::Entity> {
    domains::Entity::find()
        .select_only()
        .column(domains::Column::Domain)
        .expr_as(
            Expr::case(
                domains::Column::Domain.starts_with("*."),
                Expr::col((domains::Entity, domains::Column::Certificate)),
            ),
            "wildcard_certificate",
        )
        .filter(domains::live())
        .filter(domains::Column::Certificate.is_not_null())
        .filter(domains::Column::PrivateKey.is_not_null())
}

/// In-memory cache of cert-equipped hosts, refreshed on a background interval.
///
/// ## Purpose
///
/// `host_has_active_cert` in `proxy.rs` used to issue 2 Postgres SELECTs (exact +
/// wildcard) on every plain-HTTP request to decide whether to issue an HTTP→HTTPS
/// redirect. This component replaces those queries with an `ArcSwap` load — a
/// single atomic pointer dereference — on the hot path.
///
/// ## Refresh pattern
///
/// Mirrors `IpAccessControlService::run_refresh_loop`: one dedicated thread runs
/// `run_refresh_loop()`, which loads once immediately and then sleeps for
/// `CERT_HOST_REFRESH_INTERVAL` before each subsequent reload. All snapshot reads
/// on the proxy hot path are lock-free via `ArcSwap::load()`.
///
/// ## Consistency with the TLS cert loader (WS2)
///
/// No status filter is applied — any row with both `certificate` and `private_key`
/// populated can serve TLS (matching the `tls_cert_loader.rs` philosophy of not
/// filtering by status during re-issuance). This means the redirect check is
/// consistent with what the TLS layer will actually serve.
pub struct CertHostCache {
    db: Arc<DbConnection>,
    snapshot: Arc<ArcSwap<CertHostSnapshot>>,
}

impl CertHostCache {
    /// Create a new [`CertHostCache`]. The snapshot starts empty (no redirect for
    /// any host) until the first refresh completes.
    pub fn new(db: Arc<DbConnection>) -> Self {
        Self {
            db,
            snapshot: Arc::new(ArcSwap::from_pointee(CertHostSnapshot::default())),
        }
    }

    /// Reload the cert-host snapshot from the database with one query
    /// (`cert_host_rows`) and split the names into exact and wildcard sets.
    /// A failed reload leaves the previous snapshot in place.
    pub async fn refresh(&self) -> Result<(), CertHostCacheError> {
        let rows = cert_host_rows()
            .into_model::<CertHostRow>()
            .all(self.db.as_ref())
            .await?;

        let mut exact = HashSet::new();
        let mut wildcard = HashSet::new();

        for row in rows {
            if let Some(base) = row.domain.strip_prefix("*.") {
                // The TLS loader serves a wildcard's base name from it when
                // the certificate lists that name (`example.com` from
                // `*.example.com`), so the redirect must agree. Parsed here,
                // once per refresh, never per request.
                if row.wildcard_certificate.as_deref().is_some_and(|pem| {
                    temps_core::certificate_names::pem_leaf_lists_dns_name(pem, base)
                }) {
                    exact.insert(base.to_string());
                }
                wildcard.insert(row.domain);
            } else {
                exact.insert(row.domain);
            }
        }

        let total = exact.len() + wildcard.len();
        self.snapshot
            .store(Arc::new(CertHostSnapshot { exact, wildcard }));
        debug!("Refreshed cert-host snapshot: {} domain(s)", total);
        Ok(())
    }

    /// Run the periodic cert-host refresh forever. Loads immediately, then every
    /// `CERT_HOST_REFRESH_INTERVAL`. Spawn once at startup alongside the IP
    /// block-list refresh loop; mirrors `IpAccessControlService::run_refresh_loop`.
    pub async fn run_refresh_loop(self: Arc<Self>) {
        loop {
            if let Err(e) = self.refresh().await {
                warn!("Failed to refresh cert-host snapshot: {}", e);
            }
            tokio::time::sleep(CERT_HOST_REFRESH_INTERVAL).await;
        }
    }

    /// Returns `true` when `host` (or its wildcard parent) has an active TLS cert
    /// in the current snapshot.
    ///
    /// Checks exact match first, then derives the wildcard parent domain using the
    /// same logic as `tls_cert_loader::wildcard_for` (e.g. `"api.example.com"` →
    /// `"*.example.com"`) and checks the `wildcard` set. Lock-free: uses a single
    /// `ArcSwap` pointer load with no blocking.
    pub fn has_cert_for_host(&self, host: &str) -> bool {
        let snap = self.snapshot.load();
        if snap.exact.contains(host) {
            return true;
        }
        if let Some(wc) = wildcard_for(host) {
            snap.wildcard.contains(&wc)
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ActiveModelTrait, DatabaseBackend, MockDatabase, Set};
    use std::collections::BTreeMap;

    /// A row as the refresh query returns it: the name, and the certificate
    /// chain only when the row is a wildcard.
    fn host_row(domain: &str) -> BTreeMap<&'static str, sea_orm::Value> {
        let wildcard_certificate = domain.starts_with("*.").then(|| "CERT_PEM".to_string());
        BTreeMap::from([
            ("domain", domain.into()),
            ("wildcard_certificate", wildcard_certificate.into()),
        ])
    }

    // -------------------------------------------------------------------------
    // Lookup tests (purely in-memory, no DB interaction needed)
    // -------------------------------------------------------------------------

    /// An exact-match domain in the snapshot is found by `has_cert_for_host`.
    #[tokio::test]
    async fn test_exact_match_found() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let cache = CertHostCache::new(Arc::new(db));

        // Populate the snapshot directly without going through the DB.
        let mut exact = HashSet::new();
        exact.insert("api.example.com".to_string());
        cache.snapshot.store(Arc::new(CertHostSnapshot {
            exact,
            wildcard: HashSet::new(),
        }));

        assert!(cache.has_cert_for_host("api.example.com"));
        assert!(!cache.has_cert_for_host("www.example.com")); // different subdomain, not in exact
    }

    /// A wildcard domain in the snapshot matches any subdomain with the same base.
    #[tokio::test]
    async fn test_wildcard_match_found() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let cache = CertHostCache::new(Arc::new(db));

        let mut wildcard = HashSet::new();
        wildcard.insert("*.example.com".to_string());
        cache.snapshot.store(Arc::new(CertHostSnapshot {
            exact: HashSet::new(),
            wildcard,
        }));

        assert!(cache.has_cert_for_host("api.example.com")); // derives *.example.com
        assert!(cache.has_cert_for_host("www.example.com")); // same wildcard
        assert!(!cache.has_cert_for_host("api.other.com")); // different base domain
    }

    /// Exact match takes precedence; an exact entry does not accidentally match
    /// a host whose base domain has a wildcard cert entry.
    #[tokio::test]
    async fn test_exact_and_wildcard_coexist() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let cache = CertHostCache::new(Arc::new(db));

        let mut exact = HashSet::new();
        exact.insert("api.example.com".to_string());
        let mut wildcard = HashSet::new();
        wildcard.insert("*.other.com".to_string());
        cache
            .snapshot
            .store(Arc::new(CertHostSnapshot { exact, wildcard }));

        assert!(cache.has_cert_for_host("api.example.com")); // exact
        assert!(cache.has_cert_for_host("foo.other.com")); // wildcard
        assert!(!cache.has_cert_for_host("www.example.com")); // neither exact nor wildcard
    }

    /// An empty snapshot returns false for every host — no redirect when no certs
    /// are provisioned (e.g. a fresh install or before the first refresh).
    #[tokio::test]
    async fn test_empty_snapshot_returns_false() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let cache = CertHostCache::new(Arc::new(db));
        // Snapshot is default (empty) — no explicit store needed.
        assert!(!cache.has_cert_for_host("example.com"));
        assert!(!cache.has_cert_for_host("api.example.com"));
        assert!(!cache.has_cert_for_host("localhost"));
    }

    /// A single-label hostname (no dot) never matches a wildcard (wildcard_for
    /// returns None for single-label names).
    #[tokio::test]
    async fn test_single_label_hostname_no_wildcard_match() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let cache = CertHostCache::new(Arc::new(db));

        let mut wildcard = HashSet::new();
        wildcard.insert("*.com".to_string()); // unreachable from "localhost"
        cache.snapshot.store(Arc::new(CertHostSnapshot {
            exact: HashSet::new(),
            wildcard,
        }));

        // "localhost" → wildcard_for("localhost") = None → no wildcard lookup
        assert!(!cache.has_cert_for_host("localhost"));
    }

    // -------------------------------------------------------------------------
    // Refresh tests (uses MockDatabase to simulate DB results)
    // -------------------------------------------------------------------------

    /// After a refresh that returns cert rows, the snapshot reflects those domains.
    #[tokio::test]
    async fn test_refresh_populates_snapshot() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![
                host_row("example.com"),
                host_row("*.example.com"),
            ]])
            .into_connection();

        let cache = CertHostCache::new(Arc::new(db));
        cache.refresh().await.expect("refresh should succeed");

        // Exact entry is queryable.
        assert!(cache.has_cert_for_host("example.com"));
        // Wildcard entry matches subdomain.
        assert!(cache.has_cert_for_host("api.example.com"));
    }

    /// After a second refresh with updated data, the old snapshot is fully
    /// replaced by the new one.
    #[tokio::test]
    async fn test_refresh_replaces_snapshot() {
        // First refresh: two domains.
        // Second refresh: only one domain remains (simulates cert deletion).
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![
                // First refresh result
                vec![host_row("old.example.com"), host_row("keep.example.com")],
                // Second refresh result
                vec![host_row("keep.example.com")],
            ])
            .into_connection();

        let cache = CertHostCache::new(Arc::new(db));

        // First refresh.
        cache.refresh().await.expect("first refresh should succeed");
        assert!(cache.has_cert_for_host("old.example.com"));
        assert!(cache.has_cert_for_host("keep.example.com"));

        // Second refresh — old.example.com is gone.
        cache
            .refresh()
            .await
            .expect("second refresh should succeed");
        assert!(!cache.has_cert_for_host("old.example.com"));
        assert!(cache.has_cert_for_host("keep.example.com"));
    }

    /// An empty DB result (no certs) produces an empty snapshot → no redirects.
    #[tokio::test]
    async fn test_refresh_with_empty_db_result() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<BTreeMap<&'static str, sea_orm::Value>>::new()])
            .into_connection();

        let cache = CertHostCache::new(Arc::new(db));
        cache.refresh().await.expect("refresh should succeed");

        assert!(!cache.has_cert_for_host("example.com"));
    }

    /// A self-signed certificate (PEM) listing `names`.
    fn certificate_listing(names: &[&str]) -> String {
        rcgen::generate_simple_self_signed(
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>(),
        )
        .expect("generate a test certificate")
        .cert
        .pem()
    }

    fn wildcard_row(domain: &str, names: &[&str]) -> BTreeMap<&'static str, sea_orm::Value> {
        BTreeMap::from([
            ("domain", domain.into()),
            (
                "wildcard_certificate",
                Some(certificate_listing(names)).into(),
            ),
        ])
    }

    /// #2407: a wildcard certificate that lists its base name serves it, so
    /// plain HTTP to the apex is sent on to HTTPS like any covered host.
    #[tokio::test]
    async fn test_refresh_counts_the_base_name_a_wildcard_lists() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![wildcard_row(
                "*.example.com",
                &["*.example.com", "example.com"],
            )]])
            .into_connection();
        let cache = CertHostCache::new(Arc::new(db));
        cache.refresh().await.expect("refresh should succeed");

        assert!(cache.has_cert_for_host("example.com"));
        assert!(cache.has_cert_for_host("api.example.com"));
        assert!(!cache.has_cert_for_host("example.org"));
    }

    /// A wildcard certificate that does not list its base name does not cover
    /// it: no redirect to a handshake that would fail.
    #[tokio::test]
    async fn test_refresh_ignores_a_base_name_the_wildcard_omits() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![wildcard_row(
                "*.example.com",
                &["*.example.com"],
            )]])
            .into_connection();
        let cache = CertHostCache::new(Arc::new(db));
        cache.refresh().await.expect("refresh should succeed");

        assert!(!cache.has_cert_for_host("example.com"));
        assert!(cache.has_cert_for_host("api.example.com"));
    }

    // -------------------------------------------------------------------------
    // What the refresh reads
    // -------------------------------------------------------------------------

    /// The refresh runs over every certificate row twice a minute, so it
    /// must ask for the names and the wildcard certificates only: never the
    /// private key, and never the certificate of an exact name.
    #[tokio::test]
    async fn test_refresh_selects_names_and_wildcard_certificates_never_the_key() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![host_row("example.com")]])
                .into_connection(),
        );
        let cache = CertHostCache::new(db.clone());
        cache.refresh().await.expect("refresh should succeed");
        drop(cache);

        let log = Arc::try_unwrap(db)
            .expect("the cache held the only other handle")
            .into_transaction_log();
        assert_eq!(log.len(), 1, "one statement per refresh: {log:?}");
        let statements = log[0].statements();
        assert_eq!(statements.len(), 1, "{statements:?}");
        let sql = statements[0].sql.as_str();
        let (selected, rest) = sql
            .split_once(" FROM ")
            .expect("a SELECT ... FROM statement");

        assert_eq!(
            selected,
            r#"SELECT "domains"."domain", (CASE WHEN ("domains"."domain" LIKE $1) THEN "domains"."certificate" END) AS "wildcard_certificate""#,
            "{sql}"
        );
        assert_eq!(
            statements[0].values,
            Some(sea_orm::sea_query::Values(vec!["*.%".into()])),
            "{sql}"
        );
        assert!(!selected.contains("private_key"), "{sql}");
        // The rows counted are unchanged: live, with a certificate and a key.
        assert_eq!(
            rest,
            r#""domains" WHERE "domains"."superseded_at" IS NULL AND "domains"."certificate" IS NOT NULL AND "domains"."private_key" IS NOT NULL"#,
            "{sql}"
        );
    }

    /// The database is away for a while: every refresh fails, the hosts known
    /// before keep their answer, and the first refresh that works again
    /// replaces them.
    #[tokio::test]
    async fn test_failed_refresh_keeps_the_last_good_snapshot() {
        let lost = || sea_orm::DbErr::Conn(sea_orm::RuntimeErr::Internal("connection lost".into()));
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![
                host_row("app.example.com"),
                host_row("*.example.org"),
            ]])
            .append_query_errors(vec![lost(), lost()])
            .append_query_results(vec![vec![host_row("new.example.com")]])
            .into_connection();
        let cache = CertHostCache::new(Arc::new(db));
        cache.refresh().await.expect("first refresh should succeed");

        for _ in 0..2 {
            let error = cache
                .refresh()
                .await
                .expect_err("the refresh fails while the database is away");
            assert!(
                matches!(error, CertHostCacheError::Database(_)),
                "{error:?}"
            );
            assert!(error.to_string().contains("connection lost"), "{error}");
            assert!(cache.has_cert_for_host("app.example.com"));
            assert!(cache.has_cert_for_host("api.example.org"));
            assert!(!cache.has_cert_for_host("new.example.com"));
        }

        cache.refresh().await.expect("the database is back");
        assert!(cache.has_cert_for_host("new.example.com"));
        assert!(!cache.has_cert_for_host("app.example.com"));
        assert!(!cache.has_cert_for_host("api.example.org"));
    }

    /// An exact name's certificate is not read, whatever it lists: only a
    /// wildcard row's certificate adds a second name.
    #[tokio::test]
    async fn test_refresh_reads_no_certificate_for_an_exact_name() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![BTreeMap::from([
                ("domain", sea_orm::Value::from("app.example.com")),
                (
                    "wildcard_certificate",
                    Some(certificate_listing(&["app.example.com", "example.com"])).into(),
                ),
            ])]])
            .into_connection();
        let cache = CertHostCache::new(Arc::new(db));
        cache.refresh().await.expect("refresh should succeed");

        assert!(cache.has_cert_for_host("app.example.com"));
        assert!(!cache.has_cert_for_host("example.com"));
    }

    // -------------------------------------------------------------------------
    // Against PostgreSQL: the narrowed query answers like the full-row load
    // -------------------------------------------------------------------------

    /// The snapshot as it was built before the query was narrowed: every
    /// column of every row, private key included. Kept only to compare with.
    async fn full_row_snapshot(db: &DbConnection) -> CertHostSnapshot {
        let rows = domains::Entity::find()
            .filter(domains::live())
            .filter(domains::Column::Certificate.is_not_null())
            .filter(domains::Column::PrivateKey.is_not_null())
            .all(db)
            .await
            .expect("load full certificate rows");
        let mut exact = HashSet::new();
        let mut wildcard = HashSet::new();
        for row in rows {
            if let Some(base) = row.domain.strip_prefix("*.") {
                if row.certificate.as_deref().is_some_and(|pem| {
                    temps_core::certificate_names::pem_leaf_lists_dns_name(pem, base)
                }) {
                    exact.insert(base.to_string());
                }
                wildcard.insert(row.domain);
            } else {
                exact.insert(row.domain);
            }
        }
        CertHostSnapshot { exact, wildcard }
    }

    struct SeedRow {
        domain: &'static str,
        certificate: Option<String>,
        has_key: bool,
        status: &'static str,
        expired: bool,
        superseded: bool,
    }

    impl SeedRow {
        fn serving(domain: &'static str, certificate: String) -> Self {
            Self {
                domain,
                certificate: Some(certificate),
                has_key: true,
                status: domains::STATUS_ACTIVE,
                expired: false,
                superseded: false,
            }
        }
    }

    async fn insert(db: &DbConnection, row: SeedRow) {
        let now = chrono::Utc::now();
        domains::ActiveModel {
            domain: Set(row.domain.to_string()),
            certificate: Set(row.certificate),
            private_key: Set(row.has_key.then(|| "ENCRYPTED_KEY".to_string())),
            expiration_time: Set(Some(if row.expired {
                now - chrono::Duration::days(30)
            } else {
                now + chrono::Duration::days(60)
            })),
            status: Set(row.status.to_string()),
            is_wildcard: Set(row.domain.starts_with("*.")),
            verification_method: Set("http-01".to_string()),
            superseded_at: Set(row.superseded.then_some(now)),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap_or_else(|error| panic!("insert {}: {error}", row.domain));
    }

    fn names(names: &[&str]) -> HashSet<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    /// Exact names, wildcards whose certificate does and does not list the
    /// base name, rows missing the certificate or the key, expired rows and
    /// superseded duplicates: the refresh answers for exactly the hosts the
    /// full-row load answered for.
    #[tokio::test]
    async fn test_refresh_answers_like_the_full_row_load_on_postgres() {
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping cert-host refresh test: Docker runtime unavailable");
                return;
            }
            Err(error) => panic!("test database: {error}"),
        };
        let db = test_db.connection_arc();
        let exact_cert = || certificate_listing(&["app.example.com"]);

        let rows = vec![
            // Exact names that serve.
            SeedRow::serving("app.example.com", exact_cert()),
            SeedRow {
                expired: true,
                ..SeedRow::serving("expired.example.com", exact_cert())
            },
            SeedRow {
                status: domains::STATUS_ACTIVE_RENEWAL_FAILED,
                ..SeedRow::serving("renewal-failed.example.com", exact_cert())
            },
            // Not a wildcard row, though it starts with an asterisk.
            SeedRow::serving("*star.example.com", exact_cert()),
            // An exact name whose certificate also lists another name: only
            // a wildcard row's certificate is read.
            SeedRow::serving(
                "multi.example.com",
                certificate_listing(&["multi.example.com", "other.example.com"]),
            ),
            // Exact names that do not: certificate or key missing.
            SeedRow {
                certificate: None,
                has_key: false,
                status: "pending",
                ..SeedRow::serving("pending.example.com", String::new())
            },
            SeedRow {
                has_key: false,
                ..SeedRow::serving("keyless.example.com", exact_cert())
            },
            SeedRow {
                certificate: None,
                ..SeedRow::serving("certless.example.com", String::new())
            },
            // Wildcards that serve: the base name only when it is listed.
            SeedRow::serving(
                "*.listed.example.com",
                certificate_listing(&["*.listed.example.com", "listed.example.com"]),
            ),
            SeedRow::serving(
                "*.omitted.example.com",
                certificate_listing(&["*.omitted.example.com"]),
            ),
            SeedRow::serving("*.unreadable.example.com", "not a certificate".to_string()),
            SeedRow {
                expired: true,
                ..SeedRow::serving(
                    "*.expired-wild.example.com",
                    certificate_listing(&[
                        "*.expired-wild.example.com",
                        "expired-wild.example.com",
                    ]),
                )
            },
            // Wildcards that do not: certificate or key missing.
            SeedRow {
                has_key: false,
                ..SeedRow::serving(
                    "*.keyless-wild.example.com",
                    certificate_listing(&[
                        "*.keyless-wild.example.com",
                        "keyless-wild.example.com",
                    ]),
                )
            },
            SeedRow {
                certificate: None,
                has_key: false,
                status: "pending",
                ..SeedRow::serving("*.pending-wild.example.com", String::new())
            },
            // Superseded duplicates hold a certificate and a key and are
            // never served; their live rows hold neither.
            SeedRow {
                certificate: None,
                has_key: false,
                status: "pending",
                ..SeedRow::serving("set-aside.example.com", String::new())
            },
            SeedRow {
                superseded: true,
                ..SeedRow::serving("Set-Aside.example.com", exact_cert())
            },
            SeedRow {
                superseded: true,
                ..SeedRow::serving(
                    "*.Set-Aside-Wild.example.com",
                    certificate_listing(&[
                        "*.set-aside-wild.example.com",
                        "set-aside-wild.example.com",
                    ]),
                )
            },
        ];
        for row in rows {
            insert(db.as_ref(), row).await;
        }

        let cache = CertHostCache::new(db.clone());
        cache.refresh().await.expect("refresh should succeed");
        let snapshot = cache.snapshot.load_full();

        let full = full_row_snapshot(db.as_ref()).await;
        assert_eq!(snapshot.exact, full.exact);
        assert_eq!(snapshot.wildcard, full.wildcard);

        assert_eq!(
            snapshot.exact,
            names(&[
                "app.example.com",
                "expired.example.com",
                "renewal-failed.example.com",
                "*star.example.com",
                "multi.example.com",
                "listed.example.com",
                "expired-wild.example.com",
            ])
        );
        assert_eq!(
            snapshot.wildcard,
            names(&[
                "*.listed.example.com",
                "*.omitted.example.com",
                "*.unreadable.example.com",
                "*.expired-wild.example.com",
            ])
        );

        assert!(cache.has_cert_for_host("api.listed.example.com"));
        assert!(cache.has_cert_for_host("listed.example.com"));
        assert!(cache.has_cert_for_host("api.omitted.example.com"));
        assert!(!cache.has_cert_for_host("omitted.example.com"));
        assert!(!cache.has_cert_for_host("other.example.com"));
        assert!(!cache.has_cert_for_host("keyless.example.com"));
        assert!(!cache.has_cert_for_host("api.keyless-wild.example.com"));
        assert!(!cache.has_cert_for_host("keyless-wild.example.com"));
        assert!(!cache.has_cert_for_host("set-aside.example.com"));
        assert!(!cache.has_cert_for_host("api.set-aside-wild.example.com"));
        assert!(!cache.has_cert_for_host("set-aside-wild.example.com"));
    }
}
